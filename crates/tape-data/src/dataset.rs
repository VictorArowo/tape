//! Several stored files of bars, checked and read as one stream.

use tape_core::{Bar, InstrumentId, Timestamp};

use crate::binance::{ArchiveFile, Dataset, Period};
use crate::error::{DataError, Result};
use crate::fetch::Fetcher;
use crate::store::{self, Scan};

/// One stored file and what checking it found.
#[derive(Clone, Debug)]
pub struct DatasetFile {
    pub archive: ArchiveFile,
    pub scan: Scan,
}

/// Bars for one symbol over a list of periods. Opening a dataset reads every
/// row once, to check it and hash it, so a backtest never starts on data
/// that fails half way through or isn't what its file name says.
#[derive(Clone, Debug)]
pub struct BarDataset {
    pub files: Vec<DatasetFile>,
}

impl BarDataset {
    pub fn open(
        fetcher: &Fetcher,
        symbol: &str,
        interval: &str,
        periods: &[Period],
    ) -> Result<Self> {
        let files = periods
            .iter()
            .map(|period| {
                let dataset = Dataset::Klines {
                    interval: interval.to_owned(),
                };
                let archive = ArchiveFile::new(symbol, dataset, *period);
                let path = fetcher.parquet_path(&archive);
                if !path.exists() {
                    return Err(DataError::Missing {
                        file: archive.stem(),
                        command: format!(
                            "tape data fetch {} --klines {interval} --from {}",
                            archive.symbol,
                            period.suffix()
                        ),
                    });
                }
                let scan = store::scan(&path, Some(&archive))?;
                Ok(DatasetFile { archive, scan })
            })
            .collect::<Result<_>>()?;
        Ok(Self { files })
    }

    /// Streams every bar in order, tagged with `instrument`.
    pub fn bars(
        &self,
        instrument: InstrumentId,
    ) -> Result<impl Iterator<Item = Result<Bar>> + use<>> {
        let streams = self
            .files
            .iter()
            .map(|file| Ok(store::read_bars(&file.scan.info.path, instrument)?.1))
            .collect::<Result<Vec<_>>>()?;
        Ok(streams.into_iter().flatten())
    }

    /// Event time of the first and last bars.
    pub fn span(&self) -> Option<(Timestamp, Timestamp)> {
        let first = self.files.first()?.scan.info.span?.0;
        let last = self.files.last()?.scan.info.span?.1;
        Some((first, last))
    }

    /// Gaps and irregular bars in every file, one line each.
    pub fn notes(&self) -> Vec<String> {
        self.files
            .iter()
            .flat_map(|file| {
                let stem = file.archive.stem();
                file.scan
                    .quality
                    .notes()
                    .into_iter()
                    .map(move |note| format!("{stem}: {note}"))
            })
            .collect()
    }
}
