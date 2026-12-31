//! Downloading archive files and converting them to Parquet.
//!
//! Layout under the data root mirrors the archive:
//! `binance/spot/klines/BTCUSDT/1m/BTCUSDT-1m-2024-01.{zip,parquet}`.
//! Downloads stream to a `.part` file, are checked against the SHA-256
//! checksum Binance publishes next to each file, and are renamed into
//! place only if they match. Existing files are reused, but an archive is
//! checked against its checksum again first: a file that was cut short or
//! swapped must not become data. The published checksum is kept beside the
//! archive (`.zip.CHECKSUM`) so that needs the network only once.

use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};
use tape_core::InstrumentId;
use zip::ZipArchive;

use crate::binance::{AggTradeReader, ArchiveFile, Dataset, KlineReader, interval_length};
use crate::checks::{BarChecker, TradeChecker};
use crate::error::{DataError, Result};
use crate::store::{self, FileInfo, Origin};

pub struct Fetcher {
    root: PathBuf,
    agent: ureq::Agent,
}

impl Fetcher {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            agent: ureq::Agent::new_with_defaults(),
        }
    }

    pub fn zip_path(&self, file: &ArchiveFile) -> PathBuf {
        self.root
            .join(file.relative_dir())
            .join(format!("{}.zip", file.stem()))
    }

    pub fn parquet_path(&self, file: &ArchiveFile) -> PathBuf {
        self.root
            .join(file.relative_dir())
            .join(format!("{}.parquet", file.stem()))
    }

    /// Downloads a file unless it's already on disk, and verifies it either
    /// way.
    pub fn download(&self, file: &ArchiveFile) -> Result<PathBuf> {
        let path = self.zip_path(file);
        if path.exists() {
            let expected = self.expected_checksum(file)?;
            let actual = sha256_file(&path)?;
            if actual != expected {
                return Err(DataError::Corrupt {
                    path,
                    expected,
                    actual,
                });
            }
            return Ok(path);
        }
        let url = file.url();
        fs::create_dir_all(path.parent().expect("zip path has a parent"))?;
        let expected = self.fetch_checksum(file)?;
        let part = path.with_extension("zip.part");
        let actual = {
            let response = self
                .agent
                .get(&url)
                .call()
                .map_err(|err| DataError::Download {
                    url: url.clone(),
                    message: err.to_string(),
                })?;
            let mut body = response.into_body().into_reader();
            let mut out = File::create(&part)?;
            let mut hasher = Sha256::new();
            let mut buf = vec![0; 256 * 1024];
            loop {
                let n = body.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
                out.write_all(&buf[..n])?;
            }
            out.sync_all()?;
            hex::encode(hasher.finalize())
        };
        if actual != expected {
            let _ = fs::remove_file(&part);
            return Err(DataError::Checksum {
                file: file.stem(),
                expected,
                actual,
            });
        }
        fs::rename(&part, &path)?;
        Ok(path)
    }

    fn checksum_path(&self, file: &ArchiveFile) -> PathBuf {
        self.zip_path(file).with_extension("zip.CHECKSUM")
    }

    /// The published checksum, from the copy beside the archive if there is
    /// one.
    fn expected_checksum(&self, file: &ArchiveFile) -> Result<String> {
        fs::read_to_string(self.checksum_path(file))
            .ok()
            .and_then(|text| parse_checksum(&text))
            .map_or_else(|| self.fetch_checksum(file), Ok)
    }

    /// Fetches the published checksum and keeps a copy beside the archive.
    fn fetch_checksum(&self, file: &ArchiveFile) -> Result<String> {
        let url = file.checksum_url();
        let download_error = |message: String| DataError::Download {
            url: url.clone(),
            message,
        };
        let text = self
            .agent
            .get(&url)
            .call()
            .and_then(|mut response| response.body_mut().read_to_string())
            .map_err(|err| download_error(err.to_string()))?;
        let checksum = parse_checksum(&text)
            .ok_or_else(|| download_error(format!("unexpected checksum file: {text:?}")))?;
        fs::write(self.checksum_path(file), &text)?;
        Ok(checksum)
    }

    /// Downloads a file if needed and converts it to Parquet, unless the
    /// Parquet file already exists.
    pub fn ingest(&self, file: &ArchiveFile) -> Result<FileInfo> {
        let parquet = self.parquet_path(file);
        if parquet.exists() {
            let info = store::file_info(&parquet)?;
            store::check_identity(&info, file)?;
            return Ok(info);
        }
        self.rebuild(file)
    }

    /// Converts a file to Parquet again even if that was done before, for
    /// example to record provenance for a file from an older version.
    pub fn rebuild(&self, file: &ArchiveFile) -> Result<FileInfo> {
        let zip = self.download(file)?;
        ingest_zip(&zip, file, &self.parquet_path(file))
    }
}

