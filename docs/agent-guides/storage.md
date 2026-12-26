# Storage and sync guidance

See [iCloud Sync](../icloud-sync.md) and [Tabs and state](tabs-state.md) for feature details.

- **SQLite.** All user data through `store::Store` with bundled `rusqlite`. Market data kept for good (a
  rationed provider's downloaded history) is not user data and has a file of its own,
  `candle-archive.sqlite` beside the store (`store::candle_archive`, reached by venues through
  `degenview_market::ports::archive`); it is neither synced nor cleared with the caches. It is kept across builds, so its layout is stamped in `PRAGMA user_version` and a newer layout is refused untouched. Settings ▸ Market Data ▸ Tiingo shows its size and deletes Tiingo's candles (`service::archive::delete_history_in_background`), keeping the record of requests. Open interest charts keep their five-minute samples there too. Document tables hold ordered `id/position/payload` JSON rows; `setting` and `window_group` hold keyed values.
- **The user's own data series.** Their descriptions are documents (`data_series`, `data_source`,
  local only); their observations are bulk data in `custom-data.sqlite`
  (`degenview-data-sqlite`, [custom data](../custom-data.md)), versioned by `user_version`.
- **Schema.** `Store::create_schema` is idempotent. No versioned migrations or legacy readers. Never overwrite a collection with empty data if any row fails to decode.
- **Derived state.** Decode entries individually with `Store::setting_entries`. Keep user-entered
  data strict. For an unreadable portfolio mark or stale-day entry, request a rebuild from
  its known start or first transaction. For an unreadable map, mark every portfolio with stored
  points stale from its first transaction. An unreadable entry must trigger work.

- **iCloud classification.** Classify every document table and `setting` key in `sync::record::policy`; unclassified data is local-only. Write via `replace_documents` / `set_setting`, which atomically queue sync uploads; never bypass with raw SQL. See [iCloud Sync](../icloud-sync.md).
- **Transactions.** A write of more than one statement goes through `Store::in_transaction`, never
  a hand-written `BEGIN` or `SAVEPOINT`. It takes the write lock before reading: a transaction that
  reads and only then writes is refused with `database is locked` at once when another process (the
  background alert service) is writing, whatever the busy timeout.
  Whatever decides what the write replaces or removes (a strict read, "is it still empty") is read
  inside the closure; before the lock another connection can still change it
  (`store::other_writer` tests this).
- **A write can wait on the UI thread.** It waits up to the 5 s busy timeout for another writer's
  lock, and holding the `SharedStore` mutex meanwhile stalls every reader of it. The app's own
  writers hold the lock for milliseconds (measured on a 4 MB store on macOS: every snapshot save
  under 7 ms), so the long wait needs a hung process or an outside tool. Where a click must not wait
  at all, `store::deferred` (`set_setting_deferred` / `pending_setting`) applies a setting in memory
  at once and saves it on a thread with its own connection. Only the new tab's animation pause uses
  it so far; a quit while that write waits loses it.
- **Cross-Mac IDs.** Portfolio and paper-trading IDs use per-Mac counters tagged per database (`sync::record::ids`). Engines must mint IDs below `2^24` (`model::ids::LEGACY_LIMIT`). Persist through `save_portfolio_ledger` / `save_paper_trading` or their hosts. `PaperHost` must never fill another Mac's orders until the user takes ownership.
- **Per-frame reads.** Use `store::frame_cache` accessors (`ChangeCached` or `ChangeCachedMap`).
  `ChangeStamp` combines `total_changes` and `PRAGMA data_version` to catch all writers,
  including sync and raw SQL. Reads inside transactions are never cached. A host caches
  higher-layer types (e.g. `net.proxy`) with `Store::change_stamp`; the store stays independent.
  Read the uncached form before editing and writing back.
- **Derived writes.** Only write marks, stale days or rebuilt points for a portfolio still in
  the store. A stale background ledger must never revive one deleted by sync.
  `move_to_new_device` preserves unreadable derived settings.
- **Chart candle cache.** Settings ▸ Storage ▸ *Cache candle data* (`storage.cacheCandles`, local,
  off by default) keeps the candles of Favorites assets (cards excluded, matched by
  `InstrumentId::key()`) on the starred favorite timeframes (`favorite_timeframes()`, pins are not
  favorites) in its own SQLite cache, `chart-candles/candle-cache.sqlite` under `paths::cache_dir()`
  (`store::chart_candle_cache`, WAL, `PRAGMA user_version = 2`, 5,000 newest bars per series plus
  covered older pages outside that window). It never
  writes to `candles/` (MetaTrader's shelf) and is not in `lookups`: `CacheStats::candle_cache`
  counts its database and sidecars, `total_bytes()` includes it, `DiskCache::prune` applies no size
  limit to it, and Clear Cache / switching the setting off clear it (closing the SQLite handle
  first). Only chart initial loads, refreshes and older history pages read and write it, never
  `service::fetch_candles` (alerts, portfolios, overlays, Pine `request.security`); Formula,
  Custom, MetaTrader, line and prediction markets and multi-choice prediction series are
  excluded. On launch and when the switch
  is turned on it is pruned to the current Favorites × favorite timeframes; watchlist edits,
  `WatchlistStore::reload`, `Store::edit_timeframes` and sync changes prune it in the background.
  A prune that removes series compacts the file (`VACUUM`, WAL truncation), or closes the handle
  and deletes the database and `chart-candles/` when no series remain; a prune that removes nothing
  leaves the file untouched. The schema version 2 adds `older_candle` and `older_span` for older
  pages below the 5,000-bar window; a version 1 file migrates in place keeping its series and
  candles. A `user_version` newer than 2 is left untouched and treated as unavailable; a damaged
  file is dropped and rebuilt lazily.
