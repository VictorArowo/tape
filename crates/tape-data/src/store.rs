//! Parquet storage for bars and trades.
//!
//! Prices, quantities and timestamps are stored as their raw `i64` values
//! (10^-8 units and nanoseconds), so a round trip is bit-exact. Each file
//! holds one symbol in time order and records what it contains in its
//! key-value metadata: the symbol and interval, where the rows came from
//! (source URL and the archive's SHA-256) and a SHA-256 of the rows
//! themselves. Files are written to a temporary path and renamed
//! into place, so a crash never leaves a half-written file that looks
//! complete.
//!
//! The rows' SHA-256 covers decoded values, not Parquet bytes, so it stays
//! the same if a file is rewritten with another compression setting or
//! library version. Files written before it was recorded still load; their
//! hash is computed from the rows.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use arrow_array::{Array, BooleanArray, Int64Array, RecordBatch};
use arrow_schema::{DataType, Field, Schema, SchemaRef};
use parquet::arrow::ArrowWriter;
use parquet::arrow::arrow_reader::{ParquetRecordBatchReader, ParquetRecordBatchReaderBuilder};
use parquet::basic::{Compression, ZstdLevel};
use parquet::file::metadata::KeyValue;
use parquet::file::properties::WriterProperties;

use sha2::{Digest, Sha256};
use tape_core::{Bar, InstrumentId, Price, Qty, Side, Timestamp, Trade};

use crate::binance::{ArchiveFile, Dataset, interval_length};
use crate::checks::{BarChecker, Quality, TradeChecker};
use crate::error::{DataError, Result};

const FORMAT_VERSION: &str = "1";
/// Version of the conversion from archive to rows. Bump it when the same
/// archive would produce different rows.
const INGEST_VERSION: &str = "1";
const BATCH_ROWS: usize = 64 * 1024;

const KEY_FORMAT: &str = "tape.format";
const KEY_KIND: &str = "tape.kind";
const KEY_SYMBOL: &str = "tape.symbol";
const KEY_INTERVAL: &str = "tape.interval";
const KEY_SOURCE_URL: &str = "tape.source_url";
const KEY_ARCHIVE_SHA256: &str = "tape.archive_sha256";
const KEY_INGEST: &str = "tape.ingest_version";
const KEY_ROWS_SHA256: &str = "tape.rows_sha256";
const KEY_ROWS: &str = "tape.rows";
const KEY_FIRST_TS: &str = "tape.first_ts";
const KEY_LAST_TS: &str = "tape.last_ts";

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    Bars,
    Trades,
}

impl Kind {
    fn as_str(self) -> &'static str {
        match self {
            Kind::Bars => "bars",
            Kind::Trades => "trades",
        }
    }
}

/// What rows are and where they came from, recorded when they are written.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Origin {
    pub symbol: String,
    /// Bar interval as the exchange names it, e.g. `1m`.
    pub interval: Option<String>,
    pub source_url: Option<String>,
    /// SHA-256 of the archive file the rows were read from.
    pub archive_sha256: Option<String>,
}

impl Origin {
    /// Rows with nothing known about them but their symbol.
    pub fn new(symbol: impl Into<String>) -> Self {
        Self {
            symbol: symbol.into(),
            ..Self::default()
        }
    }
}

/// What a stored file contains, read from its metadata without scanning it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FileInfo {
    pub path: PathBuf,
    pub kind: Kind,
    pub symbol: String,
    /// `None` for trades, and for files from before this was recorded. The
    /// same goes for the four fields after it.
    pub interval: Option<String>,
    pub source_url: Option<String>,
    pub archive_sha256: Option<String>,
    pub ingest_version: Option<String>,
    pub rows_sha256: Option<String>,
    pub rows: u64,
    /// Event time of the first and last rows, if the file isn't empty.
    pub span: Option<(Timestamp, Timestamp)>,
}

/// SHA-256 over decoded rows: a tag naming the layout, then every field of
/// every row as a little-endian `i64`, in column order.
struct RowHasher(Sha256);

impl RowHasher {
    fn new(kind: Kind) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(match kind {
            Kind::Bars => "tape-bars-v1\n",
            Kind::Trades => "tape-trades-v1\n",
        });
        Self(hasher)
    }

    fn row<const N: usize>(&mut self, values: [i64; N]) {
        for value in values {
            self.0.update(value.to_le_bytes());
        }
    }

    fn finish(self) -> String {
        hex::encode(self.0.finalize())
    }
}

