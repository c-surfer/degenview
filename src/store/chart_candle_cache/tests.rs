use super::*;

fn bar(open_time: i64, close: f64) -> Kline {
    Kline {
        open_time,
        close_time: open_time + 59_999,
        open: close,
        high: close + 1.0,
        low: (close - 1.0).max(0.0),
        close,
        volume: 10.0,
    }
}

fn key(source: DataSource, symbol: &str, session: SessionMode, length: Timeframe) -> SeriesKey {
    SeriesKey::new(source, symbol, session, length)
}

fn btc(length: Timeframe) -> SeriesKey {
    key(DataSource::Binance, "BTCUSDT", SessionMode::Regular, length)
}

#[test]
fn bars_round_trip_across_reopens_and_aliases_are_one_series() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let bars = vec![bar(1_000, 2.0), bar(2_000, 3.0), bar(3_000, 4.0)];
    // A bare Binance asset canonicalizes to its USDT market, as InstrumentId::key does.
    let alias = key(
        DataSource::Binance,
        "btc",
        SessionMode::Regular,
        Timeframe::HOUR_1,
    );
    storage.store_bars(&alias, &bars);
    assert_eq!(storage.load(&btc(Timeframe::HOUR_1), MAX_BARS), bars);
    assert!(storage.updated_at_ms(&btc(Timeframe::HOUR_1)).is_some());
    // A second cache at the same root opens the file afresh and reads the same bars back.
    let reopened = ChartCandleCache::at_root(temp.root());
    assert_eq!(reopened.load(&btc(Timeframe::HOUR_1), MAX_BARS), bars);
    assert!(reopened.bytes_on_disk() > 0);
}

#[test]
fn every_part_of_the_key_is_its_own_series() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let base = btc(Timeframe::HOUR_1);
    storage.store_bars(&base, &[bar(1_000, 1.0)]);
    let other_tf = btc(Timeframe::MINUTE_5);
    storage.store_bars(&other_tf, &[bar(1_000, 2.0)]);
    let other_session = key(
        DataSource::Binance,
        "BTCUSDT",
        SessionMode::Extended,
        Timeframe::HOUR_1,
    );
    storage.store_bars(&other_session, &[bar(1_000, 3.0)]);
    let other_source = key(
        DataSource::Bybit,
        "BTCUSDT",
        SessionMode::Regular,
        Timeframe::HOUR_1,
    );
    storage.store_bars(&other_source, &[bar(1_000, 4.0)]);
    let other_symbol = key(
        DataSource::Binance,
        "ETHUSDT",
        SessionMode::Regular,
        Timeframe::HOUR_1,
    );
    storage.store_bars(&other_symbol, &[bar(1_000, 5.0)]);

    assert_eq!(storage.load(&base, MAX_BARS)[0].close, 1.0);
    assert_eq!(storage.load(&other_tf, MAX_BARS)[0].close, 2.0);
    assert_eq!(storage.load(&other_session, MAX_BARS)[0].close, 3.0);
    assert_eq!(storage.load(&other_source, MAX_BARS)[0].close, 4.0);
    assert_eq!(storage.load(&other_symbol, MAX_BARS)[0].close, 5.0);
}

#[test]
fn upsert_updates_a_bar_and_trim_keeps_the_newest_five_thousand() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::MINUTE_1);
    let bars: Vec<Kline> = (0..MAX_BARS as i64 + 5)
        .map(|index| bar(index * 60_000, index as f64))
        .collect();
    storage.store_bars(&key, &bars);
    let loaded = storage.load(&key, MAX_BARS + 100);
    assert_eq!(loaded.len(), MAX_BARS);
    assert_eq!(loaded.first().unwrap().open_time, 5 * 60_000);
    assert_eq!(
        loaded.last().unwrap().open_time,
        (MAX_BARS as i64 + 4) * 60_000
    );

    let mut changed = bar(4 * 60_000, 99.0);
    changed.volume = 42.0;
    storage.store_bars(&key, &[changed]);
    let loaded = storage.load(&key, MAX_BARS);
    assert_eq!(loaded.len(), MAX_BARS);
    let tail = loaded.last().unwrap();
    assert_eq!(tail.open_time, (MAX_BARS as i64 + 4) * 60_000);
    // The changed bar fell out of the newest 5000 window, so it must not reappear.
    assert!(loaded.iter().all(|bar| bar.open_time >= 5 * 60_000));
    // An upsert inside the window replaces the bar.
    let mut touched = bar(10 * 60_000, 77.0);
    touched.volume = 7.0;
    storage.store_bars(&key, &[touched]);
    let loaded = storage.load(&key, MAX_BARS);
    let at_ten = loaded
        .iter()
        .find(|bar| bar.open_time == 10 * 60_000)
        .expect("still in the window");
    assert_eq!((at_ten.close, at_ten.volume), (77.0, 7.0));
}

