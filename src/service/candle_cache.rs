//! The app's side of the on-disk candle cache (`store::chart_candle_cache`): the setting that
//! switches it on, the favorites snapshot it is allowed to hold, and the handle chart workers use
//! to read a series before the network and write network answers back.
//!
//! Only charts use it. The shared `service::fetch_candles` path (alerts, portfolios, overlays and
//! Pine `request.security`) never reads or writes this cache, so a cached bar cannot be taken for a
//! live one there.

use crate::service::work_queue;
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

/// Reads the setting and the allowed pairs and applies both to the running cache.
pub fn apply_enabled(store: &Store) {
    let enabled = store.candle_cache_enabled();
    let allowed = store.candle_cache_allowed().unwrap_or_default();
    chart_candle_cache::apply_enabled(enabled, allowed);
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
        self.cache.load(key, max)
    }

    /// Writes bars from a network answer, dropping the write if the cache was cleared or switched
    /// off since this handle was taken, or if the pair stopped being allowed.
    pub fn store(&self, key: &SeriesKey, bars: &[Kline], kind: WriteKind) {
        self.cache.store_fetched(key, bars, kind, self.generation);
    }

    /// Replaces a series after a restart.
    pub fn replace(&self, key: &SeriesKey, bars: &[Kline]) {
        self.cache.replace_fetched(key, bars, self.generation);
    }
}

/// Replaces a restarted series in the background, after checking its eligibility there.
pub fn replace_in_background(key: SeriesKey, bars: Vec<Kline>) {
    let access = CacheAccess::for_current();
    if !access.cache.eligible(&key) {
        return;
    }
    work_queue::submit(move || access.replace(&key, &bars));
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
