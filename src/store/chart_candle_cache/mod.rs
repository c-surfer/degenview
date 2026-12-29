//! A regenerable on-disk cache of chart candles, for the pairs the user follows: the assets of
//! the Favorites list on the favorite timeframes (Settings ▸ Storage switches it on).
//!
//! The cache lives in its own directory of the cache root (`chart-candles/candle-cache.sqlite`,
//! beside the other regenerable kinds) and never in `candles/`, where MetaTrader's kept candles
//! live and pruning evicts the oldest. Each series holds at most [`MAX_BARS`] newest bars in the
//! `candle` window, plus older pages fetched for pagination in separate tables with their proven
//! covered ranges, keyed by source, canonical symbol, shown session and timeframe label. The file
//! has a layout version in `PRAGMA user_version`; a file written by a newer build is left
//! untouched and treated as unavailable, a damaged one is dropped and recreated lazily.
//!
//! Everything here is a cache: a read that fails is a miss, a write that fails is dropped, and
//! neither reaches the UI as an error.

use crate::model::watchlist::Watchlist;
use crate::paths;
use crate::store::Store;
use degenview_market_core::market::session::SessionMode;
use degenview_market_core::{DataSource, InstrumentId, Kline, Timeframe};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};
use std::time::{Duration, Instant};

/// The directory under the cache root, and the database file in it.
pub const DIRECTORY: &str = "chart-candles";
pub const FILE_NAME: &str = "candle-cache.sqlite";
/// The layout of the database, stamped in `PRAGMA user_version`.
pub const SCHEMA_VERSION: i64 = 2;
/// The newest bars a series keeps.
pub const MAX_BARS: usize = 5_000;
/// The `setting` key that switches the cache on. Local to this computer, off until switched on.
pub const ENABLED_KEY: &str = "storage.cacheCandles";

/// How often a refresh rewrites a series while its newest bar has not changed. An initial load,
/// a new bar and an older page are written at once.
const REFRESH_WRITE_INTERVAL: Duration = Duration::from_secs(30);

/// The path of the cache file under a cache root.
pub fn cache_file_in(cache_root: &Path) -> PathBuf {
    cache_root.join(DIRECTORY).join(FILE_NAME)
}

/// Which series of the cache one market read belongs to.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct SeriesKey {
    pub source: DataSource,
    /// The market's canonical symbol (`InstrumentId::canonical_symbol`).
    pub symbol: String,
    pub session: SessionMode,
    pub length: Timeframe,
}

impl SeriesKey {
    /// The key for `source` and any spelling of its market: aliases canonicalize to one symbol,
    /// the same way `InstrumentId::key` identifies a watchlist row.
    pub fn new(source: DataSource, symbol: &str, session: SessionMode, length: Timeframe) -> Self {
        Self {
            source,
            symbol: InstrumentId::new(source, symbol).canonical_symbol(),
            session,
            length,
        }
    }

    /// The market's identity as `InstrumentId::key` spells it, which is what Favorites stores.
    pub fn asset_key(&self) -> String {
        format!("{}:{}", self.source.watchlist_slug(), self.symbol)
    }
}

fn session_key(session: SessionMode) -> &'static str {
    match session {
        SessionMode::Regular => "regular",
        SessionMode::Extended => "extended",
        SessionMode::Hours24 => "hours24",
        SessionMode::Hours23 => "hours23",
    }
}

/// The assets and timeframes the cache may hold at this moment.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct AllowedSeries {
    /// `InstrumentId::key()` of each Favorites instrument (cards excluded).
    assets: HashSet<String>,
    /// `Timeframe::label()` of each favorite timeframe.
    timeframes: HashSet<String>,
}

impl AllowedSeries {
    #[cfg(test)]
    pub fn new(
        assets: impl IntoIterator<Item = String>,
        timeframes: impl IntoIterator<Item = String>,
    ) -> Self {
        Self {
            assets: assets.into_iter().collect(),
            timeframes: timeframes.into_iter().collect(),
        }
    }

    /// The allowed pairs from the saved lists and favorite timeframes.
    pub fn from_lists(lists: &[Watchlist], timeframes: &[Timeframe]) -> Self {
        let assets = lists
            .iter()
            .filter(|list| list.is_favorites)
            .flat_map(|list| list.instruments())
            .filter(|item| item.card.is_none())
            .map(|item| item.instrument.key())
            .collect();
        let timeframes = timeframes
            .iter()
            .map(|timeframe| timeframe.label().to_owned())
            .collect();
        Self { assets, timeframes }
    }

    pub fn allows(&self, key: &SeriesKey) -> bool {
        let length = key.length.label();
        self.timeframes.contains(&length) && self.assets.contains(&key.asset_key())
    }

    fn allows_parts(&self, source_slug: &str, symbol: &str, length: &str) -> bool {
        self.timeframes.contains(length) && self.assets.contains(&format!("{source_slug}:{symbol}"))
    }
}

/// Whether `source`'s bars of `symbol` always come from one feed, so a series kept between runs
/// is never joined with candles of another feed. Alpaca moves its non-option bars between IEX
/// and SIP when the account plan changes, and its in-process feed revision is not a durable
/// identity to store on disk; such pairs are therefore not cached on disk at all.
pub fn stable_feed(source: DataSource, symbol: &str) -> bool {
    let follows_plan = |source: DataSource, symbol: &str| {
        source == DataSource::Alpaca && source.option(symbol).is_none()
    };
    !follows_plan(source, symbol)
        && source
            .legs(symbol)
            .iter()
            .all(|leg| !follows_plan(leg.source, &leg.symbol))
}

/// Whether a source can take part in the candle cache at all: not a formula or the user's own
/// series (their history is theirs and may be rewritten), not a terminal's local bars (its own
/// shelf and clock), not a line or prediction market (whose points and outcomes are not candles
/// to replay from disk), and not a market whose feed can move between feeds.
pub fn eligible_source(source: DataSource, symbol: &str, choices_empty: bool) -> bool {
    choices_empty
        && !matches!(
            source,
            DataSource::Formula | DataSource::Custom | DataSource::MetaTrader
        )
        && !source.is_line_chart()
        && !source.is_prediction_market()
        && !source.restates_history(symbol)
        && !source.reads_own_data(symbol)
        && stable_feed(source, symbol)
}