#[test]
fn broken_bars_are_filtered_sorted_deduplicated_and_widened() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    let mut duplicate = bar(2_000, 20.0);
    duplicate.close = 25.0;
    let mut nan = bar(3_000, 30.0);
    nan.low = f64::NAN;
    let mut infinite = bar(4_000, 40.0);
    infinite.open = f64::INFINITY;
    let mut volume = bar(1_000, 10.0);
    volume.volume = f64::NAN;
    volume.high = 5.0;
    volume.low = 20.0;
    storage.store_bars(
        &key,
        &[
            bar(2_000, 1.0),
            nan,
            duplicate,
            infinite,
            volume,
            bar(0, -1.0),
        ],
    );
    let loaded = storage.load(&key, MAX_BARS);
    assert_eq!(
        loaded.iter().map(|bar| bar.open_time).collect::<Vec<_>>(),
        [0, 1_000, 2_000]
    );
    // Sorted ascending, the later duplicate wins.
    assert_eq!(loaded[0].open_time, 0);
    assert_eq!(loaded[1].open_time, 1_000);
    assert_eq!(loaded[1].volume, 0.0);
    assert_eq!(loaded[1].high, 10.0);
    assert_eq!(loaded[1].low, 10.0);
    assert_eq!(loaded[2].open_time, 2_000);
    assert_eq!(loaded[2].close, 25.0);
    assert_eq!(loaded[2].high, 25.0);
}

#[test]
fn replace_bars_drops_the_old_history() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    storage.store_bars(&key, &[bar(1_000, 1.0), bar(2_000, 2.0)]);
    storage.replace_bars(&key, &[bar(9_000, 9.0), bar(10_000, 10.0)]);
    let loaded = storage.load(&key, MAX_BARS);
    assert_eq!(
        loaded.iter().map(|bar| bar.open_time).collect::<Vec<_>>(),
        [9_000, 10_000]
    );
    assert_eq!(loaded[1].close, 10.0);
}

#[test]
fn prune_allowed_removes_disallowed_assets_and_timeframes() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let allowed_key = btc(Timeframe::HOUR_1);
    let removed_tf = btc(Timeframe::MINUTE_5);
    let removed_asset = key(
        DataSource::Binance,
        "ETHUSDT",
        SessionMode::Regular,
        Timeframe::HOUR_1,
    );
    storage.store_bars(&allowed_key, &[bar(1_000, 1.0)]);
    storage.store_bars(&removed_tf, &[bar(1_000, 2.0)]);
    storage.store_bars(&removed_asset, &[bar(1_000, 3.0)]);
    let allowed = AllowedSeries::new(
        [allowed_key.asset_key()],
        [Timeframe::HOUR_1.label().to_owned()],
    );
    storage.prune_allowed(&allowed);
    assert_eq!(storage.load(&allowed_key, MAX_BARS).len(), 1);
    assert!(storage.load(&removed_tf, MAX_BARS).is_empty());
    assert!(storage.load(&removed_asset, MAX_BARS).is_empty());
    // Sessions of an allowed asset and timeframe stay.
    let extended = key(
        DataSource::Binance,
        "BTCUSDT",
        SessionMode::Extended,
        Timeframe::HOUR_1,
    );
    storage.store_bars(&extended, &[bar(1_000, 4.0)]);
    storage.prune_allowed(&allowed);
    assert_eq!(storage.load(&extended, MAX_BARS).len(), 1);
}

#[test]
fn clear_all_removes_the_file_and_data() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    storage.store_bars(&key, &[bar(1_000, 1.0)]);
    let path = storage.path().expect("file cache").to_path_buf();
    assert!(path.exists());
    assert!(storage.bytes_on_disk() > 0);
    storage.clear_all();
    assert!(!path.exists());
    assert_eq!(storage.bytes_on_disk(), 0);
    assert!(storage.load(&key, MAX_BARS).is_empty());
    // The cache recreates itself lazily after a clear.
    storage.store_bars(&key, &[bar(2_000, 2.0)]);
    assert_eq!(storage.load(&key, MAX_BARS).len(), 1);
}

