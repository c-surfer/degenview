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
    storage.store_older(&key, 50_000, 1, &[bar(9_000, 9.0)]);
    assert!(storage.load_older(&key, 50_000, 1).is_some());
    let path = storage.path().expect("file cache").to_path_buf();
    assert!(path.exists());
    assert!(storage.bytes_on_disk() > 0);
    storage.clear_all();
    assert!(!path.exists());
    assert_eq!(storage.bytes_on_disk(), 0);
    assert!(storage.load(&key, MAX_BARS).is_empty());
    assert!(storage.load_older(&key, 50_000, 10).is_none());
    // The cache recreates itself lazily after a clear, including its older pages.
    storage.store_bars(&key, &[bar(2_000, 2.0)]);
    assert_eq!(storage.load(&key, MAX_BARS).len(), 1);
    storage.store_older(&key, 2_000, 1, &[bar(1_000, 1.5)]);
    assert_eq!(
        storage.load_older(&key, 2_000, 1),
        Some(vec![bar(1_000, 1.5)])
    );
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
        storage.store_older(&btc(Timeframe::HOUR_1), 10_000, 10, &[bar(2_000, 2.0)]);
        assert!(storage.load(&btc(Timeframe::HOUR_1), MAX_BARS).is_empty());
        assert!(
            storage
                .load_older(&btc(Timeframe::HOUR_1), 10_000, 10)
                .is_none()
        );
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
fn eligibility_excludes_rewritten_non_candle_and_moving_feed_sources() {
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
    // Alpaca moves its shares, ETFs and coins between IEX and SIP with the account plan:
    // their feed revision is not a durable identity for an on-disk series.
    assert!(!stable_feed(DataSource::Alpaca, "AAPL"));
    assert!(!eligible_source(DataSource::Alpaca, "AAPL", true));
    assert!(!eligible_source(
        DataSource::Formula,
        "ALPACA:AAPL/SPY",
        true
    ));
    // An Alpaca option contract stays on one feed and may be cached.
    assert!(stable_feed(DataSource::Alpaca, "AAPL261218C00200000"));
    assert!(eligible_source(
        DataSource::Alpaca,
        "AAPL261218C00200000",
        true
    ));
    assert!(stable_feed(DataSource::Binance, "BTCUSDT"));
}

#[test]
fn prune_drops_series_of_sources_no_longer_eligible() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let stock = key(
        DataSource::Alpaca,
        "AAPL",
        SessionMode::Regular,
        Timeframe::MINUTE_1,
    );
    let option = key(
        DataSource::Alpaca,
        "AAPL261218C00200000",
        SessionMode::Regular,
        Timeframe::MINUTE_1,
    );
    let kept = btc(Timeframe::HOUR_1);
    for key in [&stock, &option, &kept] {
        storage.store_bars(key, &[bar(1_000, 1.0)]);
    }
    let allowed = AllowedSeries::new(
        [stock.asset_key(), option.asset_key(), kept.asset_key()],
        [
            Timeframe::MINUTE_1.label().to_owned(),
            Timeframe::HOUR_1.label().to_owned(),
        ],
    );
    let outcome = storage.prune_allowed(&allowed);
    assert_eq!(
        outcome,
        PruneOutcome {
            removed_any: true,
            removed_series: 1,
            remaining_series: 2,
        }
    );
    assert!(
        storage.load(&stock, MAX_BARS).is_empty(),
        "old Alpaca stock series with a moving feed are dropped"
    );
    assert_eq!(storage.load(&option, MAX_BARS).len(), 1);
    assert_eq!(storage.load(&kept, MAX_BARS).len(), 1);
}