/// Normalizes bars before they are stored or handed back: finite OHLC only, non-finite volume is
/// zero, sorted by open time with the later duplicate kept, and high/low widened to cover open
/// and close. Mirrors `degenview_market::candles::normalize` without making the store depend on
/// the market crate.
pub fn normalize_bars(mut bars: Vec<Kline>) -> Vec<Kline> {
    bars.retain(|bar| {
        [bar.open, bar.high, bar.low, bar.close]
            .iter()
            .all(|price| price.is_finite())
    });
    bars.sort_by_key(|bar| bar.open_time);
    bars.reverse();
    bars.dedup_by_key(|bar| bar.open_time);
    bars.reverse();
    for bar in &mut bars {
        bar.high = bar.high.max(bar.open).max(bar.close);
        bar.low = bar.low.min(bar.open).min(bar.close);
        if !bar.volume.is_finite() {
            bar.volume = 0.0;
        }
    }
    bars
}

/// The bars of an older page that the store actually keeps: normalized, after time 0 and before
/// `end_ms`, and trimmed to its newest `max`. Coverage is decided from these bars rather than
/// the raw answer, so filtered or trimmed bars never teach false coverage.
pub fn normalize_older_bars(bars: &[Kline], end_ms: i64, max: usize) -> Vec<Kline> {
    let mut bars = normalize_bars(bars.to_vec());
    bars.retain(|bar| bar.open_time >= 0 && bar.open_time < end_ms);
    if bars.len() > max {
        bars.drain(..bars.len() - max);
    }
    bars
}

const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS series (
     id INTEGER PRIMARY KEY,
     source TEXT NOT NULL,
     symbol TEXT NOT NULL,
     session TEXT NOT NULL,
     length TEXT NOT NULL,
     updated_at_ms INTEGER NOT NULL,
     UNIQUE (source, symbol, session, length)
 );
 CREATE TABLE IF NOT EXISTS candle (
     series INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
     open_time INTEGER NOT NULL,
     close_time INTEGER NOT NULL,
     open REAL NOT NULL,
     high REAL NOT NULL,
     low REAL NOT NULL,
     close REAL NOT NULL,
     volume REAL NOT NULL,
     PRIMARY KEY (series, open_time)
 ) WITHOUT ROWID;
 CREATE TABLE IF NOT EXISTS older_candle (
     series INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
     open_time INTEGER NOT NULL,
     close_time INTEGER NOT NULL,
     open REAL NOT NULL,
     high REAL NOT NULL,
     low REAL NOT NULL,
     close REAL NOT NULL,
     volume REAL NOT NULL,
     PRIMARY KEY (series, open_time)
 ) WITHOUT ROWID;
 CREATE TABLE IF NOT EXISTS older_span (
     series INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
     start_ms INTEGER NOT NULL,
     end_ms INTEGER NOT NULL,
     PRIMARY KEY (series, start_ms)
 ) WITHOUT ROWID;";

enum OpenFailure {
    /// Written by a newer build: left as it is.
    Unavailable,
    /// Not a database or damaged: removed and recreated.
    Corrupt,
    /// A permission or I/O refusal: try again later, touch nothing.
    Other,
}

fn is_corruption(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::DatabaseCorrupt
                || code.extended_code == rusqlite::ffi::SQLITE_NOTADB
    )
}

/// The URI of a file opened read-only, so reading its layout does not change it. Without a WAL
/// file the main file is complete, and `immutable=1` keeps SQLite from creating `-shm`/`-wal`
/// beside it; with a WAL file the frame there may carry the newest layout stamp, so that one is
/// read too with `readonly_shm=1`, which opens an existing `-shm` read-only and never creates one.
/// (Without `-shm` SQLite cannot open the WAL safely read-only, and the caller leaves the files
/// alone instead of creating a sidecar.)
fn readonly_uri(path: &Path, with_wal: bool) -> String {
    use std::fmt::Write;
    let mut uri = String::from("file:");
    for byte in path.to_string_lossy().bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'/' | b':' | b'-' | b'_' | b'.' | b'~' => {
                uri.push(char::from(byte));
            }
            b'\\' => uri.push('/'),
            _ => {
                let _ = write!(uri, "%{byte:02X}");
            }
        }
    }
    if with_wal {
        uri.push_str("?mode=ro&readonly_shm=1");
    } else {
        uri.push_str("?mode=ro&immutable=1");
    }
    uri
}

/// Reads the layout stamp of an existing file without changing it. A WAL that cannot be read
/// safely (for example without an existing `-shm`) makes the cache unavailable rather than
/// touching or creating any file beside it.
fn file_version(path: &Path) -> Result<i64, OpenFailure> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let with_wal = sidecar(path, "-wal").exists();
    let classify = |error: rusqlite::Error| {
        let transient = matches!(
            &error,
            rusqlite::Error::SqliteFailure(code, _)
                if matches!(
                    code.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                )
        );
        if with_wal && !transient && !is_corruption(&error) {
            OpenFailure::Unavailable
        } else {
            classify_open(error)
        }
    };
    let connection =
        Connection::open_with_flags(readonly_uri(path, with_wal), flags).map_err(classify)?;
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(classify)?;
    connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(classify)
}

/// Whether the cache file at `path` belongs to a newer build, or its WAL cannot be read safely:
/// such a file must be left untouched by clears and removals, including its sidecars.
fn file_is_unavailable(path: &Path) -> bool {
    match file_version(path) {
        Err(OpenFailure::Unavailable) => true,
        Ok(version) => !(0..=SCHEMA_VERSION).contains(&version),
        Err(_) => false,
    }
}

fn open_file(path: &Path) -> Result<Connection, OpenFailure> {
    if path.exists() {
        let version = file_version(path)?;
        if !(0..=SCHEMA_VERSION).contains(&version) {
            return Err(OpenFailure::Unavailable);
        }
    } else if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|_| OpenFailure::Other)?;
    }
    let connection = Connection::open(path).map_err(classify_open)?;
    // Check again before any changing pragma: a file that became newer while we got here is still
    // left alone.
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(classify_open)?;
    if !(0..=SCHEMA_VERSION).contains(&version) {
        return Err(OpenFailure::Unavailable);
    }
    configure(&connection)?;
    connection.execute_batch(SCHEMA).map_err(classify_open)?;
    connection
        .pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(classify_open)?;
    Ok(connection)
}

#[cfg(test)]
fn open_memory() -> rusqlite::Result<Connection> {
    let connection = Connection::open_in_memory()?;
    configure_memory(&connection)?;
    connection.execute_batch(SCHEMA)?;
    connection.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    Ok(connection)
}

fn configure(connection: &Connection) -> Result<(), OpenFailure> {
    connection
        .busy_timeout(Duration::from_secs(5))
        .map_err(classify_open)?;
    connection
        .pragma_update(None, "journal_mode", "WAL")
        .map_err(classify_open)?;
    connection
        .pragma_update(None, "synchronous", "NORMAL")
        .map_err(classify_open)?;
    connection
        .pragma_update(None, "foreign_keys", "ON")
        .map_err(classify_open)?;
    Ok(())
}