#[test]
fn the_file_stamps_its_version_and_a_newer_one_is_left_untouched() {
    let temp = TempCache::new();
    let path = cache_file_in(temp.root());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let connection = Connection::open(&path).unwrap();
        connection
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        connection
            .execute("CREATE TABLE future_layout (id INTEGER PRIMARY KEY)", [])
            .unwrap();
    }
    let before = fs::read(&path).unwrap();
    let modified_before = fs::metadata(&path).unwrap().modified().unwrap();
    assert!(!sidecar(&path, "-wal").exists());
    assert!(!sidecar(&path, "-shm").exists());

    let storage = ChartCandleCache::at_root(temp.root());
    for _ in 0..3 {
        storage.store_bars(&btc(Timeframe::HOUR_1), &[bar(1_000, 1.0)]);
        assert!(storage.load(&btc(Timeframe::HOUR_1), MAX_BARS).is_empty());
    }
    assert_eq!(
        fs::read(&path).unwrap(),
        before,
        "the file bytes are unchanged"
    );
    assert_eq!(
        fs::metadata(&path).unwrap().modified().unwrap(),
        modified_before,
        "repeated reads and writes do not touch the file"
    );
    assert!(!sidecar(&path, "-wal").exists());
    assert!(!sidecar(&path, "-shm").exists());
    {
        let connection =
            Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let mode: String = connection
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(
            mode.to_lowercase(),
            "delete",
            "the journal mode is unchanged"
        );
        let version: i64 = connection
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION + 1);
        let tables: i64 = connection
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'future_layout'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 1);
    }

    // The unavailable path is remembered for this handle: it is not retried or recreated.
    fs::remove_file(&path).unwrap();
    storage.store_bars(&btc(Timeframe::HOUR_1), &[bar(2_000, 2.0)]);
    assert!(!path.exists(), "the unavailable path is not touched again");

    let fresh = TempCache::new();
    fresh
        .cache
        .storage()
        .store_bars(&btc(Timeframe::HOUR_1), &[bar(1_000, 1.0)]);
    let connection = Connection::open(cache_file_in(fresh.root())).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION);
}

#[test]
fn a_damaged_file_is_dropped_and_rebuilt() {
    let temp = TempCache::new();
    let path = cache_file_in(temp.root());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(&path, b"not a sqlite database at all").unwrap();
    let storage = ChartCandleCache::at_root(temp.root());
    assert!(storage.load(&btc(Timeframe::HOUR_1), MAX_BARS).is_empty());
    storage.store_bars(&btc(Timeframe::HOUR_1), &[bar(1_000, 1.0)]);
    assert_eq!(
        storage.load(&btc(Timeframe::HOUR_1), MAX_BARS).len(),
        1,
        "the damaged file was replaced"
    );
}

#[test]
fn bytes_on_disk_counts_the_database_and_its_sidecars() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    storage.store_bars(&key, &[bar(1_000, 1.0)]);
    let path = storage.path().unwrap().to_path_buf();
    let expected: u64 = [path.clone(), sidecar(&path, "-wal"), sidecar(&path, "-shm")]
        .into_iter()
        .filter_map(|file| fs::metadata(file).ok())
        .map(|metadata| metadata.len())
        .sum();
    assert_eq!(storage.bytes_on_disk(), expected);
    assert!(expected > 0);
}

#[test]
fn a_disabled_cache_never_writes_a_file() {
    let cache = ChartCandleCache::new(Target::Disabled);
    let key = btc(Timeframe::HOUR_1);
    cache.store_bars(&key, &[bar(1_000, 1.0)]);
    assert!(cache.load(&key, MAX_BARS).is_empty());
    assert_eq!(cache.bytes_on_disk(), 0);
    assert!(cache.path().is_none());
}

#[test]
fn the_in_memory_cache_keeps_its_data_until_cleared() {
    let storage = ChartCandleCache::in_memory();
    let key = btc(Timeframe::HOUR_1);
    storage.store_bars(&key, &[bar(1_000, 1.0)]);
    assert_eq!(storage.load(&key, MAX_BARS).len(), 1);
    assert_eq!(storage.bytes_on_disk(), 0);
    storage.clear_all();
    assert!(storage.load(&key, MAX_BARS).is_empty());
}