/// A checksum file is `<sha256 hex>  <file name>`.
fn parse_checksum(text: &str) -> Option<String> {
    let hash = text.split_whitespace().next()?.to_ascii_lowercase();
    (hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit())).then_some(hash)
}

fn sha256_file(path: &Path) -> Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0; 256 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok(hex::encode(hasher.finalize()));
        }
        hasher.update(&buf[..n]);
    }
}

/// Passes rows through `check`, then calls `finish` once they run out, so a
/// problem found at the very end still stops the file from being written.
fn checked<T>(
    rows: impl Iterator<Item = Result<T>>,
    source_name: String,
    mut check: impl FnMut(Option<&T>) -> Result<(), String>,
) -> impl Iterator<Item = Result<T>> {
    let mut rows = rows.fuse();
    let mut done = false;
    std::iter::from_fn(move || {
        if done {
            return None;
        }
        let row = rows.next();
        let verdict = match &row {
            Some(Ok(row)) => check(Some(row)),
            Some(Err(_)) => Ok(()),
            None => {
                done = true;
                check(None)
            }
        };
        match verdict {
            Ok(()) => row,
            Err(message) => Some(Err(DataError::Invalid {
                source_name: source_name.clone(),
                message,
            })),
        }
    })
}

/// Converts one archive zip (a single CSV) into a Parquet file, streaming
/// rows so month-long trade files never have to fit in memory.
pub fn ingest_zip(zip_path: &Path, file: &ArchiveFile, out: &Path) -> Result<FileInfo> {
    let mut archive = ZipArchive::new(File::open(zip_path)?)?;
    if archive.len() != 1 {
        return Err(DataError::Format {
            path: zip_path.to_owned(),
            message: format!("expected one CSV in the archive, found {}", archive.len()),
        });
    }
    let entry = archive.by_index(0)?;
    let name = entry.name().to_owned();
    // Nothing inside the CSV says which symbol it is for, so the name is
    // the only thing that can catch a mix-up.
    let expected = format!("{}.csv", file.stem());
    if name != expected {
        return Err(DataError::Format {
            path: zip_path.to_owned(),
            message: format!("holds {name}, expected {expected}"),
        });
    }
    let origin = Origin {
        symbol: file.symbol.clone(),
        interval: file.interval().map(str::to_owned),
        source_url: Some(file.url()),
        archive_sha256: Some(sha256_file(zip_path)?),
    };
    let window = Some(file.period.window());
    // The instrument id isn't stored; readers assign their own.
    let id = InstrumentId(0);
    match &file.dataset {
        Dataset::Klines { interval } => {
            let length = interval_length(interval).map_err(|message| DataError::Invalid {
                source_name: name.clone(),
                message,
            })?;
            let mut checker = BarChecker::new(length, window);
            let bars = KlineReader::new(entry, id, name.clone());
            let bars = checked(bars, name, |bar| match bar {
                Some(bar) => checker.observe(bar),
                None => std::mem::take(&mut checker).finish().map(|_| ()),
            });
            store::write_bars(out, &origin, bars)
        }
        Dataset::AggTrades => {
            let mut checker = TradeChecker::new(window);
            let trades = AggTradeReader::new(entry, id, name.clone());
            let trades = checked(trades, name, |trade| match trade {
                Some(trade) => checker.observe(trade),
                None => std::mem::take(&mut checker).finish(),
            });
            store::write_trades(out, &origin, trades)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::binance::Period;
    use std::io::Write;
    use tape_core::Timestamp;
    use zip::write::SimpleFileOptions;

    fn write_zip(path: &Path, entries: &[(&str, &str)]) {
        let mut zip = zip::ZipWriter::new(File::create(path).unwrap());
        for (name, body) in entries {
            zip.start_file(*name, SimpleFileOptions::default()).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    fn klines_file() -> ArchiveFile {
        ArchiveFile::new(
            "BTCUSDT",
            Dataset::Klines {
                interval: "1m".into(),
            },
            Period::Month {
                year: 2024,
                month: 1,
            },
        )
    }

    #[test]
    fn ingests_a_zipped_csv_into_parquet() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("in.zip");
        write_zip(
            &zip,
            &[(
                "BTCUSDT-1m-2024-01.csv",
                "1704067200000,42283.58,42298.62,42261.02,42298.61,35.92724,1704067259999,0,0,0,0,0\n\
                 1704067260000,42298.62,42320.00,42298.61,42320.00,21.07982,1704067319999,0,0,0,0,0\n",
            )],
        );
        let fetcher = Fetcher::new(dir.path());
        let out = fetcher.parquet_path(&klines_file());
        let info = ingest_zip(&zip, &klines_file(), &out).unwrap();
        assert_eq!(info.rows, 2);
        assert_eq!(info.symbol, "BTCUSDT");
        assert_eq!(
            info.span.unwrap().0,
            Timestamp::from_ymd_hms(2024, 1, 1, 0, 1, 0)
        );
        assert!(out.ends_with("binance/spot/klines/BTCUSDT/1m/BTCUSDT-1m-2024-01.parquet"));

        assert_eq!(info.interval.as_deref(), Some("1m"));
        assert_eq!(info.source_url, Some(klines_file().url()));
        assert_eq!(info.archive_sha256, Some(sha256_file(&zip).unwrap()));

        // A second ingest reuses the Parquet file instead of re-reading the zip.
        fs::remove_file(&zip).unwrap();
        assert_eq!(fetcher.ingest(&klines_file()).unwrap(), info);
    }

    fn row(minute: i64, price: &str) -> String {
        let open = 1_704_067_200_000 + minute * 60_000;
        format!(
            "{open},{price},{price},{price},{price},1.0,{},0,0,0,0,0\n",
            open + 59_999
        )
    }

    #[test]
    fn bad_archives_never_become_data() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("in.zip");
        let out = dir.path().join("out.parquet");
        let january = "BTCUSDT-1m-2024-01.csv";
        let cases = [
            (january, row(0, "100") + &row(0, "100"), "duplicate bar"),
            (january, row(0, "100") + &row(0, "999"), "conflicting bars"),
            (january, row(0, "0"), "isn't positive"),
            (january, row(-1, "100"), "outside the period"),
            (january, String::new(), "contains no bars"),
            (
                "ETHUSDT-1m-2024-01.csv",
                row(0, "100"),
                "holds ETHUSDT-1m-2024-01.csv, expected BTCUSDT-1m-2024-01.csv",
            ),
        ];
        for (name, body, expected) in cases {
            write_zip(&zip, &[(name, &body)]);
            let err = ingest_zip(&zip, &klines_file(), &out)
                .unwrap_err()
                .to_string();
            assert!(err.contains(expected), "expected {expected:?}, got {err:?}");
            assert!(!out.exists(), "{expected}: left a file behind");
        }
    }

    #[test]
    fn an_archive_on_disk_is_verified_before_it_is_used() {
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(dir.path());
        let zip = fetcher.zip_path(&klines_file());
        fs::create_dir_all(zip.parent().unwrap()).unwrap();
        write_zip(&zip, &[("BTCUSDT-1m-2024-01.csv", &row(0, "100"))]);
        let checksum = |hash: &str| {
            let text = format!("{hash}  BTCUSDT-1m-2024-01.zip\n");
            fs::write(fetcher.checksum_path(&klines_file()), text).unwrap();
        };

        checksum(&"0".repeat(64));
        let err = fetcher.ingest(&klines_file()).unwrap_err();
        assert!(matches!(err, DataError::Corrupt { .. }), "{err}");
        assert!(!fetcher.parquet_path(&klines_file()).exists());

        checksum(&sha256_file(&zip).unwrap());
        assert_eq!(fetcher.ingest(&klines_file()).unwrap().rows, 1);
    }

    #[test]
    fn a_stored_file_for_another_symbol_is_not_reused() {
        let dir = tempfile::tempdir().unwrap();
        let fetcher = Fetcher::new(dir.path());
        let path = fetcher.parquet_path(&klines_file());
        store::write_bars(&path, &Origin::new("ETHUSDT"), std::iter::empty()).unwrap();
        let err = fetcher.ingest(&klines_file()).unwrap_err().to_string();
        assert!(err.contains("holds symbol ETHUSDT"), "{err}");
    }

    #[test]
    fn rejects_archives_with_more_than_one_file() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("in.zip");
        write_zip(&zip, &[("a.csv", ""), ("b.csv", "")]);
        let err = ingest_zip(&zip, &klines_file(), &dir.path().join("out.parquet")).unwrap_err();
        assert!(err.to_string().contains("found 2"));
    }

    #[test]
    fn parses_checksum_files() {
        let hash = "a".repeat(64);
        assert_eq!(
            parse_checksum(&format!("{hash}  BTCUSDT-1m-2024-01.zip\n")),
            Some(hash)
        );
        assert_eq!(parse_checksum("<html>not found</html>"), None);
        assert_eq!(parse_checksum(""), None);
    }
}