#[cfg(test)]
fn configure_memory(connection: &Connection) -> rusqlite::Result<()> {
    connection.busy_timeout(Duration::from_secs(5))?;
    connection.pragma_update(None, "foreign_keys", "ON")?;
    Ok(())
}

fn classify_open(error: rusqlite::Error) -> OpenFailure {
    if is_corruption(&error) {
        OpenFailure::Corrupt
    } else {
        OpenFailure::Other
    }
}

fn sidecar(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn remove_db_files(path: &Path) {
    if file_is_unavailable(path) {
        return;
    }
    for file in [
        path.to_path_buf(),
        sidecar(path, "-wal"),
        sidecar(path, "-shm"),
        sidecar(path, "-journal"),
    ] {
        let _ = fs::remove_file(file);
    }
    if let Some(parent) = path.parent() {
        let _ = fs::remove_dir(parent);
    }
}

/// Whether the candle-cache database under `cache_root` belongs to a newer build and must be
/// kept when the cache folder is swept.
pub(crate) fn directory_has_newer_cache(cache_root: &Path) -> bool {
    file_is_unavailable(&cache_file_in(cache_root))
}

#[derive(Clone)]
enum Target {
    Disabled,
    #[cfg(test)]
    Memory,
    File(PathBuf),
}

/// The SQLite file itself. Cheap to keep open; opened lazily on the first read or write.
pub struct ChartCandleCache {
    target: Target,
    connection: Mutex<Option<Connection>>,
    /// The file was written by a newer build: leave it untouched for the rest of this run.
    unavailable: AtomicBool,
}

impl ChartCandleCache {
    fn new(target: Target) -> Self {
        Self {
            target,
            connection: Mutex::new(None),
            unavailable: AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    fn at_root(root: &Path) -> Self {
        Self::new(Target::File(cache_file_in(root)))
    }

    #[cfg(test)]
    fn in_memory() -> Self {
        Self::new(Target::Memory)
    }

    #[cfg(test)]
    pub fn path(&self) -> Option<&Path> {
        match &self.target {
            Target::File(path) => Some(path),
            _ => None,
        }
    }

    /// Closes the open connection, if any, before the directory is removed.
    pub fn close(&self) {
        let mut guard = degenview_market_core::lock::lock(&self.connection);
        guard.take();
    }

    /// Opens the file, or returns `None` when it is unavailable or a read has nothing to read.
    /// `create` asks for a file to be created if it does not exist yet (writes only).
    fn connect(&self, create: bool) -> Option<Connection> {
        match &self.target {
            Target::Disabled => None,
            #[cfg(test)]
            Target::Memory => open_memory().ok(),
            Target::File(path) => {
                if self.unavailable.load(Ordering::Acquire) {
                    return None;
                }
                if !create && !path.exists() {
                    return None;
                }
                match open_file(path) {
                    Ok(connection) => Some(connection),
                    Err(OpenFailure::Unavailable) => {
                        self.unavailable.store(true, Ordering::Release);
                        None
                    }
                    Err(OpenFailure::Other) => None,
                    Err(OpenFailure::Corrupt) => {
                        remove_db_files(path);
                        if !create {
                            return None;
                        }
                        open_file(path).ok()
                    }
                }
            }
        }
    }

    fn with_connection<T>(
        &self,
        create: bool,
        f: impl FnOnce(&mut Connection) -> rusqlite::Result<T>,
    ) -> Option<T> {
        if matches!(self.target, Target::Disabled) {
            return None;
        }
        let mut guard = degenview_market_core::lock::lock(&self.connection);
        if guard.is_none() {
            *guard = self.connect(create);
        }
        let connection = guard.as_mut()?;
        match f(connection) {
            Ok(value) => Some(value),
            Err(error) => {
                // A failed statement leaves the handle usable, but a damaged file or a dropped
                // schema is best forgotten and reopened (or rebuilt) on the next call.
                let corrupt = is_corruption(&error);
                guard.take();
                if corrupt && let Target::File(path) = &self.target {
                    remove_db_files(path);
                }
                None
            }
        }
    }

    fn series_id(connection: &Connection, key: &SeriesKey) -> rusqlite::Result<Option<i64>> {
        connection
            .query_row(
                "SELECT id FROM series WHERE source = ?1 AND symbol = ?2 AND session = ?3 AND length = ?4",
                params![
                    key.source.watchlist_slug(),
                    key.symbol,
                    session_key(key.session),
                    key.length.label()
                ],
                |row| row.get(0),
            )
            .optional()
    }

    /// The newest `max` bars of `key`, oldest first. A miss, a damaged file or a disabled cache
    /// all answer an empty list.
    pub fn load(&self, key: &SeriesKey, max: usize) -> Vec<Kline> {
        if max == 0 {
            return Vec::new();
        }
        self.with_connection(false, |connection| {
            let Some(series) = Self::series_id(connection, key)? else {
                return Ok(Vec::new());
            };
            let mut statement = connection.prepare(
                "SELECT open_time, close_time, open, high, low, close, volume
                 FROM candle WHERE series = ?1 ORDER BY open_time DESC LIMIT ?2",
            )?;
            let rows = statement.query_map(params![series, max as i64], |row| {
                Ok(Kline {
                    open_time: row.get(0)?,
                    close_time: row.get(1)?,
                    open: row.get(2)?,
                    high: row.get(3)?,
                    low: row.get(4)?,
                    close: row.get(5)?,
                    volume: row.get(6)?,
                })
            })?;
            let mut bars = Vec::new();
            for row in rows {
                bars.push(row?);
            }
            bars.reverse();
            Ok(normalize_bars(bars))
        })
        .unwrap_or_default()
    }

    /// The older bars of `key` below `end_ms` (at most `max`, oldest first), returned only when
    /// the stored spans prove that no bar is missing. Older pages live outside the 5,000-bar
    /// `candle` window and never leak into [`Self::load`].
    pub fn load_older(&self, key: &SeriesKey, end_ms: i64, max: usize) -> Option<Vec<Kline>> {
        if max == 0 {
            return None;
        }
        self.with_connection(false, |connection| {
            let Some(series) = Self::series_id(connection, key)? else {
                return Ok(None);
            };
            let mut statement = connection.prepare(
                "SELECT open_time, close_time, open, high, low, close, volume
                 FROM older_candle
                 WHERE series = ?1 AND open_time >= 0 AND open_time < ?2
                 ORDER BY open_time DESC LIMIT ?3",
            )?;
            let rows = statement.query_map(params![series, end_ms, max as i64], |row| {
                Ok(Kline {
                    open_time: row.get(0)?,
                    close_time: row.get(1)?,
                    open: row.get(2)?,
                    high: row.get(3)?,
                    low: row.get(4)?,
                    close: row.get(5)?,
                    volume: row.get(6)?,
                })
            })?;
            let mut bars = Vec::new();
            for row in rows {
                bars.push(row?);
            }
            drop(statement);
            if bars.is_empty() {
                // An empty page stored as the start of history proves there is no older bar
                // below `end_ms`, and answers as a cache hit with no bars.
                let known_start: bool = connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM older_span
                     WHERE series = ?1 AND start_ms <= 0 AND end_ms >= ?2)",
                    params![series, end_ms],
                    |row| row.get(0),
                )?;
                return Ok(known_start.then(Vec::new));
            }
            bars.reverse();
            let bars = normalize_bars(bars);
            let Some(oldest) = bars.first().map(|bar| bar.open_time) else {
                return Ok(None);
            };
            // A full answer proves coverage from its oldest bar to `end`; a short one can only
            // answer for a whole page up to `end` when the spans also prove the start of history.
            let covered: bool = if bars.len() == max {
                connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM older_span
                     WHERE series = ?1 AND start_ms <= ?2 AND end_ms >= ?3)",
                    params![series, oldest, end_ms],
                    |row| row.get(0),
                )?
            } else {
                connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM older_span
                     WHERE series = ?1 AND start_ms <= 0 AND end_ms >= ?2)",
                    params![series, end_ms],
                    |row| row.get(0),
                )?
            };
            Ok(covered.then_some(bars))
        })
        .flatten()
    }

    /// Stores one older page of `key` below `end_ms` (at most the newest `max` bars) and merges
    /// its covered range into the stored spans. The 5,000-bar `candle` window is untouched.
    /// Coverage mirrors `chart_series::store::record_page`: only the venue's own empty answer
    /// marks the start of history (`0..end_ms`); any non-empty answer proves `oldest..end_ms`,
    /// short or full, and an answer filtered to nothing teaches nothing.
    pub fn store_older(&self, key: &SeriesKey, end_ms: i64, max: usize, bars: &[Kline]) {
        if max == 0 || end_ms <= 0 {
            return;
        }
        let venue_empty = bars.is_empty();
        let bars = normalize_older_bars(bars, end_ms, max);
        if bars.is_empty() && !venue_empty {
            return;
        }
        let covered_from = bars.first().map_or(0, |bar| bar.open_time);
        let _ = self.with_connection(true, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let id = ensure_series(&transaction, key)?;
            {
                let mut insert = transaction.prepare(
                    "INSERT INTO older_candle
                         (series, open_time, close_time, open, high, low, close, volume)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
                     ON CONFLICT (series, open_time) DO UPDATE SET
                         close_time = excluded.close_time,
                         open = excluded.open,
                         high = excluded.high,
                         low = excluded.low,
                         close = excluded.close,
                         volume = excluded.volume",
                )?;
                for bar in &bars {
                    insert.execute(params![
                        id,
                        bar.open_time,
                        bar.close_time,
                        bar.open,
                        bar.high,
                        bar.low,
                        bar.close,
                        bar.volume
                    ])?;
                }
            }
            let spans: Vec<(i64, i64)> = {
                let mut statement = transaction.prepare(
                    "SELECT start_ms, end_ms FROM older_span
                     WHERE series = ?1 AND start_ms <= ?2 AND end_ms >= ?3",
                )?;
                let rows = statement.query_map(params![id, end_ms, covered_from], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            let mut start = covered_from;
            let mut end = end_ms;
            for (span_start, span_end) in spans {
                start = start.min(span_start);
                end = end.max(span_end);
            }
            transaction.execute(
                "DELETE FROM older_span
                 WHERE series = ?1 AND start_ms <= ?2 AND end_ms >= ?3",
                params![id, end_ms, covered_from],
            )?;
            transaction.execute(
                "INSERT INTO older_span (series, start_ms, end_ms) VALUES (?1, ?2, ?3)",
                params![id, start, end],
            )?;
            transaction.commit()
        });
    }

    /// The most recent time a series was written, if it is stored.
    #[cfg(test)]
    pub fn updated_at_ms(&self, key: &SeriesKey) -> Option<i64> {
        self.with_connection(false, |connection| {
            connection
                .query_row(
                    "SELECT updated_at_ms FROM series WHERE source = ?1 AND symbol = ?2 AND session = ?3 AND length = ?4",
                    params![
                        key.source.watchlist_slug(),
                        key.symbol,
                        session_key(key.session),
                        key.length.label()
                    ],
                    |row| row.get(0),
                )
                .optional()
        })
        .flatten()
    }

    /// Upserts `bars` into `key` in one immediate transaction, stamps `updated_at_ms`, and trims
    /// the series to its newest [`MAX_BARS`] bars.
    pub fn store_bars(&self, key: &SeriesKey, bars: &[Kline]) {
        let bars = normalize_bars(bars.to_vec());
        if bars.is_empty() {
            return;
        }
        let _ = self.with_connection(true, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            write_series(&transaction, key, &bars, false)?;
            transaction.commit()
        });
    }

    /// Replaces every stored bar of `key` with `bars` (the newest [`MAX_BARS`] of them), for a
    /// history that restarted and cannot join what was stored.
    pub fn replace_bars(&self, key: &SeriesKey, bars: &[Kline]) {
        let mut bars = normalize_bars(bars.to_vec());
        if bars.is_empty() {
            return;
        }
        if bars.len() > MAX_BARS {
            bars.drain(..bars.len() - MAX_BARS);
        }
        let _ = self.with_connection(true, |connection| {
            let transaction =
                connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
            write_series(&transaction, key, &bars, true)?;
            transaction.commit()
        });
    }

    /// Deletes the series and its bars of `key`, for a refresh whose history restarted and whose
    /// tail must not join what was stored. The cache file itself stays unless this was the last
    /// series, in which case the empty file and directory are removed. Other series are not
    /// compacted here: a restart can happen often, and the next prune reclaims the freed pages
    /// through the database freelist.
    pub fn remove_series(&self, key: &SeriesKey) {
        let remaining = self
            .with_connection(false, |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let Some(id) = Self::series_id(&transaction, key)? else {
                    return Ok(None);
                };
                delete_series(&transaction, id)?;
                let remaining: i64 =
                    transaction.query_row("SELECT count(*) FROM series", [], |row| row.get(0))?;
                transaction.commit()?;
                Ok(Some(remaining))
            })
            .flatten();
        if remaining == Some(0) {
            self.remove_file();
        }
    }

    /// Deletes the series and its bars that are no longer allowed. Sessions are kept for any
    /// allowed asset and timeframe. When anything was removed, or the database has freelist
    /// pages left by an earlier `remove_series`, the file is compacted (`VACUUM`, WAL
    /// truncation); with no series left the file is removed instead.
    pub fn prune_allowed(&self, allowed: &AllowedSeries) -> PruneOutcome {
        let pruned = self
            .with_connection(false, |connection| {
                let transaction =
                    connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
                let mut statement =
                    transaction.prepare("SELECT id, source, symbol, length FROM series")?;
                let rows: Vec<(i64, String, String, String)> = statement
                    .query_map([], |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                drop(statement);
                let mut outcome = PruneOutcome {
                    removed_any: false,
                    removed_series: 0,
                    remaining_series: rows.len(),
                };
                for (id, source, symbol, length) in rows {
                    let still_eligible = DataSource::ALL
                        .iter()
                        .copied()
                        .find(|candidate| candidate.watchlist_slug() == source)
                        .is_some_and(|candidate| eligible_source(candidate, &symbol, true));
                    if !allowed.allows_parts(&source, &symbol, &length) || !still_eligible {
                        delete_series(&transaction, id)?;
                        outcome.removed_any = true;
                        outcome.removed_series += 1;
                        outcome.remaining_series -= 1;
                    }
                }
                transaction.commit()?;
                // Deleted pages may also have been freed earlier, by `remove_series`; the
                // freelist count is what tells whether compaction has anything to reclaim.
                let freelist: i64 =
                    connection.query_row("PRAGMA freelist_count", [], |row| row.get(0))?;
                Ok((outcome, freelist))
            })
            .unwrap_or_default();
        let (outcome, freelist) = pruned;
        if outcome.removed_any && outcome.remaining_series == 0 {
            self.remove_file();
        } else if outcome.removed_any || freelist > 0 {
            // Best-effort: compaction reclaims the deleted pages and shrinks the WAL, but a
            // failure leaves the cache usable.
            let _ = self.with_connection(false, |connection| {
                let _ = connection.execute_batch("VACUUM;");
                let _ = connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
                Ok(())
            });
        }
        outcome
    }

    /// Whether this cache's file belongs to a newer build (or its WAL cannot be read safely);
    /// once seen, that state stays for the rest of the run.
    fn check_unavailable(&self) -> bool {
        match &self.target {
            Target::File(path) => {
                if self.unavailable.load(Ordering::Acquire) {
                    return true;
                }
                if file_is_unavailable(path) {
                    self.unavailable.store(true, Ordering::Release);
                    return true;
                }
                false
            }
            _ => false,
        }
    }

    /// Closes the handle, touching nothing on disk.
    fn prepare_clear(&self) {
        if self.check_unavailable() {
            return;
        }
        self.close();
    }

    /// Closes the handle and deletes the database files; the next write recreates them. A file
    /// of a newer build (and its sidecars) is left untouched.
    fn remove_file(&self) {
        if self.check_unavailable() {
            return;
        }
        self.close();
        if let Target::File(path) = &self.target {
            if self.check_unavailable() {
                return;
            }
            remove_db_files(path);
        }
    }

    /// Closes the connection and deletes the database file and its WAL sidecars.
    pub fn clear_all(&self) {
        self.remove_file();
    }

    /// The bytes on disk of the database and its `-wal` and `-shm` sidecars.
    pub fn bytes_on_disk(&self) -> u64 {
        let Target::File(path) = &self.target else {
            return 0;
        };
        [path.clone(), sidecar(path, "-wal"), sidecar(path, "-shm")]
            .into_iter()
            .filter_map(|file| fs::metadata(file).ok().map(|metadata| metadata.len()))
            .sum()
    }
}