fn bar_values(bar: &Bar) -> [i64; 7] {
    [
        bar.open_ts.as_nanos(),
        bar.close_ts.as_nanos(),
        bar.open.raw(),
        bar.high.raw(),
        bar.low.raw(),
        bar.close.raw(),
        bar.volume.raw(),
    ]
}

fn trade_values(trade: &Trade) -> [i64; 4] {
    [
        trade.ts.as_nanos(),
        trade.price.raw(),
        trade.qty.raw(),
        i64::from(trade.aggressor == Side::Buy),
    ]
}

fn bar_schema() -> SchemaRef {
    let col = |name| Field::new(name, DataType::Int64, false);
    Arc::new(Schema::new(vec![
        col("open_ts"),
        col("close_ts"),
        col("open"),
        col("high"),
        col("low"),
        col("close"),
        col("volume"),
    ]))
}

fn trade_schema() -> SchemaRef {
    Arc::new(Schema::new(vec![
        Field::new("ts", DataType::Int64, false),
        Field::new("price", DataType::Int64, false),
        Field::new("qty", DataType::Int64, false),
        Field::new("buyer_aggressor", DataType::Boolean, false),
    ]))
}

/// Writes rows of one kind to a temporary file, then renames it into place.
struct Writer {
    // `None` once `finish` has closed it.
    writer: Option<ArrowWriter<File>>,
    tmp_path: PathBuf,
    path: PathBuf,
    kind: Kind,
    origin: Origin,
    hasher: Option<RowHasher>,
    rows: u64,
    first: Option<Timestamp>,
    last: Option<Timestamp>,
}

impl Writer {
    fn create(path: &Path, kind: Kind, origin: &Origin, schema: SchemaRef) -> Result<Self> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let tmp_path = path.with_extension("parquet.tmp");
        let props = WriterProperties::builder()
            .set_compression(Compression::ZSTD(ZstdLevel::try_new(3)?))
            .build();
        let writer = ArrowWriter::try_new(File::create(&tmp_path)?, schema, Some(props))?;
        Ok(Self {
            writer: Some(writer),
            tmp_path,
            path: path.to_owned(),
            kind,
            origin: origin.clone(),
            hasher: Some(RowHasher::new(kind)),
            rows: 0,
            first: None,
            last: None,
        })
    }

    /// Enforces time order while writing, so bad data fails at ingest
    /// instead of silently reordering events during a backtest.
    fn observe<const N: usize>(&mut self, ts: Timestamp, values: [i64; N]) -> Result<()> {
        if let Some(last) = self.last
            && ts < last
        {
            return Err(DataError::OutOfOrder {
                source_name: self.path.display().to_string(),
                previous: last,
                next: ts,
            });
        }
        if let Some(hasher) = &mut self.hasher {
            hasher.row(values);
        }
        self.first.get_or_insert(ts);
        self.last = Some(ts);
        self.rows += 1;
        Ok(())
    }

    fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        let writer = self.writer.as_mut().expect("writer used after finish");
        writer.write(batch)?;
        Ok(())
    }

    fn finish(mut self) -> Result<FileInfo> {
        let rows_sha256 = self.hasher.take().expect("writer finished twice").finish();
        let mut meta = vec![
            (KEY_FORMAT, FORMAT_VERSION.to_owned()),
            (KEY_KIND, self.kind.as_str().to_owned()),
            (KEY_SYMBOL, self.origin.symbol.clone()),
            (KEY_ROWS, self.rows.to_string()),
            (KEY_INGEST, INGEST_VERSION.to_owned()),
            (KEY_ROWS_SHA256, rows_sha256.clone()),
        ];
        let optional = [
            (KEY_INTERVAL, &self.origin.interval),
            (KEY_SOURCE_URL, &self.origin.source_url),
            (KEY_ARCHIVE_SHA256, &self.origin.archive_sha256),
        ];
        for (key, value) in optional {
            if let Some(value) = value {
                meta.push((key, value.clone()));
            }
        }
        if let (Some(first), Some(last)) = (self.first, self.last) {
            meta.push((KEY_FIRST_TS, first.as_nanos().to_string()));
            meta.push((KEY_LAST_TS, last.as_nanos().to_string()));
        }
        let mut writer = self.writer.take().expect("writer finished twice");
        for (key, value) in meta {
            writer.append_key_value_metadata(KeyValue::new(key.to_owned(), value));
        }
        writer.close()?;
        fs::rename(&self.tmp_path, &self.path)?;
        Ok(FileInfo {
            path: self.path.clone(),
            kind: self.kind,
            symbol: self.origin.symbol.clone(),
            interval: self.origin.interval.clone(),
            source_url: self.origin.source_url.clone(),
            archive_sha256: self.origin.archive_sha256.clone(),
            ingest_version: Some(INGEST_VERSION.to_owned()),
            rows_sha256: Some(rows_sha256),
            rows: self.rows,
            span: self.first.zip(self.last),
        })
    }
}

