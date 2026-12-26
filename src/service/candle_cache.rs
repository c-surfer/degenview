//! The app's side of the on-disk candle cache (`store::chart_candle_cache`): the setting that
//! switches it on, the favorites snapshot it is allowed to hold, and the handle chart workers use
//! to read a series before the network and write network answers back.
//!
//! Only charts use it. The shared `service::fetch_candles` path (alerts, portfolios, overlays and
//! Pine `request.security`) never reads or writes this cache, so a cached bar cannot be taken for a
//! live one there.

use crate::store::Store;
use crate::store::chart_candle_cache::{self, CandleCache, SeriesKey, WriteKind};
use degenview_market_core::market::session::SessionMode;
use degenview_market_core::{DataSource, Kline, Timeframe};
use std::sync::Arc;

/// The setting's persistence and runtime state at launch: off clears what is on disk, on prunes
/// it to the current Favorites × favorite timeframes.
pub fn launch(store: &Store) {
    apply_enabled(store);
}

/// Reads the setting and the allowed pairs and applies both to the running cache. When the
/// watchlists cannot be read the previous allowed pairs stay and no prune runs; the periodic
/// [`refresh_allowed`] retries once the store is readable.
pub fn apply_enabled(store: &Store) {
    let enabled = store.candle_cache_enabled();
    chart_candle_cache::apply_enabled_or_keep(enabled, store.candle_cache_allowed());
}

/// Saves the Storage switch and applies it. On turns the cache off and clears its files; off
/// to on prunes to the current Favorites × favorite timeframes.
pub fn set_enabled(store: &Store, enabled: bool) -> rusqlite::Result<()> {
    store.set_candle_cache_enabled(enabled)?;
    apply_enabled(store);
    Ok(())
}

/// Refreshes the allowed pairs after sync changed the watchlists or favorite timeframes.
pub fn refresh_allowed(store: &Store) {
    if let Some(allowed) = store.candle_cache_allowed() {
        chart_candle_cache::apply_allowed(allowed);
    }
}

/// Whether the cache is switched on in this process.
#[cfg(test)]
pub fn enabled() -> bool {
    chart_candle_cache::active().is_enabled()
}

/// Closes the active cache handle, removes its file and returns the bytes it occupied. Used by
/// Settings ▸ Storage's Clear Cache before the rest of the cache folder is swept.
pub fn clear_now() -> u64 {
    let cache = chart_candle_cache::active();
    let bytes = cache.bytes_on_disk();
    cache.clear_now();
    bytes
}

/// Waits for scheduled background pruning/clearing (used by the Settings page's background
/// refresh and by tests that check the hooks deterministically).
pub fn wait_for_background() {
    chart_candle_cache::wait_for_background();
}

/// A snapshot of the cache handle and its clear generation, taken on the UI thread before a chart
/// worker is started, so the worker can read and write without ever touching a store lock.
#[derive(Clone)]
pub struct CacheAccess {
    cache: Arc<CandleCache>,
    generation: u64,
}

impl CacheAccess {
    pub fn for_current() -> Self {
        let cache = chart_candle_cache::active();
        let generation = cache.generation();
        Self { cache, generation }
    }

    /// The series key for this chart read, when the cache is on and the pair is one of the
    /// allowed Favorites × favorite timeframes. Nothing else is ever read or written.
    pub fn key_if_eligible(
        &self,
        source: DataSource,
        symbol: &str,
        session: SessionMode,
        timeframe: Timeframe,
        choices_empty: bool,
    ) -> Option<SeriesKey> {
        if !chart_candle_cache::eligible_source(source, symbol, choices_empty) {
            return None;
        }
        let key = SeriesKey::new(source, symbol, session, timeframe);
        self.cache.eligible(&key).then_some(key)
    }

    pub fn load(&self, key: &SeriesKey, max: usize) -> Vec<Kline> {
        if self.cache.generation() != self.generation {
            return Vec::new();
        }
        self.cache.load(key, max)
    }

    /// Reads a proven older page below `end_ms`, or `None` when the cache was cleared or switched
    /// off since this handle was taken, the pair is not eligible or the stored spans do not cover
    /// the requested range.
    #[allow(dead_code)]
    pub fn load_older(&self, key: &SeriesKey, end_ms: i64, max: usize) -> Option<Vec<Kline>> {
        if self.cache.generation() != self.generation {
            return None;
        }
        let bars = self.cache.load_older(key, end_ms, max)?;
        (self.cache.generation() == self.generation).then_some(bars)
    }