/// What [`ChartCandleCache::prune_allowed`] removed and left behind.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct PruneOutcome {
    pub removed_any: bool,
    pub removed_series: usize,
    pub remaining_series: usize,
}

/// Gets the series row of `key`, creating it without touching an existing row's `updated_at_ms`.
#[allow(dead_code)]
fn ensure_series(
    transaction: &rusqlite::Transaction<'_>,
    key: &SeriesKey,
) -> rusqlite::Result<i64> {
    let now_ms = crate::clock::now_ms();
    transaction.execute(
        "INSERT INTO series (source, symbol, session, length, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (source, symbol, session, length) DO NOTHING",
        params![
            key.source.watchlist_slug(),
            key.symbol,
            session_key(key.session),
            key.length.label(),
            now_ms
        ],
    )?;
    transaction.query_row(
        "SELECT id FROM series WHERE source = ?1 AND symbol = ?2 AND session = ?3 AND length = ?4",
        params![
            key.source.watchlist_slug(),
            key.symbol,
            session_key(key.session),
            key.length.label()
        ],
        |row| row.get(0),
    )
}

/// Deletes a series and all of its bars (newest window and older pages) explicitly.
fn delete_series(transaction: &rusqlite::Transaction<'_>, id: i64) -> rusqlite::Result<()> {
    transaction.execute("DELETE FROM candle WHERE series = ?1", params![id])?;
    transaction.execute("DELETE FROM older_candle WHERE series = ?1", params![id])?;
    transaction.execute("DELETE FROM older_span WHERE series = ?1", params![id])?;
    transaction.execute("DELETE FROM series WHERE id = ?1", params![id])?;
    Ok(())
}