impl Drop for Writer {
    fn drop(&mut self) {
        // Only reached with the temp file still present if writing failed.
        let _ = fs::remove_file(&self.tmp_path);
    }
}

fn int_column(values: Vec<i64>) -> Arc<dyn Array> {
    Arc::new(Int64Array::from(values))
}

/// Writes bars for one symbol, in time order, to `path`.
pub fn write_bars(
    path: &Path,
    origin: &Origin,
    bars: impl IntoIterator<Item = Result<Bar>>,
) -> Result<FileInfo> {
    let schema = bar_schema();
    let mut writer = Writer::create(path, Kind::Bars, origin, schema.clone())?;
    let mut bars = bars.into_iter().peekable();
    while bars.peek().is_some() {
        let mut cols: [Vec<i64>; 7] = Default::default();
        for bar in bars.by_ref().take(BATCH_ROWS) {
            let bar = bar?;
            let values = bar_values(&bar);
            writer.observe(bar.close_ts, values)?;
            for (col, value) in cols.iter_mut().zip(values) {
                col.push(value);
            }
        }
        let batch = RecordBatch::try_new(schema.clone(), cols.map(int_column).to_vec())?;
        writer.write(&batch)?;
    }
    writer.finish()
}

/// Writes trades for one symbol, in time order, to `path`.
pub fn write_trades(
    path: &Path,
    origin: &Origin,
    trades: impl IntoIterator<Item = Result<Trade>>,
) -> Result<FileInfo> {
    let schema = trade_schema();
    let mut writer = Writer::create(path, Kind::Trades, origin, schema.clone())?;
    let mut trades = trades.into_iter().peekable();
    while trades.peek().is_some() {
        let (mut ts, mut price, mut qty, mut buyer) = (vec![], vec![], vec![], vec![]);
        for trade in trades.by_ref().take(BATCH_ROWS) {
            let trade = trade?;
            writer.observe(trade.ts, trade_values(&trade))?;
            ts.push(trade.ts.as_nanos());
            price.push(trade.price.raw());
            qty.push(trade.qty.raw());
            buyer.push(trade.aggressor == Side::Buy);
        }
        let columns = vec![
            int_column(ts),
            int_column(price),
            int_column(qty),
            Arc::new(BooleanArray::from(buyer)) as Arc<dyn Array>,
        ];
        writer.write(&RecordBatch::try_new(schema.clone(), columns)?)?;
    }
    writer.finish()
}

fn format_error(path: &Path, message: impl Into<String>) -> DataError {
    DataError::Format {
        path: path.to_owned(),
        message: message.into(),
    }
}

/// Reads a stored file's metadata without scanning its rows.
pub fn file_info(path: &Path) -> Result<FileInfo> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?;
    info_from_metadata(path, &builder)
}

