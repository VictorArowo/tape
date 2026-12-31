//! Market data for tape.
//!
//! - [`binance`] parses Binance's public archive (bars and trades) into
//!   `tape-core` types, exactly.
//! - [`fetch`] downloads archive files, verifies their checksums and converts
//!   them to Parquet.
//! - [`store`] reads and writes the Parquet files.
//! - [`checks`] is what bars and trades must satisfy, at conversion and at
//!   every load.
//! - [`dataset`] opens several files as one checked stream of bars.
//! - [`merge`] combines several time-ordered streams into one.

pub mod binance;
pub mod checks;
pub mod dataset;
pub mod error;
pub mod fetch;
pub mod merge;
pub mod store;

pub use checks::Quality;
pub use dataset::BarDataset;
pub use error::{DataError, Result};
pub use fetch::Fetcher;
pub use merge::Merge;