fn write_series(
    transaction: &rusqlite::Transaction<'_>,
    key: &SeriesKey,
    bars: &[Kline],
    replace: bool,
) -> rusqlite::Result<i64> {
    let now_ms = crate::clock::now_ms();
    transaction.execute(
        "INSERT INTO series (source, symbol, session, length, updated_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (source, symbol, session, length)
         DO UPDATE SET updated_at_ms = excluded.updated_at_ms",
        params![
            key.source.watchlist_slug(),
            key.symbol,
            session_key(key.session),
            key.length.label(),
            now_ms
        ],
    )?;
    let id: i64 = transaction.query_row(
        "SELECT id FROM series WHERE source = ?1 AND symbol = ?2 AND session = ?3 AND length = ?4",
        params![
            key.source.watchlist_slug(),
            key.symbol,
            session_key(key.session),
            key.length.label()
        ],
        |row| row.get(0),
    )?;
    if replace {
        transaction.execute("DELETE FROM candle WHERE series = ?1", params![id])?;
    }
    {
        let mut insert = transaction.prepare(
            "INSERT INTO candle (series, open_time, close_time, open, high, low, close, volume)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT (series, open_time) DO UPDATE SET
                 close_time = excluded.close_time,
                 open = excluded.open,
                 high = excluded.high,
                 low = excluded.low,
                 close = excluded.close,
                 volume = excluded.volume",
        )?;
        for bar in bars {
            insert.execute(params![
                id,
                bar.open_time,
                bar.close_time,
                bar.open,
                bar.high,
                bar.low,
                bar.close,
                bar.volume
            ])?;
        }
    }
    // Keep the newest MAX_BARS: drop everything older than the bar MAX_BARS-1 places from the end.
    transaction.execute(
        "DELETE FROM candle
         WHERE series = ?1
           AND open_time < (
               SELECT open_time FROM candle
               WHERE series = ?1 ORDER BY open_time DESC LIMIT 1 OFFSET ?2
           )",
        params![id, MAX_BARS as i64 - 1],
    )?;
    Ok(id)
}