#[test]
fn eligibility_excludes_rewritten_and_non_candle_sources() {
    assert!(eligible_source(DataSource::Binance, "BTCUSDT", true));
    assert!(!eligible_source(DataSource::Binance, "BTCUSDT", false));
    for source in [
        DataSource::Formula,
        DataSource::Custom,
        DataSource::MetaTrader,
        DataSource::Polymarket,
        DataSource::Kalshi,
        DataSource::CoinMarketCap,
    ] {
        assert!(
            !eligible_source(source, "BTCUSDT", true),
            "{source:?} must not be cached"
        );
    }
}

#[test]
fn allowed_series_are_the_favorites_assets_on_favorite_timeframes() {
    use crate::model::watchlist::{Watchlist, WatchlistInstrument};
    let mut favorites = Watchlist::new("Favorites");
    favorites.is_favorites = true;
    let btc = WatchlistInstrument::new(
        InstrumentId::new(DataSource::Binance, "BTC"),
        "Bitcoin",
        "BTC",
    );
    let mut card = WatchlistInstrument::new(
        InstrumentId::new(DataSource::CoinMarketCap, "portfolio:value"),
        "Portfolio Value",
        "PORT",
    );
    card.card = Some(crate::model::portfolio::card::PortfolioCard::new(
        crate::model::portfolio::card::CardKind::Value,
        None,
    ));
    favorites
        .entries
        .push(crate::model::watchlist::WatchlistEntry::Instrument(btc));
    favorites
        .entries
        .push(crate::model::watchlist::WatchlistEntry::Instrument(card));
    let other = Watchlist::new("Watch");
    let allowed = AllowedSeries::from_lists(&[favorites, other], &[Timeframe::HOUR_1]);
    assert!(allowed.allows(&key(
        DataSource::Binance,
        "BTCUSDT",
        SessionMode::Regular,
        Timeframe::HOUR_1
    )));
    // Alias spelling of the same market matches.
    assert!(allowed.allows(&key(
        DataSource::Binance,
        "btc",
        SessionMode::Regular,
        Timeframe::HOUR_1
    )));
    assert!(!allowed.allows(&key(
        DataSource::Binance,
        "ETHUSDT",
        SessionMode::Regular,
        Timeframe::HOUR_1
    )));
    assert!(!allowed.allows(&key(
        DataSource::Binance,
        "BTCUSDT",
        SessionMode::Regular,
        Timeframe::MINUTE_5
    )));
}

#[test]
fn the_setting_defaults_off_round_trips_and_ignores_garbage() {
    let store = Store::open_in_memory().expect("store");
    assert!(!store.candle_cache_enabled());
    store.set_candle_cache_enabled(true).unwrap();
    assert!(store.candle_cache_enabled());
    store.set_candle_cache_enabled(false).unwrap();
    assert!(!store.candle_cache_enabled());
    store.set_setting(ENABLED_KEY, &"garbage").unwrap();
    assert!(!store.candle_cache_enabled());
}

#[test]
fn a_ballooning_series_is_trimmed_to_the_newest_limit_by_offset() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    for chunk in 0..6 {
        let bars: Vec<Kline> = (0..1_000)
            .map(|index| bar((chunk * 1_000 + index) * 3_600_000, index as f64))
            .collect();
        storage.store_bars(&key, &bars);
    }
    let loaded = storage.load(&key, MAX_BARS);
    assert_eq!(loaded.len(), MAX_BARS);
    assert_eq!(loaded.first().unwrap().open_time, 1_000 * 3_600_000);
    assert_eq!(loaded.last().unwrap().open_time, 5_999 * 3_600_000);
}

fn shared_store() -> crate::store::SharedStore {
    Arc::new(std::sync::Mutex::new(
        Store::open_in_memory().expect("store"),
    ))
}

fn favorite_timeframe(shared: &crate::store::SharedStore, timeframe: Timeframe) {
    let store = shared.lock().expect("store");
    crate::store::Store::edit_timeframes(
        &store,
        crate::store::timeframe_picker::TimeframeEdit::ToggleFavorite(timeframe),
    )
    .expect("favorite timeframe");
}

fn btc_instrument() -> crate::model::watchlist::WatchlistInstrument {
    crate::model::watchlist::WatchlistInstrument::new(
        InstrumentId::new(DataSource::Binance, "BTCUSDT"),
        "Bitcoin",
        "BTC",
    )
}