#[test]
fn older_coverage_is_computed_from_the_bars_actually_saved() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    let mut invalid = bar(70_000, 7.0);
    invalid.high = f64::NAN;
    let mut duplicate = bar(5_000, 1.5);
    duplicate.close = 2.0;
    let expected_duplicate = duplicate.clone();
    // Out-of-range, non-finite, unsorted and duplicate bars are dropped or normalized before
    // coverage is taught.
    storage.store_older(
        &key,
        80_000,
        10,
        &[
            bar(60_000, 6.0),
            bar(100_000, 10.0),
            invalid,
            bar(5_000, 1.0),
            duplicate,
            bar(-5, 0.5),
        ],
    );
    let span: (i64, i64) = storage
        .with_connection(false, |connection| {
            connection.query_row(
                "SELECT start_ms, end_ms FROM older_span WHERE series = 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .expect("span");
    assert_eq!(
        span,
        (5_000, 80_000),
        "non-empty coverage starts at the oldest saved bar, never at 0"
    );
    assert_eq!(
        storage.load_older(&key, 80_000, 2),
        Some(vec![expected_duplicate, bar(60_000, 6.0)])
    );
    assert!(
        storage.load_older(&key, 80_000, 10).is_none(),
        "a short page does not prove the start of history"
    );

    // Trimming to `max` keeps the newest bars and their true coverage, not the trim's start.
    let trimmed = btc(Timeframe::MINUTE_5);
    storage.store_older(&trimmed, 30_000, 1, &[bar(10_000, 1.0), bar(20_000, 2.0)]);
    let span: (i64, i64) = storage
        .with_connection(false, |connection| {
            connection.query_row(
                "SELECT start_ms, end_ms FROM older_span
                 WHERE series = (SELECT id FROM series WHERE length = ?1)",
                [Timeframe::MINUTE_5.label()],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
        })
        .expect("trimmed span");
    assert_eq!(span, (20_000, 30_000));
    assert_eq!(
        storage.load_older(&trimmed, 30_000, 1),
        Some(vec![bar(20_000, 2.0)])
    );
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
        for first in ["load", "store", "prune", "load_older", "store_older"] {
            let storage = ChartCandleCache::at_root(temp.root());
            match first {
                "load" => assert!(storage.load(&key, MAX_BARS).is_empty()),
                "store" => storage.store_bars(&key, &[bar(1_000, 1.0)]),
                "prune" => {
                    storage.prune_allowed(&allowed);
                }
                "load_older" => assert!(storage.load_older(&key, 10_000, 10).is_none()),
                "store_older" => storage.store_older(&key, 10_000, 10, &[bar(2_000, 2.0)]),
                _ => unreachable!(),
            }
            assert!(
                storage.unavailable.load(Ordering::Acquire),
                "{first} remembers the newer WAL as unavailable"
            );
            // Later calls on the same handle retain that state without touching anything.
            assert!(storage.load(&key, MAX_BARS).is_empty());
            assert!(storage.load_older(&key, 10_000, 10).is_none());
            storage.store_bars(&key, &[bar(2_000, 2.0)]);
            storage.store_older(&key, 10_000, 10, &[bar(3_000, 3.0)]);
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
fn older_pages_round_trip_only_with_proven_coverage_and_stay_out_of_the_newest_window() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    storage.store_bars(&key, &[bar(10_000, 1.0), bar(11_000, 2.0)]);
    let updated_before = storage.updated_at_ms(&key).expect("series row");
    storage.with_connection(false, |connection| {
        connection.execute("UPDATE series SET updated_at_ms = 123", [])?;
        Ok(())
    });
    storage.store_older(
        &key,
        50_000,
        3,
        &[bar(10_000, 10.0), bar(20_000, 20.0), bar(30_000, 30.0)],
    );
    assert_eq!(storage.updated_at_ms(&key), Some(123));
    assert_ne!(updated_before, 123);
    // Older pages never enter the newest 5,000-bar window, and `load` never sees them.
    assert_eq!(
        storage.load(&key, MAX_BARS),
        [bar(10_000, 1.0), bar(11_000, 2.0)]
    );
    assert_eq!(
        storage.load_older(&key, 50_000, 3),
        Some(vec![
            bar(10_000, 10.0),
            bar(20_000, 20.0),
            bar(30_000, 30.0)
        ])
    );
    // A full page needs a stored span reaching the requested end.
    assert_eq!(
        storage.load_older(&key, 50_000, 2),
        Some(vec![bar(20_000, 20.0), bar(30_000, 30.0)])
    );
    assert!(storage.load_older(&key, 50_000, 4).is_none());
    assert!(storage.load_older(&key, 51_000, 3).is_none());
    assert!(storage.load_older(&key, 60_000, 3).is_none());
    assert!(storage.load_older(&key, 10_000, 3).is_none());
    assert!(storage.load_older(&key, 50_000, 0).is_none());
    assert!(
        storage
            .load_older(&btc(Timeframe::MINUTE_5), 50_000, 3)
            .is_none()
    );
    // Replacing the series leaves the older pages alone.
    storage.replace_bars(&key, &[bar(90_000, 9.0)]);
    assert_eq!(storage.load(&key, MAX_BARS), [bar(90_000, 9.0)]);
    assert_eq!(
        storage.load_older(&key, 50_000, 3).map(|bars| bars.len()),
        Some(3)
    );
}

#[test]
fn older_short_history_requires_a_span_from_zero() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::MINUTE_5);
    storage.store_older(
        &key,
        30_000,
        10,
        &[bar(0, 1.0), bar(10_000, 2.0), bar(20_000, 3.0)],
    );
    assert_eq!(
        storage.load_older(&key, 30_000, 10),
        Some(vec![bar(0, 1.0), bar(10_000, 2.0), bar(20_000, 3.0)])
    );
    assert_eq!(
        storage.load_older(&key, 30_000, 2),
        Some(vec![bar(10_000, 2.0), bar(20_000, 3.0)])
    );
    assert_eq!(
        storage.load_older(&key, 25_000, 10),
        Some(vec![bar(0, 1.0), bar(10_000, 2.0), bar(20_000, 3.0)])
    );
    assert_eq!(
        storage.load_older(&key, 15_000, 10),
        Some(vec![bar(0, 1.0), bar(10_000, 2.0)])
    );
    assert!(storage.load_older(&key, 31_000, 10).is_none());

    // A short non-empty page at real timestamps proves only [oldest, end), not history from 0:
    // a request for more bars than it holds is a miss until an empty answer proves the start.
    let other = btc(Timeframe::HOUR_1);
    storage.store_older(&other, 30_000, 10, &[bar(10_000, 1.0), bar(20_000, 2.0)]);
    assert!(
        storage.load_older(&other, 30_000, 10).is_none(),
        "a short non-empty page is not the start of history"
    );
    assert_eq!(
        storage.load_older(&other, 30_000, 2),
        Some(vec![bar(10_000, 1.0), bar(20_000, 2.0)])
    );
    // An empty venue answer proves history starts below its end; the short page can then serve
    // a full request with the true coverage from zero.
    storage.store_older(&other, 30_000, 10, &[]);
    assert_eq!(
        storage.load_older(&other, 30_000, 10),
        Some(vec![bar(10_000, 1.0), bar(20_000, 2.0)])
    );
}

#[test]
fn adjacent_and_overlapping_older_pages_merge_and_bridge_gaps() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    storage.store_older(&key, 10_000, 10, &[bar(7_000, 7.0), bar(9_000, 9.0)]);
    storage.store_older(&key, 7_000, 10, &[bar(4_000, 4.0), bar(6_000, 6.0)]);
    storage.store_older(&key, 11_000, 10, &[bar(10_000, 10.0)]);
    assert_eq!(
        storage
            .load_older(&key, 11_000, 2)
            .map(|bars| bars.iter().map(|bar| bar.open_time).collect::<Vec<_>>()),
        Some(vec![9_000, 10_000])
    );
    // An overlapping page updates a bar and keeps the single merged span.
    storage.store_older(&key, 9_000, 10, &[bar(5_000, 55.0), bar(8_000, 8.0)]);
    storage.store_older(&key, 4_000, 10, &[bar(0, 0.0)]);
    let all = storage.load_older(&key, 9_000, 10).expect("covered from 0");
    assert_eq!(
        all.iter().map(|bar| bar.open_time).collect::<Vec<_>>(),
        [0, 4_000, 5_000, 6_000, 7_000, 8_000]
    );
    assert_eq!(
        all.iter().find(|bar| bar.open_time == 5_000).unwrap().close,
        55.0
    );
    // Shifted ends inside the merged span read; ends beyond it miss.
    assert_eq!(
        storage
            .load_older(&key, 6_500, 10)
            .map(|bars| bars.iter().map(|bar| bar.open_time).collect::<Vec<_>>()),
        Some(vec![0, 4_000, 5_000, 6_000])
    );
    assert_eq!(
        storage
            .load_older(&key, 6_500, 2)
            .map(|bars| bars.iter().map(|bar| bar.open_time).collect::<Vec<_>>()),
        Some(vec![5_000, 6_000])
    );
    assert!(storage.load_older(&key, 12_000, 10).is_none());
    assert!(storage.load_older(&key, 12_000, 2).is_none());

    // Two separated spans do not cover the gap between them until a bridging page arrives.
    // Full pages (two bars for a limit of two) prove only their own oldest..end ranges.
    let gapped = key_binance("ETHUSDT", Timeframe::HOUR_1);
    storage.store_older(&gapped, 20_000, 2, &[bar(10_000, 10.0), bar(15_000, 15.0)]);
    storage.store_older(&gapped, 5_000, 2, &[bar(0, 0.0), bar(2_000, 2.0)]);
    assert!(storage.load_older(&gapped, 20_000, 10).is_none());
    assert!(storage.load_older(&gapped, 10_000, 10).is_none());
    assert_eq!(
        storage
            .load_older(&gapped, 5_000, 1)
            .map(|bars| bars.iter().map(|bar| bar.open_time).collect::<Vec<_>>()),
        Some(vec![2_000])
    );
    storage.store_older(&gapped, 10_000, 2, &[bar(5_000, 5.0), bar(8_000, 8.0)]);
    assert_eq!(
        storage
            .load_older(&gapped, 20_000, 10)
            .map(|bars| bars.iter().map(|bar| bar.open_time).collect::<Vec<_>>()),
        Some(vec![0, 2_000, 5_000, 8_000, 10_000, 15_000])
    );
}

fn key_binance(symbol: &str, length: Timeframe) -> SeriesKey {
    key(DataSource::Binance, symbol, SessionMode::Regular, length)
}

#[test]
fn an_empty_older_page_marks_the_start_of_history_and_bad_bars_are_filtered_and_normalized() {
    // A non-empty answer filtered to nothing teaches nothing and does not open the file.
    let bad = TempCache::new();
    let bad_storage = bad.cache.storage();
    let bad_key = btc(Timeframe::HOUR_1);
    bad_storage.store_older(&bad_key, 50_000, 10, &[bar(60_000, 1.0), bar(-5, 2.0)]);
    assert_eq!(bad_storage.bytes_on_disk(), 0);
    assert!(
        !cache_file_in(bad.root()).exists(),
        "an answer filtered to nothing does not open or create the file"
    );
    // The venue's own empty answer proves the start of history.
    bad_storage.store_older(&bad_key, 50_000, 10, &[]);
    assert_eq!(
        bad_storage.load_older(&bad_key, 50_000, 10),
        Some(Vec::new())
    );
    assert!(bad_storage.load(&bad_key, MAX_BARS).is_empty());

    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);

    storage.store_older(&key, 10_000, 10, &[bar(0, 1.0), bar(5_000, 2.0)]);
    assert_eq!(
        storage.load_older(&key, 10_000, 10).map(|bars| bars.len()),
        Some(2)
    );
    // Bars at or past the requested end, negative times and non-finite prices are dropped.
    let mut nan = bar(3_000, 3.0);
    nan.low = f64::NAN;
    let mut widened = bar(1_000, 5.0);
    widened.high = 1.0;
    widened.low = 9.0;
    widened.volume = f64::NAN;
    storage.store_older(
        &key,
        11_000,
        10,
        &[
            widened,
            bar(11_000, 7.0),
            bar(12_000, 8.0),
            bar(-10, 9.0),
            nan,
        ],
    );
    let loaded = storage.load_older(&key, 11_000, 10).expect("covered");
    assert_eq!(
        loaded.iter().map(|bar| bar.open_time).collect::<Vec<_>>(),
        [0, 1_000, 5_000]
    );
    let widened = loaded
        .iter()
        .find(|bar| bar.open_time == 1_000)
        .expect("valid bar kept");
    assert_eq!((widened.high, widened.low, widened.volume), (5.0, 5.0, 0.0));

    // Upserting an older bar replaces it.
    storage.store_older(&key, 6_000, 10, &[bar(5_000, 55.0)]);
    let loaded = storage.load_older(&key, 10_000, 10).expect("still covered");
    assert_eq!(
        loaded
            .iter()
            .find(|bar| bar.open_time == 5_000)
            .unwrap()
            .close,
        55.0
    );
    // At most `max` newest older bars are stored and the span starts at the oldest kept bar.
    let limited = btc(Timeframe::MINUTE_5);
    storage.store_older(
        &limited,
        3_000,
        2,
        &[bar(500, 0.5), bar(1_000, 1.0), bar(2_000, 2.0)],
    );
    assert_eq!(
        storage
            .load_older(&limited, 3_000, 2)
            .map(|bars| bars.iter().map(|bar| bar.open_time).collect::<Vec<_>>()),
        Some(vec![1_000, 2_000])
    );
    assert!(storage.load_older(&limited, 3_000, 10).is_none());
}