/// What a network answer is writing: an initial full load or a refresh tail.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WriteKind {
    Initial,
    Refresh,
}

struct WriteMemory {
    at: Instant,
    newest_open_time: i64,
}

/// The running cache: the SQLite storage, whether it is switched on, the pairs allowed right now,
/// and a generation bumped whenever a clear invalidates writes already in flight.
pub struct CandleCache {
    storage: ChartCandleCache,
    enabled: AtomicBool,
    allowed: RwLock<AllowedSeries>,
    generation: AtomicU64,
    writes: Mutex<HashMap<SeriesKey, WriteMemory>>,
    /// Serializes writes and clears of the SQLite file with background pruning.
    maintenance: Mutex<()>,
    #[cfg(test)]
    test_prune_gate: Mutex<Option<Arc<test_support::PruneGate>>>,
}

impl CandleCache {
    fn new(path: Option<PathBuf>) -> Self {
        let target = path.map_or(Target::Disabled, Target::File);
        Self {
            storage: ChartCandleCache::new(target),
            enabled: AtomicBool::new(false),
            allowed: RwLock::new(AllowedSeries::default()),
            generation: AtomicU64::new(0),
            writes: Mutex::new(HashMap::new()),
            maintenance: Mutex::new(()),
            #[cfg(test)]
            test_prune_gate: Mutex::new(None),
        }
    }

    #[cfg(test)]
    pub fn set_test_prune_gate(&self, gate: Option<Arc<test_support::PruneGate>>) {
        *degenview_market_core::lock::lock(&self.test_prune_gate) = gate;
    }

    #[cfg(test)]
    pub fn storage(&self) -> &ChartCandleCache {
        &self.storage
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Acquire)
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn bump_generation(&self) -> u64 {
        self.generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    fn clear_writes(&self) {
        degenview_market_core::lock::lock(&self.writes).clear();
    }

    fn set_enabled(&self, enabled: bool) {
        if self.enabled.swap(enabled, Ordering::AcqRel) != enabled {
            self.bump_generation();
            self.clear_writes();
        }
    }

    fn set_allowed(&self, allowed: AllowedSeries) {
        *degenview_market_core::lock::write(&self.allowed) = allowed;
    }

    pub fn eligible(&self, key: &SeriesKey) -> bool {
        self.is_enabled()
            && eligible_source(key.source, &key.symbol, true)
            && degenview_market_core::lock::read(&self.allowed).allows(key)
    }

    /// Reads the cached bars if `key` is currently eligible; empty otherwise.
    pub fn load(&self, key: &SeriesKey, max: usize) -> Vec<Kline> {
        if !self.eligible(key) {
            return Vec::new();
        }
        self.storage.load(key, max)
    }

    /// Reads a proven older page below `end_ms` if `key` is eligible; `None` otherwise.
    pub fn load_older(&self, key: &SeriesKey, end_ms: i64, max: usize) -> Option<Vec<Kline>> {
        if !self.eligible(key) {
            return None;
        }
        let bars = self.storage.load_older(key, end_ms, max)?;
        self.eligible(key).then_some(bars)
    }

    /// Writes an older page for an eligible series, dropping it if the cache was cleared or
    /// switched off since `generation` was read. It never touches the newest window or the
    /// refresh write throttle.
    pub fn store_older(
        &self,
        key: &SeriesKey,
        end_ms: i64,
        max: usize,
        bars: &[Kline],
        generation: u64,
    ) {
        if !self.eligible(key) || self.generation() != generation {
            return;
        }
        let _maintenance = degenview_market_core::lock::lock(&self.maintenance);
        if !self.eligible(key) || self.generation() != generation {
            return;
        }
        self.storage.store_older(key, end_ms, max, bars);
    }

    /// Writes network bars for an eligible series, dropping the write if the cache was cleared
    /// or switched off since `generation` was read. A refresh that changes no bar's open time is
    /// written at most once per [`REFRESH_WRITE_INTERVAL`].
    pub fn store_fetched(&self, key: &SeriesKey, bars: &[Kline], kind: WriteKind, generation: u64) {
        if bars.is_empty() || !self.eligible(key) || self.generation() != generation {
            return;
        }
        let bars = normalize_bars(bars.to_vec());
        let Some(newest) = bars.last() else {
            return;
        };
        let _maintenance = degenview_market_core::lock::lock(&self.maintenance);
        if !self.eligible(key) || self.generation() != generation {
            return;
        }
        if kind == WriteKind::Refresh {
            let now = Instant::now();
            let mut writes = degenview_market_core::lock::lock(&self.writes);
            if writes.get(key).is_some_and(|last| {
                last.newest_open_time == newest.open_time
                    && now.saturating_duration_since(last.at) < REFRESH_WRITE_INTERVAL
            }) {
                return;
            }
            writes.insert(
                key.clone(),
                WriteMemory {
                    at: now,
                    newest_open_time: newest.open_time,
                },
            );
        }
        self.storage.store_bars(key, &bars);
    }

    /// Replaces the series after a history restart, provided it is still eligible and nothing
    /// cleared the cache in between.
    pub fn replace_fetched(&self, key: &SeriesKey, bars: &[Kline], generation: u64) {
        if bars.is_empty() {
            return;
        }
        let _maintenance = degenview_market_core::lock::lock(&self.maintenance);
        if !self.eligible(key) || self.generation() != generation {
            return;
        }
        self.storage.replace_bars(key, bars);
    }

    /// Drops a series whose history restarted, so a partial refresh tail cannot join the old bars
    /// and a launch before the full reload completes sees no mixed series.
    pub fn remove_fetched(&self, key: &SeriesKey, generation: u64) {
        let _maintenance = degenview_market_core::lock::lock(&self.maintenance);
        if !self.eligible(key) || self.generation() != generation {
            return;
        }
        degenview_market_core::lock::lock(&self.writes).remove(key);
        self.storage.remove_series(key);
    }

    fn invalidate_prune_jobs(&self) {
        let ptr = self as *const Self;
        if let Some(queue) = degenview_market_core::lock::lock(&QUEUE).as_mut() {
            queue.pending.retain_mut(|job| {
                if std::ptr::eq(Arc::as_ptr(&job.cache), ptr) {
                    job.prune = false;
                }
                job.clear || job.prune
            });
        }
    }

    /// Invalidates writes in flight and closes the SQLite handle before another owner removes the
    /// files.
    pub fn prepare_clear(&self) {
        self.bump_generation();
        self.invalidate_prune_jobs();
        let _maintenance = degenview_market_core::lock::lock(&self.maintenance);
        self.clear_writes();
        self.storage.prepare_clear();
    }

    /// Closes the handle and removes the database files. Any queued or in-flight prune is
    /// invalidated and waited out first, so it cannot open the file again after the clear.
    pub fn clear_now(&self) {
        self.bump_generation();
        self.invalidate_prune_jobs();
        let _file_gate = degenview_market_core::lock::write(&FILE_GATE);
        let _maintenance = degenview_market_core::lock::lock(&self.maintenance);
        self.clear_writes();
        self.storage.clear_all();
    }

    /// Deletes every stored series that is not in the allowed snapshot now.
    #[cfg(test)]
    #[allow(dead_code)]
    pub fn prune_now(&self) {
        let generation = self.generation();
        self.prune_at_generation(generation);
    }

    fn prune_at_generation(&self, generation: u64) {
        let _file_gate = degenview_market_core::lock::read(&FILE_GATE);
        #[cfg(test)]
        if let Some(gate) = degenview_market_core::lock::lock(&self.test_prune_gate).clone() {
            gate.enter_and_wait();
        }
        if self.generation() != generation || !self.is_enabled() {
            return;
        }
        let _maintenance = degenview_market_core::lock::lock(&self.maintenance);
        if self.generation() != generation || !self.is_enabled() {
            return;
        }
        let allowed = degenview_market_core::lock::read(&self.allowed).clone();
        self.storage.prune_allowed(&allowed);
    }

    pub fn bytes_on_disk(&self) -> u64 {
        self.storage.bytes_on_disk()
    }
}

impl Store {
    /// Whether Settings ▸ Storage caches candles on this computer. Off when missing or unreadable.
    pub fn candle_cache_enabled(&self) -> bool {
        self.setting::<bool>(ENABLED_KEY).unwrap_or(false)
    }