#[test]
fn changing_the_favorites_list_prunes_the_cache() {
    let temp = TempCache::new();
    let _active = use_cache(temp.cache.clone());
    temp.cache.set_enabled(true);
    let shared = shared_store();
    let mut watchlist = crate::store::watchlist::WatchlistStore::new(shared.clone());
    favorite_timeframe(&shared, Timeframe::HOUR_1);
    let favorites = watchlist.favorites();
    let btc_id = InstrumentId::new(DataSource::Binance, "BTCUSDT");
    watchlist
        .add_to_list(favorites, btc_instrument())
        .expect("favorite");
    wait_for_background();
    let series = btc(Timeframe::HOUR_1);
    assert!(
        temp.cache.eligible(&series),
        "the added favorite is allowed"
    );
    temp.cache.storage().store_bars(&series, &[bar(1_000, 1.0)]);

    watchlist
        .remove_from_list(favorites, &btc_id)
        .expect("remove");
    wait_for_background();
    assert!(!temp.cache.eligible(&series));
    assert!(
        temp.cache.storage().load(&series, MAX_BARS).is_empty(),
        "removing the only favorite pruned its series"
    );
}

#[test]
fn changing_favorite_timeframes_prunes_only_the_removed_timeframe() {
    let temp = TempCache::new();
    let _active = use_cache(temp.cache.clone());
    temp.cache.set_enabled(true);
    let shared = shared_store();
    let mut watchlist = crate::store::watchlist::WatchlistStore::new(shared.clone());
    watchlist
        .add_to_list(watchlist.favorites(), btc_instrument())
        .expect("favorite");
    favorite_timeframe(&shared, Timeframe::HOUR_1);
    favorite_timeframe(&shared, Timeframe::MINUTE_5);
    wait_for_background();

    let hour = btc(Timeframe::HOUR_1);
    let five = btc(Timeframe::MINUTE_5);
    let eth = key(
        DataSource::Binance,
        "ETHUSDT",
        SessionMode::Regular,
        Timeframe::HOUR_1,
    );
    assert!(temp.cache.eligible(&hour));
    assert!(temp.cache.eligible(&five));
    temp.cache.storage().store_bars(&hour, &[bar(1_000, 1.0)]);
    temp.cache.storage().store_bars(&five, &[bar(1_000, 2.0)]);
    temp.cache.storage().store_bars(&eth, &[bar(1_000, 3.0)]);

    favorite_timeframe(&shared, Timeframe::MINUTE_5);
    wait_for_background();
    assert_eq!(temp.cache.storage().load(&hour, MAX_BARS).len(), 1);
    assert!(temp.cache.storage().load(&five, MAX_BARS).is_empty());
    assert!(temp.cache.storage().load(&eth, MAX_BARS).is_empty());

    // A pinned (not starred) timeframe is not a favorite one.
    let custom = Timeframe::new(22, degenview_market_core::TimeUnit::Minute).unwrap();
    let store = shared.lock().unwrap();
    store
        .edit_timeframes(crate::store::timeframe_picker::TimeframeEdit::Keep(custom))
        .unwrap();
    assert!(!temp.cache.eligible(&btc(custom)));
}

#[test]
fn reloading_the_watchlists_from_store_prunes_the_cache() {
    let temp = TempCache::new();
    let _active = use_cache(temp.cache.clone());
    temp.cache.set_enabled(true);
    let shared = shared_store();
    let mut watchlist = crate::store::watchlist::WatchlistStore::new(shared.clone());
    watchlist
        .add_to_list(watchlist.favorites(), btc_instrument())
        .expect("favorite");
    favorite_timeframe(&shared, Timeframe::HOUR_1);
    wait_for_background();

    let btc_key = btc(Timeframe::HOUR_1);
    let eth_key = key(
        DataSource::Binance,
        "ETHUSDT",
        SessionMode::Regular,
        Timeframe::HOUR_1,
    );
    temp.cache
        .storage()
        .store_bars(&btc_key, &[bar(1_000, 1.0)]);
    temp.cache
        .storage()
        .store_bars(&eth_key, &[bar(1_000, 2.0)]);

    // Another process (sync) replaced the Favorites list with ETH alone.
    {
        let store = shared.lock().unwrap();
        let mut favorites = crate::model::watchlist::Watchlist::new("Favorites");
        favorites.is_favorites = true;
        favorites
            .entries
            .push(crate::model::watchlist::WatchlistEntry::Instrument(
                crate::model::watchlist::WatchlistInstrument::new(
                    InstrumentId::new(DataSource::Binance, "ETHUSDT"),
                    "Ethereum",
                    "ETH",
                ),
            ));
        store
            .replace_documents("watchlist", &[favorites])
            .expect("store watchlists");
    }
    watchlist.reload();
    wait_for_background();
    assert!(temp.cache.storage().load(&btc_key, MAX_BARS).is_empty());
    assert_eq!(temp.cache.storage().load(&eth_key, MAX_BARS).len(), 1);
}