#[test]
fn older_pages_survive_the_newest_window_trim() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::MINUTE_1);
    let bars: Vec<Kline> = (0..MAX_BARS as i64 + 5)
        .map(|index| bar(index * 60_000, index as f64))
        .collect();
    storage.store_bars(&key, &bars);
    let old: Vec<Kline> = (0..4)
        .map(|index| bar(index * 60_000, 900.0 + index as f64))
        .collect();
    storage.store_older(&key, 5 * 60_000, 10, &old);
    let mut inside_window = bar(10 * 60_000, 9_999.0);
    inside_window.close = 9_999.0;
    storage.store_older(&key, 11 * 60_000, 10, &[inside_window]);
    assert_eq!(storage.load_older(&key, 5 * 60_000, 10), Some(old.clone()));
    let loaded = storage.load(&key, MAX_BARS);
    assert_eq!(loaded.len(), MAX_BARS);
    assert_eq!(
        loaded
            .iter()
            .find(|bar| bar.open_time == 10 * 60_000)
            .unwrap()
            .close,
        10.0,
        "an older page never overwrites the newest window"
    );
    // More newest-window stores trim the window but leave older pages alone.
    let more: Vec<Kline> = (0..100)
        .map(|index| bar((MAX_BARS as i64 + 100 + index) * 60_000, index as f64))
        .collect();
    storage.store_bars(&key, &more);
    assert_eq!(storage.load(&key, MAX_BARS).len(), MAX_BARS);
    assert_eq!(storage.load_older(&key, 5 * 60_000, 10), Some(old));
}