fn info_from_metadata(
    path: &Path,
    builder: &ParquetRecordBatchReaderBuilder<File>,
) -> Result<FileInfo> {
    let kv = builder
        .metadata()
        .file_metadata()
        .key_value_metadata()
        .ok_or_else(|| format_error(path, "not a tape file (no metadata)"))?;
    let get = |key: &str| {
        kv.iter()
            .find(|entry| entry.key == key)
            .and_then(|entry| entry.value.clone())
    };
    let require = |key: &str| get(key).ok_or_else(|| format_error(path, format!("missing {key}")));

    let format = require(KEY_FORMAT)?;
    if format != FORMAT_VERSION {
        return Err(format_error(
            path,
            format!("unsupported format version {format}"),
        ));
    }
    let kind = match require(KEY_KIND)?.as_str() {
        "bars" => Kind::Bars,
        "trades" => Kind::Trades,
        other => return Err(format_error(path, format!("unknown kind {other}"))),
    };
    let parse_i64 = |key: &str| -> Result<Option<i64>> {
        get(key)
            .map(|v| {
                v.parse()
                    .map_err(|_| format_error(path, format!("bad {key}")))
            })
            .transpose()
    };
    let rows = parse_i64(KEY_ROWS)?.unwrap_or(0) as u64;
    let span = match (parse_i64(KEY_FIRST_TS)?, parse_i64(KEY_LAST_TS)?) {
        (Some(first), Some(last)) => {
            Some((Timestamp::from_nanos(first), Timestamp::from_nanos(last)))
        }
        _ => None,
    };
    Ok(FileInfo {
        path: path.to_owned(),
        kind,
        symbol: require(KEY_SYMBOL)?,
        interval: get(KEY_INTERVAL),
        source_url: get(KEY_SOURCE_URL),
        archive_sha256: get(KEY_ARCHIVE_SHA256),
        ingest_version: get(KEY_INGEST),
        rows_sha256: get(KEY_ROWS_SHA256),
        rows,
        span,
    })
}

fn open(path: &Path, expected: Kind) -> Result<(FileInfo, ParquetRecordBatchReader)> {
    let builder = ParquetRecordBatchReaderBuilder::try_new(File::open(path)?)?;
    let info = info_from_metadata(path, &builder)?;
    if info.kind != expected {
        return Err(format_error(
            path,
            format!(
                "expected {}, found {}",
                expected.as_str(),
                info.kind.as_str()
            ),
        ));
    }
    let reader = builder.with_batch_size(BATCH_ROWS).build()?;
    Ok((info, reader))
}

fn int_col<'a>(path: &Path, batch: &'a RecordBatch, name: &str) -> Result<&'a Int64Array> {
    batch
        .column_by_name(name)
        .and_then(|c| c.as_any().downcast_ref::<Int64Array>())
        .ok_or_else(|| format_error(path, format!("missing int64 column {name}")))
}

/// Streams rows out of a stored file one batch at a time.
struct BatchRows<T> {
    path: PathBuf,
    reader: ParquetRecordBatchReader,
    decode: fn(&Path, &RecordBatch, InstrumentId) -> Result<Vec<T>>,
    instrument: InstrumentId,
    buffer: std::vec::IntoIter<T>,
}

impl<T> Iterator for BatchRows<T> {
    type Item = Result<T>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            if let Some(row) = self.buffer.next() {
                return Some(Ok(row));
            }
            let batch = match self.reader.next()? {
                Ok(batch) => batch,
                Err(err) => return Some(Err(err.into())),
            };
            match (self.decode)(&self.path, &batch, self.instrument) {
                Ok(rows) => self.buffer = rows.into_iter(),
                Err(err) => return Some(Err(err)),
            }
        }
    }
}

fn decode_bars(path: &Path, batch: &RecordBatch, instrument: InstrumentId) -> Result<Vec<Bar>> {
    let [open_ts, close_ts, open, high, low, close, volume] = [
        "open_ts", "close_ts", "open", "high", "low", "close", "volume",
    ]
    .map(|name| int_col(path, batch, name));
    let (open_ts, close_ts, open, high, low, close, volume) =
        (open_ts?, close_ts?, open?, high?, low?, close?, volume?);
    Ok((0..batch.num_rows())
        .map(|i| Bar {
            open_ts: Timestamp::from_nanos(open_ts.value(i)),
            close_ts: Timestamp::from_nanos(close_ts.value(i)),
            instrument,
            open: Price::from_raw(open.value(i)),
            high: Price::from_raw(high.value(i)),
            low: Price::from_raw(low.value(i)),
            close: Price::from_raw(close.value(i)),
            volume: Qty::from_raw(volume.value(i)),
        })
        .collect())
}

fn decode_trades(path: &Path, batch: &RecordBatch, instrument: InstrumentId) -> Result<Vec<Trade>> {
    let ts = int_col(path, batch, "ts")?;
    let price = int_col(path, batch, "price")?;
    let qty = int_col(path, batch, "qty")?;
    let buyer = batch
        .column_by_name("buyer_aggressor")
        .and_then(|c| c.as_any().downcast_ref::<BooleanArray>())
        .ok_or_else(|| format_error(path, "missing boolean column buyer_aggressor"))?;
    Ok((0..batch.num_rows())
        .map(|i| Trade {
            ts: Timestamp::from_nanos(ts.value(i)),
            instrument,
            price: Price::from_raw(price.value(i)),
            qty: Qty::from_raw(qty.value(i)),
            aggressor: if buyer.value(i) {
                Side::Buy
            } else {
                Side::Sell
            },
        })
        .collect())
}