#[test]
fn a_quick_off_then_on_still_clears_the_old_cache_before_pruning() {
    let temp = TempCache::new();
    let _active = use_cache(temp.cache.clone());
    let allowed = AllowedSeries::new(
        [btc(Timeframe::HOUR_1).asset_key()],
        [Timeframe::HOUR_1.label().to_owned()],
    );
    apply_enabled_on(&temp.cache, true, allowed.clone());
    wait_for_background();
    let kept = btc(Timeframe::HOUR_1);
    let removed = key(
        DataSource::Binance,
        "ETHUSDT",
        SessionMode::Regular,
        Timeframe::HOUR_1,
    );
    temp.cache.storage().store_bars(&kept, &[bar(1_000, 1.0)]);
    temp.cache
        .storage()
        .store_bars(&removed, &[bar(1_000, 2.0)]);

    // Turning the cache off and on again before the worker ran must still clear the old files,
    // then prune what is written after the clear.
    apply_enabled_on(&temp.cache, false, allowed.clone());
    apply_enabled_on(&temp.cache, true, allowed.clone());
    wait_for_background();
    assert!(temp.cache.storage().load(&kept, MAX_BARS).is_empty());
    assert!(temp.cache.storage().load(&removed, MAX_BARS).is_empty());
    assert!(!cache_file_in(temp.root()).exists());
    assert_eq!(temp.cache.bytes_on_disk(), 0);

    temp.cache.storage().store_bars(&kept, &[bar(2_000, 3.0)]);
    temp.cache
        .storage()
        .store_bars(&removed, &[bar(2_000, 4.0)]);
    apply_allowed(allowed);
    wait_for_background();
    assert_eq!(temp.cache.storage().load(&kept, MAX_BARS).len(), 1);
    assert!(temp.cache.storage().load(&removed, MAX_BARS).is_empty());
}

#[test]
fn clear_now_invalidates_a_pending_prune_and_does_not_recreate_the_file() {
    let temp = TempCache::new();
    let _active = use_cache(temp.cache.clone());
    let allowed = AllowedSeries::new(
        [btc(Timeframe::HOUR_1).asset_key()],
        [Timeframe::HOUR_1.label().to_owned()],
    );
    apply_enabled_on(&temp.cache, true, allowed.clone());
    wait_for_background();
    temp.cache
        .storage()
        .store_bars(&btc(Timeframe::HOUR_1), &[bar(1_000, 1.0)]);
    {
        let mut queue = degenview_market_core::lock::lock(&QUEUE);
        let queue = queue.get_or_insert_with(|| Queue {
            pending: Vec::new(),
            running: false,
        });
        queue.pending.push(Job {
            cache: temp.cache.clone(),
            clear: false,
            prune: true,
            generation: temp.cache.generation(),
        });
    }
    temp.cache.clear_now();
    let pending = degenview_market_core::lock::lock(&QUEUE)
        .as_ref()
        .is_some_and(|queue| {
            queue
                .pending
                .iter()
                .any(|job| Arc::ptr_eq(&job.cache, &temp.cache))
        });
    assert!(!pending, "the queued prune job was dropped");
    wait_for_background();
    assert!(!cache_file_in(temp.root()).exists());
    assert_eq!(temp.cache.bytes_on_disk(), 0);

    apply_allowed(allowed);
    wait_for_background();
    assert!(
        !cache_file_in(temp.root()).exists(),
        "a later prune does not recreate the cleared file"
    );
    assert_eq!(temp.cache.bytes_on_disk(), 0);
}