#[test]
fn prune_allowed_deletes_older_pages_and_reports_the_outcome() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let kept = btc(Timeframe::HOUR_1);
    let removed = btc(Timeframe::MINUTE_5);
    for key in [&kept, &removed] {
        storage.store_bars(key, &[bar(100_000, 1.0)]);
        storage.store_older(key, 50_000, 10, &[bar(0, 2.0), bar(10_000, 3.0)]);
    }
    assert!(storage.load_older(&kept, 50_000, 10).is_some());
    assert!(storage.load_older(&removed, 50_000, 10).is_some());
    let allowed = AllowedSeries::new([kept.asset_key()], [Timeframe::HOUR_1.label().to_owned()]);
    let outcome = storage.prune_allowed(&allowed);
    assert_eq!(
        outcome,
        PruneOutcome {
            removed_any: true,
            removed_series: 1,
            remaining_series: 1,
        }
    );
    assert_eq!(
        storage.load_older(&kept, 50_000, 10).map(|bars| bars.len()),
        Some(2)
    );
    assert!(storage.load_older(&removed, 50_000, 10).is_none());
    assert!(storage.load(&removed, MAX_BARS).is_empty());
    let older_rows: i64 = storage
        .with_connection(false, |connection| {
            connection.query_row("SELECT count(*) FROM older_candle", [], |row| row.get(0))
        })
        .expect("count");
    assert_eq!(older_rows, 2, "only the kept series' older bars remain");
    let spans: i64 = storage
        .with_connection(false, |connection| {
            connection.query_row("SELECT count(*) FROM older_span", [], |row| row.get(0))
        })
        .expect("count");
    assert_eq!(spans, 1);

    let path = storage.path().expect("file").to_path_buf();
    assert!(path.exists());
    let empty = storage.prune_allowed(&AllowedSeries::default());
    assert_eq!(
        empty,
        PruneOutcome {
            removed_any: true,
            removed_series: 1,
            remaining_series: 0,
        }
    );
    assert_eq!(storage.bytes_on_disk(), 0);
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
    assert!(storage.load_older(&kept, 50_000, 10).is_none());
}