/// Opens a bars file and streams its rows, tagged with `instrument`.
pub fn read_bars(
    path: &Path,
    instrument: InstrumentId,
) -> Result<(FileInfo, impl Iterator<Item = Result<Bar>> + use<>)> {
    let (info, reader) = open(path, Kind::Bars)?;
    let rows = BatchRows {
        path: path.to_owned(),
        reader,
        decode: decode_bars,
        instrument,
        buffer: Vec::new().into_iter(),
    };
    Ok((info, rows))
}

/// Opens a trades file and streams its rows, tagged with `instrument`.
pub fn read_trades(
    path: &Path,
    instrument: InstrumentId,
) -> Result<(FileInfo, impl Iterator<Item = Result<Trade>> + use<>)> {
    let (info, reader) = open(path, Kind::Trades)?;
    let rows = BatchRows {
        path: path.to_owned(),
        reader,
        decode: decode_trades,
        instrument,
        buffer: Vec::new().into_iter(),
    };
    Ok((info, rows))
}

/// Checks that a file holds what its place in the archive says it should.
pub(crate) fn check_identity(info: &FileInfo, expected: &ArchiveFile) -> Result<()> {
    let wrong = |what: &str, found: &str, wanted: &str| {
        Err(format_error(
            &info.path,
            format!("holds {what} {found}, expected {wanted}"),
        ))
    };
    if info.symbol != expected.symbol {
        return wrong("symbol", &info.symbol, &expected.symbol);
    }
    let kind = match expected.dataset {
        Dataset::Klines { .. } => Kind::Bars,
        Dataset::AggTrades => Kind::Trades,
    };
    if info.kind != kind {
        return wrong("kind", info.kind.as_str(), kind.as_str());
    }
    if let (Some(found), Some(wanted)) = (info.interval.as_deref(), expected.interval())
        && found != wanted
    {
        return wrong("interval", found, wanted);
    }
    Ok(())
}

/// Everything known about a stored file after reading all of it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Scan {
    pub info: FileInfo,
    /// SHA-256 of the decoded rows, computed now and equal to the recorded
    /// one if there is one.
    pub rows_sha256: String,
    /// Gaps and irregular bars. Always empty for trades.
    pub quality: Quality,
}

