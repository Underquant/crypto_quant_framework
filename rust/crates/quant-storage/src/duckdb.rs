//! Thin DuckDB query helper over the Parquet layout written by
//! [`crate::ParquetStore`].
//!
//! The engine runs real DuckDB SQL against the hive-partitioned files:
//! `read_parquet(<glob>, hive_partitioning=true)` exposes the partition
//! columns (`venue`, `market_type`, `symbol`, `date`, `hour`) from the
//! directory names, while `timestamp_ms`, decimals and JSON payloads come from
//! the Parquet columns themselves.

use std::fmt;
use std::path::Path;

use duckdb::{Connection, Params, Row};

use crate::error::{Result, StorageError};
use crate::schema::{TableKind, RAW_LAYER_DIR, STANDARDIZED_LAYER_DIR};

/// Storage layer a glob should target.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StorageLayer {
    /// `<root>/raw/venue=.../...`
    Raw,
    /// `<root>/standardized/<table>/venue=.../...`
    Standardized,
}

impl StorageLayer {
    /// Lower-case layer name matching the directory (`raw` / `standardized`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Raw => RAW_LAYER_DIR,
            Self::Standardized => STANDARDIZED_LAYER_DIR,
        }
    }
}

impl fmt::Display for StorageLayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Build the DuckDB glob pattern selecting every Parquet file of
/// `(layer, table)` under `root`:
///
/// - raw: `<abs root>/raw/venue=*/market_type=*/symbol=*/date=*/hour=*/*.parquet`
/// - standardized: `<abs root>/standardized/<table>/venue=*/.../*.parquet`
///
/// Use it as `read_parquet('<glob>', hive_partitioning=true)`. The root is
/// made absolute against the current working directory so the SQL does not
/// depend on DuckDB's notion of relative paths.
///
/// # Errors
///
/// - [`StorageError::InvalidQuery`] when `table` does not belong to `layer`
///   (only [`TableKind::Raw`] lives in [`StorageLayer::Raw`]; standardized
///   tables live in [`StorageLayer::Standardized`]).
/// - [`StorageError::Io`] when the absolute path cannot be computed.
pub fn glob(root: impl AsRef<Path>, layer: StorageLayer, table: TableKind) -> Result<String> {
    let belongs = match layer {
        StorageLayer::Raw => table.is_raw(),
        StorageLayer::Standardized => !table.is_raw(),
    };
    if !belongs {
        return Err(StorageError::InvalidQuery(format!(
            "table {table:?} does not belong to layer {layer}"
        )));
    }
    let absolute = std::path::absolute(root.as_ref())?;
    let dir = match layer {
        StorageLayer::Raw => absolute.join(RAW_LAYER_DIR),
        StorageLayer::Standardized => absolute.join(STANDARDIZED_LAYER_DIR).join(table.as_str()),
    };
    let pattern = dir
        .join("venue=*")
        .join("market_type=*")
        .join("symbol=*")
        .join("date=*")
        .join("hour=*")
        .join("*.parquet");
    Ok(pattern.to_string_lossy().replace('\\', "/"))
}

/// In-process DuckDB connection wrapper with small typed query helpers.
pub struct DuckDbEngine {
    conn: Connection,
}

impl fmt::Debug for DuckDbEngine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DuckDbEngine").finish_non_exhaustive()
    }
}