#[test]
fn remove_series_deletes_older_pages_and_the_file_on_the_last_series() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let first = btc(Timeframe::HOUR_1);
    let second = btc(Timeframe::MINUTE_5);
    for key in [&first, &second] {
        storage.store_bars(key, &[bar(100_000, 1.0)]);
        storage.store_older(key, 50_000, 10, &[bar(0, 2.0), bar(10_000, 3.0)]);
    }
    let path = storage.path().expect("file").to_path_buf();
    storage.remove_series(&first);
    assert!(storage.load(&first, MAX_BARS).is_empty());
    assert!(storage.load_older(&first, 50_000, 10).is_none());
    assert_eq!(storage.load(&second, MAX_BARS).len(), 1);
    assert_eq!(
        storage
            .load_older(&second, 50_000, 10)
            .map(|bars| bars.len()),
        Some(2)
    );
    assert!(path.exists());

    storage.remove_series(&second);
    assert_eq!(storage.bytes_on_disk(), 0);
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
    assert!(storage.load(&second, MAX_BARS).is_empty());
    assert!(storage.load_older(&second, 50_000, 10).is_none());
    // A fresh older page recreates the file and its series lazily.
    storage.store_older(&second, 20_000, 10, &[bar(0, 4.0), bar(10_000, 5.0)]);
    assert_eq!(
        storage.load_older(&second, 20_000, 10),
        Some(vec![bar(0, 4.0), bar(10_000, 5.0)])
    );
    assert!(storage.load(&second, MAX_BARS).is_empty());
}

fn big_bars(base: i64, count: usize) -> Vec<Kline> {
    (0..count as i64)
        .map(|index| bar(base + index * 60_000, (index % 100) as f64 + 1.0))
        .collect()
}