    pub fn set_candle_cache_enabled(&self, enabled: bool) -> rusqlite::Result<()> {
        self.set_setting(ENABLED_KEY, &enabled)
    }

    /// The assets and timeframes the cache may hold, from the saved watchlists and favorite
    /// timeframes; `None` when the watchlists cannot be read.
    pub fn candle_cache_allowed(&self) -> Option<AllowedSeries> {
        let lists = self.documents_strict::<Watchlist>("watchlist").ok()?;
        Some(AllowedSeries::from_lists(
            &lists,
            &self.favorite_timeframes(),
        ))
    }
}

static GLOBAL: OnceLock<Arc<CandleCache>> = OnceLock::new();

/// The app's cache. Disabled under `cfg(test)` (like `DiskCache::global`), so tests never read
/// or fill a real `~/.cache`.
pub fn global() -> Arc<CandleCache> {
    GLOBAL
        .get_or_init(|| {
            let path = if cfg!(test) {
                None
            } else {
                paths::cache_dir().map(|root| cache_file_in(&root))
            };
            Arc::new(CandleCache::new(path))
        })
        .clone()
}

#[cfg(test)]
mod test_support {
    use super::*;
    use std::cell::RefCell;

    thread_local! {
        static ACTIVE: RefCell<Option<Arc<CandleCache>>> = const { RefCell::new(None) };
    }

    /// A cache in a fresh temporary cache root, removed on drop.
    pub struct TempCache {
        pub cache: Arc<CandleCache>,
        root: PathBuf,
    }

    impl TempCache {
        pub fn new() -> Self {
            static COUNTER: AtomicU64 = AtomicU64::new(0);
            let root = std::env::temp_dir().join(format!(
                "degenview-chart-candle-cache-{}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            Self {
                cache: Arc::new(CandleCache::new(Some(cache_file_in(&root)))),
                root,
            }
        }

        pub fn root(&self) -> &Path {
            &self.root
        }
    }

    impl Drop for TempCache {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    /// A gate that holds a prune inside the worker until the test releases it.
    pub struct PruneGate {
        state: Mutex<(bool, bool)>,
        cond: std::sync::Condvar,
    }

    impl PruneGate {
        pub fn new() -> Self {
            Self {
                state: Mutex::new((false, false)),
                cond: std::sync::Condvar::new(),
            }
        }

        pub(super) fn enter_and_wait(&self) {
            let mut state = degenview_market_core::lock::lock(&self.state);
            state.0 = true;
            self.cond.notify_all();
            while !state.1 {
                state = self
                    .cond
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }

        pub fn wait_entered(&self) {
            let mut state = degenview_market_core::lock::lock(&self.state);
            while !state.0 {
                state = self
                    .cond
                    .wait(state)
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
            }
        }

        pub fn release(&self) {
            let mut state = degenview_market_core::lock::lock(&self.state);
            state.1 = true;
            self.cond.notify_all();
        }
    }

    pub struct ActiveGuard {
        previous: Option<Arc<CandleCache>>,
    }

    impl Drop for ActiveGuard {
        fn drop(&mut self) {
            ACTIVE.with(|cell| *cell.borrow_mut() = self.previous.take());
        }
    }

    /// Makes `cache` the cache this test thread's store hooks and chart fetches see.
    pub fn use_cache(cache: Arc<CandleCache>) -> ActiveGuard {
        let previous = ACTIVE.with(|cell| cell.borrow_mut().replace(cache));
        ActiveGuard { previous }
    }