#[test]
fn clear_now_waits_out_an_in_flight_prune_and_no_background_work_revives_the_file() {
    let temp = TempCache::new();
    let _active = use_cache(temp.cache.clone());
    let kept = btc(Timeframe::HOUR_1);
    let allowed = AllowedSeries::new([kept.asset_key()], [Timeframe::HOUR_1.label().to_owned()]);
    apply_enabled_on(&temp.cache, true, allowed.clone());
    wait_for_background();
    temp.cache.storage().store_bars(&kept, &[bar(1_000, 1.0)]);

    let gate = Arc::new(PruneGate::new());
    temp.cache.set_test_prune_gate(Some(gate.clone()));
    apply_allowed(allowed.clone());
    gate.wait_entered();

    let generation = temp.cache.generation();
    let cache = temp.cache.clone();
    let clearer = std::thread::spawn(move || cache.clear_now());
    while temp.cache.generation() == generation {
        std::thread::yield_now();
    }
    gate.release();
    clearer.join().expect("clear thread");
    temp.cache.set_test_prune_gate(None);
    wait_for_background();

    assert!(!cache_file_in(temp.root()).exists());
    assert_eq!(temp.cache.bytes_on_disk(), 0);
    assert!(temp.cache.storage().load(&kept, MAX_BARS).is_empty());

    apply_allowed(allowed.clone());
    wait_for_background();
    assert!(!cache_file_in(temp.root()).exists());
    apply_enabled_on(&temp.cache, true, allowed);
    wait_for_background();
    assert!(!cache_file_in(temp.root()).exists());
    assert_eq!(temp.cache.bytes_on_disk(), 0);
}

#[test]
fn a_newer_wal_file_is_left_untouched_and_its_unavailability_remembered() {
    let temp = TempCache::new();
    let path = cache_file_in(temp.root());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let writer = Connection::open(&path).unwrap();
    writer.pragma_update(None, "journal_mode", "WAL").unwrap();
    writer
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
    writer
        .execute("CREATE TABLE future_layout (id INTEGER PRIMARY KEY)", [])
        .unwrap();
    assert!(
        sidecar(&path, "-wal").exists(),
        "the newer stamp lives in the WAL"
    );

    let storage = ChartCandleCache::at_root(temp.root());
    storage.store_bars(&btc(Timeframe::HOUR_1), &[bar(1_000, 1.0)]);
    assert!(storage.load(&btc(Timeframe::HOUR_1), MAX_BARS).is_empty());
    let version: i64 = writer
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, SCHEMA_VERSION + 1);
    let series_tables: i64 = writer
        .query_row(
            "SELECT count(*) FROM sqlite_master WHERE type = 'table' AND name = 'series'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(
        series_tables, 0,
        "the newer file was not migrated or stamped"
    );
    drop(writer);
}

type FileSnapshot = Vec<(PathBuf, Vec<u8>, std::time::SystemTime)>;

fn snapshot_files(path: &Path) -> FileSnapshot {
    [
        path.to_path_buf(),
        sidecar(path, "-wal"),
        sidecar(path, "-shm"),
    ]
    .into_iter()
    .filter_map(|file| {
        let metadata = fs::metadata(&file).ok()?;
        let bytes = fs::read(&file).ok()?;
        Some((file, bytes, metadata.modified().ok()?))
    })
    .collect()
}

/// A database whose main file stamps `SCHEMA_VERSION` and whose WAL carries the newer stamp,
/// restored after the writer closed without `-shm` when `keep_shm` is false.
fn write_newer_wal_database(path: &Path, keep_shm: bool) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let connection = Connection::open(path).unwrap();
        connection
            .pragma_update(None, "journal_mode", "DELETE")
            .unwrap();
        connection
            .execute("CREATE TABLE base_layout (id INTEGER PRIMARY KEY)", [])
            .unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION)
            .unwrap();
    }
    let (db, wal, shm) = {
        let writer = Connection::open(path).unwrap();
        writer.pragma_update(None, "journal_mode", "WAL").unwrap();
        writer
            .execute("CREATE TABLE future_layout (id INTEGER PRIMARY KEY)", [])
            .unwrap();
        writer
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        let wal_path = sidecar(path, "-wal");
        let shm_path = sidecar(path, "-shm");
        assert!(
            wal_path.exists() && shm_path.exists(),
            "the newer stamp and its sidecars exist while the writer is open"
        );
        (
            fs::read(path).unwrap(),
            fs::read(&wal_path).unwrap(),
            fs::read(&shm_path).unwrap(),
        )
    };
    for file in [
        path.to_path_buf(),
        sidecar(path, "-wal"),
        sidecar(path, "-shm"),
    ] {
        let _ = fs::remove_file(file);
    }
    fs::write(path, db).unwrap();
    fs::write(sidecar(path, "-wal"), wal).unwrap();
    if keep_shm {
        fs::write(sidecar(path, "-shm"), shm).unwrap();
    }
}