#[test]
fn pruning_compacts_the_database_and_shrinks_the_wal() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let kept = btc(Timeframe::HOUR_1);
    let removed_tf = btc(Timeframe::MINUTE_5);
    let removed_asset = key_binance("ETHUSDT", Timeframe::HOUR_1);
    let base = 500_000_000;
    let newest = big_bars(base, MAX_BARS);
    let older_base = base - 2_000 * 60_000;
    let older = big_bars(older_base, 2_000);
    for key in [&kept, &removed_tf, &removed_asset] {
        storage.store_bars(key, &newest);
        storage.store_older(key, base, 2_000, &older);
    }
    assert!(
        storage.load_older(&kept, base, 2_000).is_some(),
        "kept older page is stored"
    );
    let path = storage.path().expect("file").to_path_buf();
    let wal = sidecar(&path, "-wal");
    let main_before = fs::metadata(&path).unwrap().len();
    let bytes_before = storage.bytes_on_disk();
    assert!(bytes_before > main_before, "writes live in the WAL");

    let allowed = AllowedSeries::new([kept.asset_key()], [Timeframe::HOUR_1.label().to_owned()]);
    let outcome = storage.prune_allowed(&allowed);
    assert_eq!(
        outcome,
        PruneOutcome {
            removed_any: true,
            removed_series: 2,
            remaining_series: 1,
        }
    );
    let bytes_after = storage.bytes_on_disk();
    let main_after = fs::metadata(&path).unwrap().len();
    let wal_after = fs::metadata(&wal).map_or(0, |metadata| metadata.len());
    assert!(
        bytes_after * 2 < bytes_before,
        "prune left {bytes_after} bytes of {bytes_before}"
    );
    assert!(
        main_after < bytes_before / 2,
        "VACUUM shrank the compacted database to {main_after} of {bytes_before} bytes"
    );
    assert!(
        wal_after <= 64 * 1024,
        "WAL was truncated, {wal_after} bytes"
    );

    assert_eq!(storage.load(&kept, MAX_BARS).len(), MAX_BARS);
    assert_eq!(
        storage
            .load_older(&kept, base, 2_000)
            .map(|bars| bars.len()),
        Some(2_000)
    );
    assert!(storage.load(&removed_tf, MAX_BARS).is_empty());
    assert!(storage.load(&removed_asset, MAX_BARS).is_empty());
    assert!(storage.load_older(&removed_asset, base, 2_000).is_none());

    // Reopening the compacted file keeps its schema stamp, bars and older pages.
    let reopened = ChartCandleCache::at_root(temp.root());
    let version: i64 = reopened
        .with_connection(false, |connection| {
            connection.query_row("PRAGMA user_version", [], |row| row.get(0))
        })
        .expect("version");
    assert_eq!(version, SCHEMA_VERSION);
    assert_eq!(reopened.load(&kept, MAX_BARS).len(), MAX_BARS);
    assert_eq!(
        reopened
            .load_older(&kept, base, 2_000)
            .map(|bars| bars.len()),
        Some(2_000)
    );
    let mode: String = reopened
        .with_connection(false, |connection| {
            connection.query_row("PRAGMA journal_mode", [], |row| row.get(0))
        })
        .expect("journal mode");
    assert_eq!(mode.to_lowercase(), "wal");
    let foreign_keys: i64 = reopened
        .with_connection(false, |connection| {
            connection.query_row("PRAGMA foreign_keys", [], |row| row.get(0))
        })
        .expect("foreign keys");
    assert_eq!(foreign_keys, 1);
}

#[test]
fn pruning_without_removals_leaves_the_file_untouched() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    storage.store_bars(&key, &big_bars(10_000_000, 200));
    storage.store_older(&key, 10_000_000, 100, &big_bars(9_000_000, 100));
    let path = storage.path().expect("file").to_path_buf();
    let wal = sidecar(&path, "-wal");
    let db_before = fs::read(&path).unwrap();
    let wal_before = fs::read(&wal).ok();
    let bytes_before = storage.bytes_on_disk();
    let allowed = AllowedSeries::new([key.asset_key()], [Timeframe::HOUR_1.label().to_owned()]);
    let outcome = storage.prune_allowed(&allowed);
    assert_eq!(
        outcome,
        PruneOutcome {
            removed_any: false,
            removed_series: 0,
            remaining_series: 1,
        }
    );
    assert_eq!(storage.bytes_on_disk(), bytes_before);
    assert_eq!(
        fs::read(&path).unwrap(),
        db_before,
        "nothing was removed, so the database was not compacted or rewritten"
    );
    assert_eq!(
        fs::read(&wal).ok(),
        wal_before,
        "nothing was removed, so the WAL was not rewritten"
    );
}

#[test]
fn pruning_everything_removes_the_file_and_a_later_write_recreates_it() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let key = btc(Timeframe::HOUR_1);
    storage.store_bars(&key, &[bar(100_000, 1.0)]);
    storage.store_older(&key, 50_000, 10, &[bar(0, 2.0)]);
    let path = storage.path().expect("file").to_path_buf();
    let outcome = storage.prune_allowed(&AllowedSeries::default());
    assert_eq!(
        outcome,
        PruneOutcome {
            removed_any: true,
            removed_series: 1,
            remaining_series: 0,
        }
    );
    assert_eq!(storage.bytes_on_disk(), 0);
    assert!(!path.exists());
    assert!(!path.parent().unwrap().exists());
    assert!(storage.load(&key, MAX_BARS).is_empty());
    assert!(storage.load_older(&key, 50_000, 10).is_none());
    storage.store_older(&key, 20_000, 10, &[bar(0, 3.0), bar(10_000, 4.0)]);
    assert!(path.exists());
    assert_eq!(
        storage.load_older(&key, 20_000, 10),
        Some(vec![bar(0, 3.0), bar(10_000, 4.0)])
    );
}