impl DuckDbEngine {
    /// Open an in-memory DuckDB database.
    ///
    /// # Errors
    ///
    /// [`StorageError::DuckDb`] when the database cannot be opened.
    pub fn in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory().map_err(duck)?;
        Ok(Self { conn })
    }

    /// Open (or create) a file-backed DuckDB database at `path`.
    ///
    /// # Errors
    ///
    /// [`StorageError::DuckDb`] when the database cannot be opened.
    pub fn open(path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(path).map_err(duck)?;
        Ok(Self { conn })
    }

    /// Glob pattern for `read_parquet(..., hive_partitioning=true)`; see
    /// [`glob`].
    ///
    /// # Errors
    ///
    /// Same as [`glob`].
    pub fn glob(root: impl AsRef<Path>, layer: StorageLayer, table: TableKind) -> Result<String> {
        glob(root, layer, table)
    }

    /// Execute `sql` with positional parameters and map every row with `map`.
    ///
    /// # Errors
    ///
    /// [`StorageError::DuckDb`] for SQL errors and errors returned by `map`.
    pub fn query_rows<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<Vec<T>>
    where
        P: Params,
        F: FnMut(&Row<'_>) -> duckdb::Result<T>,
    {
        let mut statement = self.conn.prepare(sql).map_err(duck)?;
        let rows = statement.query_map(params, map).map_err(duck)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row.map_err(duck)?);
        }
        Ok(out)
    }

    /// Execute a parameterless query and return the first column of every row
    /// as `String` (use `CAST(... AS VARCHAR)` for non-string columns).
    ///
    /// # Errors
    ///
    /// [`StorageError::DuckDb`] for SQL errors or non-castable values.
    pub fn query_strings(&self, sql: &str) -> Result<Vec<String>> {
        self.query_rows(sql, [], |row| row.get::<_, String>(0))
    }

    /// [`Self::query_strings`] with positional parameters.
    ///
    /// # Errors
    ///
    /// [`StorageError::DuckDb`] for SQL errors or non-castable values.
    pub fn query_strings_with_params(&self, sql: &str, params: &[&str]) -> Result<Vec<String>> {
        self.query_rows(
            sql,
            duckdb::params_from_iter(params.iter().copied()),
            |row| row.get::<_, String>(0),
        )
    }

    /// Execute a parameterless query and return the first column of every row
    /// as `i64`.
    ///
    /// # Errors
    ///
    /// [`StorageError::DuckDb`] for SQL errors or non-integer values.
    pub fn query_i64(&self, sql: &str) -> Result<Vec<i64>> {
        self.query_rows(sql, [], |row| row.get::<_, i64>(0))
    }

    /// [`Self::query_i64`] with `i64` positional parameters (for example a
    /// `timestamp_ms >= ? AND timestamp_ms < ?` window).
    ///
    /// # Errors
    ///
    /// [`StorageError::DuckDb`] for SQL errors or non-integer values.
    pub fn query_i64_with_params(&self, sql: &str, params: &[i64]) -> Result<Vec<i64>> {
        self.query_rows(
            sql,
            duckdb::params_from_iter(params.iter().copied()),
            |row| row.get::<_, i64>(0),
        )
    }

    /// Run a parameterless query and return its single `i64` value (first
    /// column of the first row).
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidQuery`] when the query returns no row.
    /// - [`StorageError::DuckDb`] for SQL errors or non-integer values.
    pub fn scalar_i64(&self, sql: &str) -> Result<i64> {
        self.query_row(sql, [], |row| row.get::<_, i64>(0))
    }

    /// [`Self::scalar_i64`] with `i64` positional parameters.
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidQuery`] when the query returns no row.
    /// - [`StorageError::DuckDb`] for SQL errors or non-integer values.
    pub fn scalar_i64_with_params(&self, sql: &str, params: &[i64]) -> Result<i64> {
        self.query_row(
            sql,
            duckdb::params_from_iter(params.iter().copied()),
            |row| row.get::<_, i64>(0),
        )
    }

    /// Run a parameterless query and return its single `String` value.
    ///
    /// # Errors
    ///
    /// - [`StorageError::InvalidQuery`] when the query returns no row.
    /// - [`StorageError::DuckDb`] for SQL errors or non-string values.
    pub fn scalar_string(&self, sql: &str) -> Result<String> {
        self.query_row(sql, [], |row| row.get::<_, String>(0))
    }

    /// Execute a statement that returns no rows (e.g. `CREATE VIEW`).
    ///
    /// # Errors
    ///
    /// [`StorageError::DuckDb`] for SQL errors.
    pub fn execute(&self, sql: &str) -> Result<()> {
        self.conn.execute_batch(sql).map_err(duck)?;
        Ok(())
    }

    fn query_row<T, P, F>(&self, sql: &str, params: P, map: F) -> Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> duckdb::Result<T>,
    {
        match self.conn.query_row(sql, params, map) {
            Ok(value) => Ok(value),
            Err(duckdb::Error::QueryReturnedNoRows) => Err(StorageError::InvalidQuery(format!(
                "query returned no rows: {sql}"
            ))),
            Err(err) => Err(duck(err)),
        }
    }
}

fn duck(err: duckdb::Error) -> StorageError {
    StorageError::DuckDb(err.to_string())
}