#[test]
fn a_newer_wal_file_is_left_untouched_with_and_without_shm_and_its_unavailability_remembered() {
    for keep_shm in [false, true] {
        let temp = TempCache::new();
        let path = cache_file_in(temp.root());
        write_newer_wal_database(&path, keep_shm);
        // The main file alone still holds the old stamp; only the WAL update has the newer one.
        let main = Connection::open_with_flags(
            readonly_uri(&path, false),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_URI
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .unwrap();
        let main_version: i64 = main
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(main_version, SCHEMA_VERSION);
        drop(main);
        assert_eq!(sidecar(&path, "-shm").exists(), keep_shm);

        let before = snapshot_files(&path);
        assert_eq!(before.len(), if keep_shm { 3 } else { 2 });
        match file_version(&path) {
            Ok(version) => {
                assert!(keep_shm, "only an existing -shm can be read safely");
                assert_eq!(version, SCHEMA_VERSION + 1);
            }
            Err(OpenFailure::Unavailable) => {
                assert!(!keep_shm, "an existing -shm is read without changes");
            }
            Err(_) => panic!("unexpected failure reading the newer WAL version"),
        }
        assert_eq!(
            snapshot_files(&path),
            before,
            "checking the version must not create or change db/wal/shm (shm={keep_shm})"
        );

        let key = btc(Timeframe::HOUR_1);
        let allowed = AllowedSeries::new([key.asset_key()], [Timeframe::HOUR_1.label().to_owned()]);
        for first in ["load", "store", "prune"] {
            let storage = ChartCandleCache::at_root(temp.root());
            match first {
                "load" => assert!(storage.load(&key, MAX_BARS).is_empty()),
                "store" => storage.store_bars(&key, &[bar(1_000, 1.0)]),
                "prune" => storage.prune_allowed(&allowed),
                _ => unreachable!(),
            }
            assert!(
                storage.unavailable.load(Ordering::Acquire),
                "{first} remembers the newer WAL as unavailable"
            );
            // Later calls on the same handle retain that state without touching anything.
            assert!(storage.load(&key, MAX_BARS).is_empty());
            storage.store_bars(&key, &[bar(2_000, 2.0)]);
            storage.prune_allowed(&allowed);
            assert_eq!(
                snapshot_files(&path),
                before,
                "{first} and later calls leave db/wal/shm untouched (shm={keep_shm})"
            );
        }
    }
}

#[test]
fn a_current_wal_cache_reopens_and_serves_load_store_prune_and_clear() {
    let temp = TempCache::new();
    let path = cache_file_in(temp.root());
    let key = btc(Timeframe::HOUR_1);
    let bars = [bar(1_000, 1.0), bar(2_000, 2.0)];
    let mut crashed = Vec::new();
    {
        let storage = ChartCandleCache::at_root(temp.root());
        storage.store_bars(&key, &bars);
        let files = [path.clone(), sidecar(&path, "-wal"), sidecar(&path, "-shm")];
        for file in &files {
            assert!(file.exists(), "a live WAL cache has {}", file.display());
            crashed.push((file.clone(), fs::read(file).unwrap()));
        }
        storage.close();
        // Put back the files as a crash leaves them: the latest bars live in the WAL.
        for file in &files {
            let _ = fs::remove_file(file);
        }
        for (file, bytes) in &crashed {
            fs::write(file, bytes).unwrap();
        }
    }
    assert!(sidecar(&path, "-wal").exists());
    assert!(sidecar(&path, "-shm").exists());

    let storage = ChartCandleCache::at_root(temp.root());
    assert_eq!(storage.load(&key, MAX_BARS), bars);
    storage.store_bars(&key, &[bar(3_000, 3.0)]);
    assert_eq!(
        storage
            .load(&key, MAX_BARS)
            .iter()
            .map(|bar| bar.open_time)
            .collect::<Vec<_>>(),
        [1_000, 2_000, 3_000]
    );
    let allowed = AllowedSeries::new([key.asset_key()], [Timeframe::HOUR_1.label().to_owned()]);
    storage.prune_allowed(&allowed);
    assert_eq!(storage.load(&key, MAX_BARS).len(), 3);
    storage.clear_all();
    assert!(!path.exists());
    assert!(!sidecar(&path, "-wal").exists());
    assert!(!sidecar(&path, "-shm").exists());
    assert!(storage.load(&key, MAX_BARS).is_empty());
    assert_eq!(storage.bytes_on_disk(), 0);
}