    pub fn active_test() -> Option<Arc<CandleCache>> {
        ACTIVE.with(|cell| cell.borrow().clone())
    }
}

#[cfg(test)]
pub(crate) use test_support::{PruneGate, TempCache, active_test, use_cache};

/// The cache this thread uses: a test's own under `cfg(test)`, the app's otherwise.
pub fn active() -> Arc<CandleCache> {
    #[cfg(test)]
    if let Some(cache) = active_test() {
        return cache;
    }
    global()
}

#[cfg(test)]
/// Runs `f` with `cache` as the active cache on this thread.
pub(crate) fn with_cache<R>(cache: Arc<CandleCache>, f: impl FnOnce() -> R) -> R {
    let _guard = use_cache(cache);
    f()
}

#[derive(Clone, Copy)]
enum JobKind {
    Clear,
    Prune,
}

struct Job {
    cache: Arc<CandleCache>,
    clear: bool,
    prune: bool,
    /// The cache generation a prune was scheduled for; a later clear or switch bumps it and
    /// cancels this prune.
    generation: u64,
}

struct Queue {
    /// One pending job per cache instance, holding both operations that are still due for it so
    /// a clear is never dropped by a later prune, while caches of separate tests never drop one
    /// another's jobs.
    pending: Vec<Job>,
    running: bool,
}

static QUEUE: Mutex<Option<Queue>> = Mutex::new(None);
static WORKER: OnceLock<std::sync::mpsc::Sender<()>> = OnceLock::new();
/// Serializes background pruning and storage clears; a directory clear holds the write side until
/// it has removed the files.
static FILE_GATE: RwLock<()> = RwLock::new(());

/// Keeps the candle cache files untouched by background work while another owner removes them.
pub(crate) struct ClearGuard {
    _gate: std::sync::RwLockWriteGuard<'static, ()>,
}

fn worker() -> &'static std::sync::mpsc::Sender<()> {
    WORKER.get_or_init(|| {
        let (sender, receiver) = std::sync::mpsc::channel::<()>();
        let _ = std::thread::Builder::new()
            .name("chart-candle-cache".to_owned())
            .spawn(move || {
                while receiver.recv().is_ok() {
                    loop {
                        let job = {
                            let mut queue = degenview_market_core::lock::lock(&QUEUE);
                            let queue = queue.get_or_insert_with(|| Queue {
                                pending: Vec::new(),
                                running: false,
                            });
                            if queue.pending.is_empty() {
                                queue.running = false;
                                None
                            } else {
                                queue.running = true;
                                Some(queue.pending.remove(0))
                            }
                        };
                        let Some(job) = job else {
                            break;
                        };
                        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            if job.clear {
                                job.cache.clear_now();
                            }
                            if job.prune && job.cache.is_enabled() {
                                let generation = if job.clear {
                                    job.cache.generation()
                                } else {
                                    job.generation
                                };
                                job.cache.prune_at_generation(generation);
                            }
                        }));
                        let mut queue = degenview_market_core::lock::lock(&QUEUE);
                        if let Some(queue) = queue.as_mut() {
                            queue.running = false;
                        }
                    }
                }
            });
        sender
    })
}

fn schedule(cache: Arc<CandleCache>, kind: JobKind) {
    {
        let mut queue = degenview_market_core::lock::lock(&QUEUE);
        let queue = queue.get_or_insert_with(|| Queue {
            pending: Vec::new(),
            running: false,
        });
        let generation = cache.generation();
        if let Some(existing) = queue
            .pending
            .iter_mut()
            .find(|existing| Arc::ptr_eq(&existing.cache, &cache))
        {
            match kind {
                JobKind::Clear => existing.clear = true,
                JobKind::Prune => {
                    existing.prune = true;
                    existing.generation = generation;
                }
            }
        } else {
            let (clear, prune) = match kind {
                JobKind::Clear => (true, false),
                JobKind::Prune => (false, true),
            };
            queue.pending.push(Job {
                cache,
                clear,
                prune,
                generation,
            });
        }
    }
    let _ = worker().send(());
}

/// Waits until the background clear/prune worker has finished every queued job.
pub(crate) fn wait_for_background() {
    loop {
        let busy = {
            let queue = degenview_market_core::lock::lock(&QUEUE);
            queue
                .as_ref()
                .is_some_and(|queue| !queue.pending.is_empty() || queue.running)
        };
        if !busy {
            return;
        }
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// Updates the active runtime and schedules pruning for the pairs it now allows.
pub(crate) fn apply_allowed(allowed: AllowedSeries) {
    let cache = active();
    cache.set_allowed(allowed);
    if cache.is_enabled() {
        schedule(cache, JobKind::Prune);
    }
}

fn apply_enabled_with_allowed(
    cache: &Arc<CandleCache>,
    enabled: bool,
    allowed: Option<AllowedSeries>,
) {
    cache.set_enabled(enabled);
    let has_allowed = allowed.is_some();
    if let Some(allowed) = allowed {
        cache.set_allowed(allowed);
    }
    if enabled {
        // Without a readable watchlist the previous allowed snapshot stays and no prune runs;
        // `refresh_allowed` applies it once the watchlists can be read again.
        if has_allowed {
            schedule(cache.clone(), JobKind::Prune);
        }
    } else {
        cache.prepare_clear();
        schedule(cache.clone(), JobKind::Clear);
    }
}

/// Applies the setting to `cache`: on prunes by the allowed pairs, off clears the cache's files
/// in the background.
#[cfg(test)]
pub(crate) fn apply_enabled_on(cache: &Arc<CandleCache>, enabled: bool, allowed: AllowedSeries) {
    apply_enabled_with_allowed(cache, enabled, Some(allowed));
}

/// Applies the setting to the active runtime.
#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn apply_enabled(enabled: bool, allowed: AllowedSeries) {
    let cache = active();
    apply_enabled_with_allowed(&cache, enabled, Some(allowed));
}

/// Applies the setting when the allowed pairs may be unreadable: `None` keeps the previous
/// snapshot and skips pruning until [`apply_allowed`] brings a fresh one.
pub(crate) fn apply_enabled_or_keep(enabled: bool, allowed: Option<AllowedSeries>) {
    let cache = active();
    apply_enabled_with_allowed(&cache, enabled, allowed);
}

/// Closes and invalidates every active cache handle before the cache directory is removed. The
/// returned guard keeps background pruning out until it is dropped.
pub(crate) fn prepare_clear_all() -> ClearGuard {
    let gate = degenview_market_core::lock::write(&FILE_GATE);
    let global_cache = global();
    global_cache.prepare_clear();
    #[cfg(test)]
    if let Some(cache) = active_test()
        && !Arc::ptr_eq(&cache, &global_cache)
    {
        cache.prepare_clear();
    }
    ClearGuard { _gate: gate }
}

#[cfg(test)]
mod tests;