    /// Writes bars from a network answer, dropping the write if the cache was cleared or switched
    /// off since this handle was taken, or if the pair stopped being allowed.
    pub fn store(&self, key: &SeriesKey, bars: &[Kline], kind: WriteKind) {
        self.cache.store_fetched(key, bars, kind, self.generation);
    }

    /// Writes an older page, dropping it when this handle's generation is stale or the pair is
    /// no longer eligible.
    #[allow(dead_code)]
    pub fn store_older(&self, key: &SeriesKey, end_ms: i64, max: usize, bars: &[Kline]) {
        self.cache
            .store_older(key, end_ms, max, bars, self.generation);
    }

    /// Replaces a series after a restart.
    pub fn replace(&self, key: &SeriesKey, bars: &[Kline]) {
        self.cache.replace_fetched(key, bars, self.generation);
    }

    /// Drops a series whose history restarted, so its old bars cannot mix with a refresh tail.
    pub fn remove(&self, key: &SeriesKey) {
        self.cache.remove_fetched(key, self.generation);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::watchlist::WatchlistInstrument;
    use crate::store::chart_candle_cache::{
        AllowedSeries, TempCache, use_cache, wait_for_background,
    };
    use crate::store::timeframe_picker::TimeframeEdit;
    use crate::store::watchlist::WatchlistStore;
    use crate::store::{SharedStore, Store};
    use degenview_market_core::{InstrumentId, Kline};
    use std::sync::{Arc, Mutex};

    fn bar(open_time: i64, close: f64) -> Kline {
        Kline {
            open_time,
            close_time: open_time + 59_999,
            open: close,
            high: close,
            low: close,
            close,
            volume: 1.0,
        }
    }

    fn btc_hour() -> SeriesKey {
        SeriesKey::new(
            DataSource::Binance,
            "BTCUSDT",
            SessionMode::Regular,
            Timeframe::HOUR_1,
        )
    }

    fn eth_hour() -> SeriesKey {
        SeriesKey::new(
            DataSource::Binance,
            "ETHUSDT",
            SessionMode::Regular,
            Timeframe::HOUR_1,
        )
    }

    fn favorite_store() -> SharedStore {
        let shared: SharedStore = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
        let mut watchlist = WatchlistStore::new(shared.clone());
        let favorites = watchlist.favorites();
        watchlist
            .add_to_list(
                favorites,
                WatchlistInstrument::new(
                    InstrumentId::new(DataSource::Binance, "BTC"),
                    "Bitcoin",
                    "BTC",
                ),
            )
            .expect("favorite");
        {
            let store = shared.lock().expect("store");
            store
                .edit_timeframes(TimeframeEdit::ToggleFavorite(Timeframe::HOUR_1))
                .expect("favorite timeframe");
        }
        shared
    }

    #[test]
    fn launch_off_clears_the_cache_file() {
        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        let store = Store::open_in_memory().unwrap();
        temp.cache
            .storage()
            .store_bars(&btc_hour(), &[bar(1_000, 1.0)]);
        assert!(temp.cache.bytes_on_disk() > 0);
        launch(&store);
        wait_for_background();
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        assert!(temp.cache.storage().load(&btc_hour(), 5_000).is_empty());
        assert!(!crate::service::candle_cache::enabled());
    }

    #[test]
    fn launch_on_prunes_to_favorites_times_favorite_timeframes() {
        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        let shared = favorite_store();
        {
            let store = shared.lock().unwrap();
            store.set_candle_cache_enabled(true).unwrap();
        }
        temp.cache
            .storage()
            .store_bars(&btc_hour(), &[bar(1_000, 1.0)]);
        temp.cache
            .storage()
            .store_bars(&eth_hour(), &[bar(1_000, 2.0)]);
        {
            let store = shared.lock().unwrap();
            launch(&store);
        }
        wait_for_background();
        assert!(crate::service::candle_cache::enabled());
        assert_eq!(
            temp.cache.storage().load(&btc_hour(), 5_000),
            [bar(1_000, 1.0)]
        );
        assert!(temp.cache.storage().load(&eth_hour(), 5_000).is_empty());
    }

    #[test]
    fn set_enabled_persists_applies_and_clears_on_off() {
        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        let shared = favorite_store();
        let store = shared.lock().unwrap();
        assert!(!store.candle_cache_enabled());
        set_enabled(&store, true).expect("save");
        assert!(store.candle_cache_enabled());
        assert!(crate::service::candle_cache::enabled());
        wait_for_background();
        let access = CacheAccess::for_current();
        assert!(
            access
                .key_if_eligible(
                    DataSource::Binance,
                    "BTCUSDT",
                    SessionMode::Regular,
                    Timeframe::HOUR_1,
                    true
                )
                .is_some()
        );
        assert!(
            access
                .key_if_eligible(
                    DataSource::Binance,
                    "BTCUSDT",
                    SessionMode::Regular,
                    Timeframe::MINUTE_5,
                    true
                )
                .is_none()
        );
        temp.cache
            .storage()
            .store_bars(&btc_hour(), &[bar(1_000, 1.0)]);
        set_enabled(&store, false).expect("save");
        assert!(!store.candle_cache_enabled());
        assert!(!crate::service::candle_cache::enabled());
        wait_for_background();
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        assert!(temp.cache.storage().load(&btc_hour(), 5_000).is_empty());
    }

    #[test]
    fn clear_now_removes_the_cache_and_the_handle_reopens_cleanly() {
        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        temp.cache
            .storage()
            .store_bars(&btc_hour(), &[bar(1_000, 1.0)]);
        assert!(temp.cache.bytes_on_disk() > 0);
        let freed = clear_now();
        assert!(freed > 0);
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        assert!(temp.cache.storage().load(&btc_hour(), 5_000).is_empty());
        temp.cache
            .storage()
            .store_bars(&btc_hour(), &[bar(2_000, 2.0)]);
        assert_eq!(temp.cache.storage().load(&btc_hour(), 5_000).len(), 1);
    }

    #[test]
    fn clear_now_then_set_enabled_or_refresh_does_not_recreate_the_file() {
        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        let shared = favorite_store();
        let store = shared.lock().unwrap();
        set_enabled(&store, true).expect("save");
        wait_for_background();
        temp.cache
            .storage()
            .store_bars(&btc_hour(), &[bar(1_000, 1.0)]);
        let path = crate::store::chart_candle_cache::cache_file_in(temp.root()).to_path_buf();
        assert!(temp.cache.bytes_on_disk() > 0);
        let freed = clear_now();
        assert!(freed > 0);
        wait_for_background();
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        assert!(!path.exists());

        set_enabled(&store, true).expect("save");
        wait_for_background();
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        assert!(!path.exists(), "set_enabled does not revive the file");

        set_enabled(&store, false).expect("save");
        set_enabled(&store, true).expect("save");
        wait_for_background();
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        assert!(!path.exists(), "off then on does not revive the file");

        refresh_allowed(&store);
        wait_for_background();
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        assert!(!path.exists(), "refresh_allowed does not revive the file");
    }

    #[test]
    fn an_unreadable_watchlist_keeps_the_allowed_series_and_does_not_prune() {
        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        let shared = favorite_store();
        let store = shared.lock().unwrap();
        set_enabled(&store, true).expect("save");
        wait_for_background();
        temp.cache
            .storage()
            .store_bars(&btc_hour(), &[bar(1_000, 1.0)]);
        temp.cache
            .storage()
            .store_bars(&eth_hour(), &[bar(1_000, 2.0)]);
        assert!(temp.cache.eligible(&btc_hour()));
        assert!(!temp.cache.eligible(&eth_hour()));
        let saved: Vec<(i64, String)> = {
            let mut statement = store
                .raw_connection()
                .prepare("SELECT position, payload FROM watchlist ORDER BY position")
                .unwrap();
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        store
            .raw_connection()
            .execute("UPDATE watchlist SET payload = 'not json'", [])
            .unwrap();
        assert!(store.candle_cache_allowed().is_none());

        apply_enabled(&store);
        wait_for_background();
        assert_eq!(
            temp.cache.storage().load(&btc_hour(), 5_000).len(),
            1,
            "the allowed series was not pruned on a read error"
        );
        assert_eq!(
            temp.cache.storage().load(&eth_hour(), 5_000).len(),
            1,
            "nothing was pruned with an empty allowed set"
        );
        assert!(temp.cache.eligible(&btc_hour()));
        assert!(!temp.cache.eligible(&eth_hour()));

        set_enabled(&store, true).expect("save");
        wait_for_background();
        assert_eq!(temp.cache.storage().load(&btc_hour(), 5_000).len(), 1);
        assert_eq!(temp.cache.storage().load(&eth_hour(), 5_000).len(), 1);
        assert!(temp.cache.eligible(&btc_hour()));

        for (position, payload) in saved {
            store
                .raw_connection()
                .execute(
                    "UPDATE watchlist SET payload = ?1 WHERE position = ?2",
                    rusqlite::params![payload, position],
                )
                .unwrap();
        }
        assert!(store.candle_cache_allowed().is_some());
        refresh_allowed(&store);
        wait_for_background();
        assert_eq!(temp.cache.storage().load(&btc_hour(), 5_000).len(), 1);
        assert!(temp.cache.storage().load(&eth_hour(), 5_000).is_empty());
    }

    #[test]
    fn older_pages_work_for_eligible_favorites_and_stale_generations_drop() {
        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        let shared = favorite_store();
        let store = shared.lock().unwrap();
        set_enabled(&store, true).expect("save");
        wait_for_background();
        let access = CacheAccess::for_current();
        let key = access
            .key_if_eligible(
                DataSource::Binance,
                "BTCUSDT",
                SessionMode::Regular,
                Timeframe::HOUR_1,
                true,
            )
            .expect("eligible favorite");
        let older = vec![bar(10_000, 1.0), bar(20_000, 2.0), bar(30_000, 3.0)];
        access.store_older(&key, 50_000, 3, &older);
        assert_eq!(access.load_older(&key, 50_000, 3), Some(older.clone()));
        assert_eq!(
            access.load_older(&key, 50_000, 2),
            Some(vec![bar(20_000, 2.0), bar(30_000, 3.0)])
        );
        assert!(access.load_older(&key, 50_000, 10).is_none());
        assert!(access.load(&key, 5_000).is_empty());

        // Non-favorite, uneligible sources and stale/disallowed keys never read or write older.
        assert!(
            access
                .key_if_eligible(
                    DataSource::Binance,
                    "ETHUSDT",
                    SessionMode::Regular,
                    Timeframe::HOUR_1,
                    true,
                )
                .is_none()
        );
        for (source, symbol) in [
            (DataSource::Formula, "BTCUSDT/ETHUSDT"),
            (DataSource::Custom, "MYDATA"),
            (DataSource::MetaTrader, "EURUSD"),
            (DataSource::Formula, "MYDATA*2"),
        ] {
            assert!(
                access
                    .key_if_eligible(
                        source,
                        symbol,
                        SessionMode::Regular,
                        Timeframe::HOUR_1,
                        true
                    )
                    .is_none(),
                "{source:?} {symbol} must be excluded"
            );
        }
        let eth = eth_hour();
        let generation = temp.cache.generation();
        temp.cache
            .store_older(&eth, 50_000, 3, &[bar(40_000, 4.0)], generation);
        assert!(temp.cache.load_older(&eth, 50_000, 3).is_none());
        access.store_older(&eth, 50_000, 3, &[bar(40_000, 4.0)]);
        assert!(access.load_older(&eth, 50_000, 3).is_none());

        // Storing older pages does not touch the newest window or its refresh stamp.
        temp.cache.storage().store_bars(&key, &[bar(100_000, 9.0)]);
        let updated = temp.cache.storage().updated_at_ms(&key);
        access.store_older(&key, 90_000, 1, &[bar(80_000, 8.0)]);
        assert_eq!(temp.cache.storage().updated_at_ms(&key), updated);
        assert_eq!(
            temp.cache.storage().load(&key, 5_000),
            vec![bar(100_000, 9.0)]
        );
        assert_eq!(
            access.load_older(&key, 90_000, 1),
            Some(vec![bar(80_000, 8.0)])
        );

        // A clear invalidates an older handle: reads miss and writes are dropped.
        let stale = CacheAccess::for_current();
        stale.store_older(&key, 60_000, 3, &[bar(40_000, 4.0)]);
        assert!(stale.load_older(&key, 60_000, 3).is_some());
        temp.cache.clear_now();
        assert!(stale.load_older(&key, 50_000, 3).is_none());
        stale.store_older(&key, 70_000, 3, &[bar(60_000, 5.0)]);
        assert!(temp.cache.storage().load_older(&key, 70_000, 3).is_none());
        assert_eq!(temp.cache.bytes_on_disk(), 0);

        // After the clear a fresh handle writes again; switching off invalidates it and clears.
        let fresh = CacheAccess::for_current();
        fresh.store_older(&key, 50_000, 3, &older);
        assert_eq!(fresh.load_older(&key, 50_000, 3), Some(older.clone()));
        let before_off = CacheAccess::for_current();
        set_enabled(&store, false).expect("save");
        wait_for_background();
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        assert!(before_off.load_older(&key, 50_000, 3).is_none());
        before_off.store_older(&key, 50_000, 3, &older);
        assert_eq!(temp.cache.bytes_on_disk(), 0);
        let disabled = CacheAccess::for_current();
        disabled.store_older(&key, 50_000, 3, &older);
        assert!(disabled.load_older(&key, 50_000, 3).is_none());
        assert_eq!(temp.cache.bytes_on_disk(), 0);
    }

    #[test]
    fn background_prune_compacts_older_pages_and_stats_follow() {
        use crate::service::cache::disk::DiskCache;
        use crate::store::chart_candle_cache::{MAX_BARS, apply_allowed, apply_enabled_on};

        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        let btc_key = btc_hour();
        let eth_key = eth_hour();
        let allowed_both = AllowedSeries::new(
            [btc_key.asset_key(), eth_key.asset_key()],
            [Timeframe::HOUR_1.label().to_owned()],
        );
        apply_enabled_on(&temp.cache, true, allowed_both);
        wait_for_background();

        let base = 500_000_000_i64;
        let newest: Vec<Kline> = (0..MAX_BARS as i64)
            .map(|index| bar(base + index * 60_000, (index % 100) as f64 + 1.0))
            .collect();
        let older_base = base - 2_000 * 60_000;
        let older: Vec<Kline> = (0..2_000_i64)
            .map(|index| bar(older_base + index * 60_000, (index % 100) as f64 + 1.0))
            .collect();
        for key in [&btc_key, &eth_key] {
            temp.cache.storage().store_bars(key, &newest);
            temp.cache.storage().store_older(key, base, 2_000, &older);
        }
        let disk = DiskCache::at(temp.root());
        let stats_before = disk.stats();
        assert!(stats_before.candle_cache.bytes > 0);
        assert_eq!(stats_before.candle_cache.bytes, temp.cache.bytes_on_disk());
        assert_eq!(stats_before.total_bytes(), stats_before.candle_cache.bytes);
        assert!(temp.cache.load_older(&btc_key, base, 2_000).is_some());

        let old_access = CacheAccess::for_current();
        let allowed_btc = AllowedSeries::new(
            [btc_key.asset_key()],
            [Timeframe::HOUR_1.label().to_owned()],
        );
        apply_allowed(allowed_btc);
        assert!(
            old_access.load_older(&eth_key, base, 2_000).is_none(),
            "prune drops reads for a pair that became disallowed"
        );
        old_access.store_older(&eth_key, base, 2_000, &[bar(base - 60_000, 5.0)]);
        wait_for_background();

        let stats_after = disk.stats();
        assert!(
            stats_after.candle_cache.bytes * 2 < stats_before.candle_cache.bytes,
            "background prune shrank the candle cache from {} to {} bytes",
            stats_before.candle_cache.bytes,
            stats_after.candle_cache.bytes
        );
        assert_eq!(stats_after.candle_cache.bytes, temp.cache.bytes_on_disk());
        assert_eq!(stats_after.total_bytes(), stats_after.candle_cache.bytes);
        assert!(temp.cache.load_older(&btc_key, base, 2_000).is_some());
        assert!(
            temp.cache
                .storage()
                .load_older(&eth_key, base, 2_000)
                .is_none()
        );
        assert!(temp.cache.storage().load(&eth_key, MAX_BARS).is_empty());
        let access = CacheAccess::for_current();
        assert!(access.load_older(&btc_key, base, 2_000).is_some());
        assert!(access.load_older(&eth_key, base, 2_000).is_none());
    }

    #[test]
    fn allowed_snapshot_contains_only_favorites_and_favorite_timeframes() {
        let temp = TempCache::new();
        let _active = use_cache(temp.cache.clone());
        let shared = favorite_store();
        let store = shared.lock().unwrap();
        let allowed = store.candle_cache_allowed().expect("watchlists readable");
        assert!(allowed.allows(&btc_hour()));
        assert!(!allowed.allows(&eth_hour()));
        let five = SeriesKey::new(
            DataSource::Binance,
            "BTCUSDT",
            SessionMode::Regular,
            Timeframe::MINUTE_5,
        );
        assert!(!allowed.allows(&five));
        assert!(!AllowedSeries::default().allows(&btc_hour()));
    }
}