/// Reads a whole file, checking every row and the recorded hash. `expected`
/// says which archive file it should hold; without it, the file name does.
pub fn scan(path: &Path, expected: Option<&ArchiveFile>) -> Result<Scan> {
    let info = file_info(path)?;
    let from_name = || ArchiveFile::from_stem(path.file_stem()?.to_str()?);
    let expected = expected.cloned().or_else(from_name);
    if let Some(expected) = &expected {
        check_identity(&info, expected)?;
    }
    let invalid = |message: String| DataError::Invalid {
        source_name: path.display().to_string(),
        message,
    };
    let window = expected.as_ref().map(|file| file.period.window());

    let mut hasher = RowHasher::new(info.kind);
    let mut rows = 0;
    let mut quality = Quality::default();
    match info.kind {
        Kind::Bars => {
            let interval = expected
                .as_ref()
                .and_then(ArchiveFile::interval)
                .or(info.interval.as_deref());
            let length = match interval {
                Some(interval) => interval_length(interval).map_err(&invalid)?,
                None => None,
            };
            let mut checker = BarChecker::new(length, window);
            for bar in read_bars(path, InstrumentId(0))?.1 {
                let bar = bar?;
                checker.observe(&bar).map_err(&invalid)?;
                hasher.row(bar_values(&bar));
                rows += 1;
            }
            quality = checker.finish().map_err(&invalid)?;
        }
        Kind::Trades => {
            let mut checker = TradeChecker::new(window);
            for trade in read_trades(path, InstrumentId(0))?.1 {
                let trade = trade?;
                checker.observe(&trade).map_err(&invalid)?;
                hasher.row(trade_values(&trade));
                rows += 1;
            }
            checker.finish().map_err(&invalid)?;
        }
    }
    if rows != info.rows {
        return Err(invalid(format!(
            "holds {rows} rows but records {}; the file is damaged",
            info.rows
        )));
    }
    let rows_sha256 = hasher.finish();
    if let Some(recorded) = &info.rows_sha256
        && *recorded != rows_sha256
    {
        return Err(invalid(format!(
            "rows hash to {rows_sha256} but {recorded} was recorded when the file was written; \
             it has been changed or damaged"
        )));
    }
    Ok(Scan {
        info,
        rows_sha256,
        quality,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use tape_core::TimeDelta;

    fn sample_bars(n: usize) -> Vec<Bar> {
        let start = Timestamp::from_ymd(2024, 1, 1);
        (0..n)
            .map(|i| {
                let open_ts = start + TimeDelta::from_mins(i as i64);
                let base = Price::from_raw(4_200_000_000_000 + i as i64 * 1_000_001);
                Bar {
                    open_ts,
                    close_ts: open_ts + TimeDelta::from_mins(1),
                    instrument: InstrumentId(3),
                    open: base,
                    high: base + Price::from_raw(5_000),
                    low: base - Price::from_raw(7_000),
                    close: base + Price::from_raw(1),
                    volume: Qty::from_raw(123_456_789 + i as i64),
                }
            })
            .collect()
    }

    #[test]
    fn bars_round_trip_exactly_across_batches() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bars/BTCUSDT-1m.parquet");
        let bars = sample_bars(BATCH_ROWS * 2 + 17);
        let info =
            write_bars(&path, &Origin::new("BTCUSDT"), bars.iter().cloned().map(Ok)).unwrap();
        assert_eq!(info.rows, bars.len() as u64);
        assert_eq!(
            info.span,
            Some((bars[0].close_ts, bars.last().unwrap().close_ts))
        );
        assert!(!path.with_extension("parquet.tmp").exists());

        let (read_info, rows) = read_bars(&path, InstrumentId(3)).unwrap();
        assert_eq!(read_info, info);
        let back: Vec<Bar> = rows.collect::<Result<_>>().unwrap();
        assert_eq!(back, bars);
    }

    #[test]
    fn trades_round_trip_exactly() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.parquet");
        let start = Timestamp::from_ymd(2025, 6, 1);
        let trades: Vec<Trade> = (0..1_000)
            .map(|i| Trade {
                ts: start + TimeDelta::from_micros(i * 37),
                instrument: InstrumentId(9),
                price: Price::from_raw(6_500_000_000_000 + i),
                qty: Qty::from_raw(1 + i * 3),
                aggressor: if i % 3 == 0 { Side::Sell } else { Side::Buy },
            })
            .collect();
        write_trades(
            &path,
            &Origin::new("BTCUSDT"),
            trades.iter().cloned().map(Ok),
        )
        .unwrap();
        let (info, rows) = read_trades(&path, InstrumentId(9)).unwrap();
        assert_eq!(info.kind, Kind::Trades);
        assert_eq!(rows.collect::<Result<Vec<_>>>().unwrap(), trades);
    }

    #[test]
    fn refuses_out_of_order_rows_and_leaves_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("bad.parquet");
        let mut bars = sample_bars(3);
        bars.swap(1, 2);
        let err = write_bars(&path, &Origin::new("BTCUSDT"), bars.into_iter().map(Ok)).unwrap_err();
        assert!(matches!(err, DataError::OutOfOrder { .. }), "{err}");
        assert!(!path.exists());
        assert!(!path.with_extension("parquet.tmp").exists());
    }

    #[test]
    fn rejects_reading_the_wrong_kind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("b.parquet");
        write_bars(
            &path,
            &Origin::new("BTCUSDT"),
            sample_bars(2).into_iter().map(Ok),
        )
        .unwrap();
        let err = read_trades(&path, InstrumentId(1)).err().unwrap();
        assert!(err.to_string().contains("expected trades, found bars"));
    }

    #[test]
    fn empty_files_have_no_span() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.parquet");
        let info = write_bars(&path, &Origin::new("BTCUSDT"), std::iter::empty()).unwrap();
        assert_eq!((info.rows, info.span), (0, None));
        assert_eq!(file_info(&path).unwrap(), info);
    }

    /// Writes a file the way tape did before it recorded provenance.
    fn write_legacy(path: &Path, symbol: &str, bars: &[Bar]) {
        let props = WriterProperties::builder().build();
        let mut writer =
            ArrowWriter::try_new(File::create(path).unwrap(), bar_schema(), Some(props)).unwrap();
        let mut cols: [Vec<i64>; 7] = Default::default();
        for bar in bars {
            for (col, value) in cols.iter_mut().zip(bar_values(bar)) {
                col.push(value);
            }
        }
        let batch = RecordBatch::try_new(bar_schema(), cols.map(int_column).to_vec()).unwrap();
        writer.write(&batch).unwrap();
        for (key, value) in [
            (KEY_FORMAT, "1".to_owned()),
            (KEY_KIND, "bars".to_owned()),
            (KEY_SYMBOL, symbol.to_owned()),
            (KEY_ROWS, bars.len().to_string()),
        ] {
            writer.append_key_value_metadata(KeyValue::new(key.to_owned(), value));
        }
        writer.close().unwrap();
    }

    fn january() -> ArchiveFile {
        ArchiveFile::from_stem("BTCUSDT-1m-2024-01").unwrap()
    }

    #[test]
    fn files_without_provenance_load_with_the_same_content_hash() {
        let dir = tempfile::tempdir().unwrap();
        let bars = sample_bars(100);
        let old = dir.path().join("old.parquet");
        write_legacy(&old, "BTCUSDT", &bars);
        let new = dir.path().join("new.parquet");
        write_bars(&new, &Origin::new("BTCUSDT"), bars.into_iter().map(Ok)).unwrap();

        let old = scan(&old, Some(&january())).unwrap();
        let new = scan(&new, Some(&january())).unwrap();
        assert_eq!(old.info.rows_sha256, None);
        assert_eq!(old.rows_sha256, new.rows_sha256);
        assert_eq!(new.info.rows_sha256.as_ref(), Some(&new.rows_sha256));
    }

    #[test]
    fn a_file_in_the_wrong_place_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("BTCUSDT-1m-2024-01.parquet");
        let write = |symbol: &str, interval: Option<&str>| {
            let origin = Origin {
                interval: interval.map(str::to_owned),
                ..Origin::new(symbol)
            };
            write_bars(&path, &origin, sample_bars(3).into_iter().map(Ok)).unwrap();
        };
        write("ETHUSDT", None);
        let err = scan(&path, Some(&january())).unwrap_err().to_string();
        assert!(
            err.contains("holds symbol ETHUSDT, expected BTCUSDT"),
            "{err}"
        );
        // `tape data info` has only the file name to go by.
        assert_eq!(scan(&path, None).unwrap_err().to_string(), err);

        write("BTCUSDT", Some("5m"));
        let err = scan(&path, Some(&january())).unwrap_err().to_string();
        assert!(err.contains("holds interval 5m, expected 1m"), "{err}");

        // Without a recorded interval, the bars themselves give it away.
        write("BTCUSDT", None);
        let hourly = ArchiveFile::from_stem("BTCUSDT-1h-2024-01").unwrap();
        let err = scan(&path, Some(&hourly)).unwrap_err().to_string();
        assert!(err.contains("data for another one"), "{err}");
        let february = ArchiveFile::from_stem("BTCUSDT-1m-2024-02").unwrap();
        let err = scan(&path, Some(&february)).unwrap_err().to_string();
        assert!(err.contains("outside the period"), "{err}");
    }

    #[test]
    fn a_wrong_recorded_hash_is_caught() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.parquet");
        let schema = bar_schema();
        let mut writer =
            Writer::create(&path, Kind::Bars, &Origin::new("BTCUSDT"), schema.clone()).unwrap();
        let bars = sample_bars(2);
        let mut cols: [Vec<i64>; 7] = Default::default();
        for bar in &bars {
            writer.observe(bar.close_ts, bar_values(bar)).unwrap();
            for (col, value) in cols.iter_mut().zip(bar_values(bar)) {
                col.push(value + 1); // what is stored isn't what was hashed
            }
        }
        writer
            .write(&RecordBatch::try_new(schema, cols.map(int_column).to_vec()).unwrap())
            .unwrap();
        writer.finish().unwrap();
        let err = scan(&path, None).unwrap_err().to_string();
        assert!(err.contains("changed or damaged"), "{err}");
    }
}