#[test]
fn a_version_one_file_migrates_to_version_two_and_keeps_its_series_and_candles() {
    let temp = TempCache::new();
    let path = cache_file_in(temp.root());
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    {
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE series (
                     id INTEGER PRIMARY KEY,
                     source TEXT NOT NULL,
                     symbol TEXT NOT NULL,
                     session TEXT NOT NULL,
                     length TEXT NOT NULL,
                     updated_at_ms INTEGER NOT NULL,
                     UNIQUE (source, symbol, session, length)
                 );
                 CREATE TABLE candle (
                     series INTEGER NOT NULL REFERENCES series (id) ON DELETE CASCADE,
                     open_time INTEGER NOT NULL,
                     close_time INTEGER NOT NULL,
                     open REAL NOT NULL,
                     high REAL NOT NULL,
                     low REAL NOT NULL,
                     close REAL NOT NULL,
                     volume REAL NOT NULL,
                     PRIMARY KEY (series, open_time)
                 ) WITHOUT ROWID;",
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO series (source, symbol, session, length, updated_at_ms)
                 VALUES ('BINANCE', 'BTCUSDT', 'regular', '1h', 1234)",
                [],
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO candle (series, open_time, close_time, open, high, low, close, volume)
                 VALUES (1, 1000, 60999, 1.5, 2.5, 0.5, 1.5, 10.0)",
                [],
            )
            .unwrap();
        connection.pragma_update(None, "user_version", 1).unwrap();
    }
    let key = btc(Timeframe::HOUR_1);
    let storage = ChartCandleCache::at_root(temp.root());
    assert_eq!(storage.load(&key, MAX_BARS), [bar(1_000, 1.5)]);
    assert!(storage.load_older(&key, 10_000, 10).is_none());
    storage.store_older(&key, 5_000, 10, &[bar(0, 3.0)]);
    assert_eq!(storage.load_older(&key, 5_000, 10), Some(vec![bar(0, 3.0)]));
    let connection = Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let version: i64 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .unwrap();
    assert_eq!(version, 2);
    let tables: i64 = connection
        .query_row(
            "SELECT count(*) FROM sqlite_master
             WHERE type = 'table' AND name IN ('series', 'candle', 'older_candle', 'older_span')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 4);
    let candles: i64 = connection
        .query_row("SELECT count(*) FROM candle", [], |row| row.get(0))
        .unwrap();
    assert_eq!(candles, 1, "the old candle row survived the migration");
    let updated: i64 = connection
        .query_row("SELECT updated_at_ms FROM series WHERE id = 1", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(updated, 1234);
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

#[test]
fn older_short_pages_at_real_timestamps_cover_oldest_to_end_and_merge() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();

    // A short non-empty page proves [oldest, end), not [0, end): a request for more bars than
    // it holds misses, while a request for a full page of its own size hits.
    let short_key = btc(Timeframe::HOUR_1);
    let short = vec![bar(100_000, 1.0), bar(110_000, 2.0), bar(120_000, 3.0)];
    storage.store_older(&short_key, 130_000, 10, &short);
    assert!(storage.load_older(&short_key, 130_000, 10).is_none());
    assert!(storage.load_older(&short_key, 130_000, 20).is_none());
    assert_eq!(
        storage.load_older(&short_key, 130_000, 3),
        Some(short.clone())
    );
    // Only the venue's empty answer proves the start of history from zero.
    storage.store_older(&short_key, 130_000, 10, &[]);
    assert_eq!(
        storage.load_older(&short_key, 130_000, 10),
        Some(short.clone())
    );
    assert_eq!(
        storage.load_older(&short_key, 130_000, 20),
        Some(short.clone())
    );

    // A full page proves [oldest, end): a request for more than it holds misses.
    let full_key = btc(Timeframe::MINUTE_5);
    let full: Vec<Kline> = (0..10)
        .map(|index| bar(100_000 + index * 1_000, index as f64))
        .collect();
    storage.store_older(&full_key, 200_000, 10, &full);
    assert_eq!(
        storage.load_older(&full_key, 200_000, 10),
        Some(full.clone())
    );
    assert!(
        storage.load_older(&full_key, 200_000, 20).is_none(),
        "a full page does not prove the history from zero"
    );

    // Adjacent pages merge their spans oldest..end; an empty answer below them extends the
    // merged coverage to zero.
    let merge_key = btc(Timeframe::DAY_1);
    let upper: Vec<Kline> = (0..5)
        .map(|index| bar(400_000 + index * 1_000, 10.0 + index as f64))
        .collect();
    let lower = vec![bar(100_000, 1.0), bar(350_000, 2.0)];
    storage.store_older(&merge_key, 500_000, 5, &upper);
    assert!(storage.load_older(&merge_key, 500_000, 10).is_none());
    storage.store_older(&merge_key, 400_000, 5, &lower);
    assert!(
        storage.load_older(&merge_key, 500_000, 10).is_none(),
        "short lower page still does not prove the start of history"
    );
    let upper_page = storage
        .load_older(&merge_key, 500_000, 5)
        .expect("the newest full page is proven");
    assert_eq!(upper_page, upper);
    storage.store_older(&merge_key, 100_000, 5, &[]);
    let merged = storage
        .load_older(&merge_key, 500_000, 10)
        .expect("merged coverage from zero");
    let opens: Vec<i64> = merged.iter().map(|bar| bar.open_time).collect();
    assert_eq!(
        opens,
        [
            100_000, 350_000, 400_000, 401_000, 402_000, 403_000, 404_000
        ]
    );
}

fn write_newer_plain_database(path: &Path) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let connection = Connection::open(path).unwrap();
    connection
        .pragma_update(None, "journal_mode", "DELETE")
        .unwrap();
    connection
        .execute("CREATE TABLE future_layout (id INTEGER PRIMARY KEY)", [])
        .unwrap();
    connection
        .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
        .unwrap();
}

#[test]
fn newer_files_survive_every_clear_and_removal_with_their_sidecars() {
    use crate::service::cache::disk::DiskCache;

    #[derive(Clone, Copy, Debug)]
    enum Setup {
        Delete,
        WalWithShm,
        WalWithoutShm,
    }
    for setup in [Setup::Delete, Setup::WalWithShm, Setup::WalWithoutShm] {
        for operation in [
            "clear_all",
            "clear_now",
            "off",
            "prune",
            "remove_series",
            "disk_clear",
        ] {
            let temp = TempCache::new();
            let path = cache_file_in(temp.root());
            match setup {
                Setup::Delete => write_newer_plain_database(&path),
                Setup::WalWithShm => write_newer_wal_database(&path, true),
                Setup::WalWithoutShm => write_newer_wal_database(&path, false),
            }
            let before = snapshot_files(&path);
            assert!(!before.is_empty());
            let key = btc(Timeframe::HOUR_1);
            let allowed =
                AllowedSeries::new([key.asset_key()], [Timeframe::HOUR_1.label().to_owned()]);
            match operation {
                "clear_all" => temp.cache.storage().clear_all(),
                "clear_now" => temp.cache.clear_now(),
                "off" => {
                    apply_enabled_on(&temp.cache, false, allowed.clone());
                    wait_for_background();
                }
                "prune" => {
                    temp.cache.storage().prune_allowed(&allowed);
                }
                "remove_series" => temp.cache.storage().remove_series(&key),
                "disk_clear" => {
                    let _active = use_cache(temp.cache.clone());
                    DiskCache::at(temp.root()).clear(None);
                }
                _ => unreachable!(),
            }
            assert_eq!(
                snapshot_files(&path),
                before,
                "{setup:?} {operation}: a newer file and its sidecars stay untouched"
            );
        }
    }
}

#[test]
fn remove_series_then_prune_compacts_the_file_even_without_pruned_series() {
    let temp = TempCache::new();
    let storage = temp.cache.storage();
    let kept = btc(Timeframe::HOUR_1);
    let removed = btc(Timeframe::MINUTE_5);
    let base = 500_000_000;
    let newest = big_bars(base, MAX_BARS);
    let older = big_bars(base - 2_000 * 60_000, 2_000);
    for key in [&kept, &removed] {
        storage.store_bars(key, &newest);
        storage.store_older(key, base, 2_000, &older);
    }
    let path = storage.path().expect("file").to_path_buf();
    let wal = sidecar(&path, "-wal");
    let bytes_before = storage.bytes_on_disk();
    storage.remove_series(&removed);
    assert!(storage.load(&removed, MAX_BARS).is_empty());
    assert_eq!(storage.load(&kept, MAX_BARS).len(), MAX_BARS);

    let allowed = AllowedSeries::new([kept.asset_key()], [Timeframe::HOUR_1.label().to_owned()]);
    let outcome = storage.prune_allowed(&allowed);
    assert_eq!(
        outcome,
        PruneOutcome {
            removed_any: false,
            removed_series: 0,
            remaining_series: 1,
        }
    );
    let bytes_after = storage.bytes_on_disk();
    let wal_after = fs::metadata(&wal).map_or(0, |metadata| metadata.len());
    assert!(
        bytes_after * 3 < bytes_before * 2,
        "remove_series+prune left {bytes_after} bytes of {bytes_before}"
    );
    assert!(
        wal_after <= 64 * 1024,
        "WAL was truncated, {wal_after} bytes"
    );
    assert_eq!(storage.load(&kept, MAX_BARS).len(), MAX_BARS);
    assert!(
        storage.load_older(&kept, base, 2_000).is_some(),
        "kept older pages survive the compaction"
    );
}
