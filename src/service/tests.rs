//! The functions of `service` that answer from the app's venues. What each venue can do is written
//! out in `crates/market/src/venue/tests.rs`; these check that what the app lists and asks follows it.

use crate::service::{
    candle_stream_listings, fetch_candles, fetch_klines, for_source, pages_back, streams_candles,
    supports_trending, trending,
};
use DataSource::{
    Alpaca, Bcs, Binance, BingX, Bitget, Bitpanda, Bitstamp, Bitvavo, Bybit, CoinGecko,
    CoinMarketCap, Coinbase, Custom, Deriv, DexScreener, DxFeed, Formula, Gate, Hyperliquid, Ibkr,
    Kalshi, Kraken, KuCoin, MetaTrader, Mexc, Moex, Oanda, Okx, Polymarket, Robinhood, Tiingo,
    TwelveData, Vci, Yahoo,
};
use degenview_market::error::ErrorKind;
use degenview_market::venue::candles::CandleRequest;
use degenview_market::venue::quotes::QuoteRequest;
use degenview_market_core::exchange::Market;
use degenview_market_core::{DataSource, Listing, Timeframe, VenueSymbol};

#[test]
fn only_polymarket_ranks_its_busiest_markets_for_the_app() {
    assert!(supports_trending(Polymarket));
    assert!(!supports_trending(Kalshi));
    assert_eq!(trending(Kalshi, 5).unwrap(), []);
}

#[test]
fn the_service_gives_the_same_answer_to_a_time_range() {
    for source in [CoinGecko, Polymarket, Kalshi, CoinMarketCap] {
        let symbol = VenueSymbol::new(source, "x");
        let error = fetch_candles(&CandleRequest::between(&symbol, Timeframe::HOUR_1, 0, 1, 1))
            .expect_err("no range");
        assert_eq!(error.kind, ErrorKind::NoTimeRange, "{source:?}");
    }
}

#[test]
fn a_cancelled_fetch_is_interrupted_before_and_after_the_cache_answers() {
    use crate::service::cache;
    use degenview_market::venue::candles::{Cancel, Refresh};
    use degenview_market_core::Kline;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let symbol = VenueSymbol::new(Coinbase, "CANCEL-SERVICE");
    let timeframe = Timeframe::HOUR_1;
    let policy = cache::policy(symbol.listing(), timeframe).expect("Coinbase caches candles");

    // Cancelled before anything is read: no answer, no provider request.
    let cancelled = AtomicBool::new(true);
    let check = || cancelled.load(Ordering::Acquire);
    let cancel = Cancel::new(&check);
    let request = CandleRequest::latest(&symbol, timeframe, 10).with_cancel(Some(cancel));
    let error = fetch_candles(&request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert!(cache::age(&symbol, timeframe).is_none());

    // A held series: cancelled once the cache was read, the refresh asks nothing and answers
    // interrupted rather than serving the held bars as current.
    let bars: Vec<Kline> = (0..10)
        .map(|index| Kline {
            open_time: index * 3_600_000,
            close_time: index * 3_600_000 + 3_599_999,
            open: 1.0,
            high: 1.0,
            low: 1.0,
            close: 1.0,
            volume: 0.0,
        })
        .collect();
    cache::fetch(&symbol, timeframe, 10, policy, Refresh::Cached, |_| {
        Ok(bars.clone())
    })
    .expect("held");
    let checks = AtomicUsize::new(0);
    let check = || checks.fetch_add(1, Ordering::AcqRel) >= 1;
    let cancel = Cancel::new(&check);
    let request = CandleRequest::latest(&symbol, timeframe, 10).with_cancel(Some(cancel));
    let error = fetch_candles(&request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert!(checks.load(Ordering::Acquire) >= 2);
}

#[test]
fn a_listing_streams_its_candles_only_where_its_venue_follows_that_market() {
    for listing in candle_stream_listings() {
        assert!(streams_candles(listing), "{listing:?}");
    }
    assert!(!streams_candles(Listing::new(Okx, Market::Perpetual)));
    assert!(!streams_candles(Listing::spot(Alpaca)));
}

#[test]
fn older_candles_can_be_had_where_they_could_when_the_sources_were_listed_by_hand() {
    // The hand list: every exchange and Tiingo's archive, Kraken once (it holds 720 candles), and GeckoTerminal's
    // pools while a page of the base candles is short of its 180 days (from 1m up to the 8h
    // folded from 4h; no seconds, and 12h and longer are first-fetch cap); no line chart. The
    // user's own series page back through what is kept of them.
    // MOEX's ISS serves ranges and its history outlasts any page, so it pages back wherever it
    // serves a length at all; its lack of second bars is `serves`'s to say, and no chart is drawn
    // at those. BCS serves the same exchange and pages back the same way.
    let exchanges = [
        Binance,
        Coinbase,
        Okx,
        Kraken,
        Bybit,
        Bitget,
        KuCoin,
        BingX,
        Gate,
        Mexc,
        Bitvavo,
        Bitstamp,
        Bitpanda,
        Robinhood,
        Hyperliquid,
        Alpaca,
        Yahoo,
        Ibkr,
        Moex,
        Bcs,
        Oanda,
        Tiingo,
        TwelveData,
        // As far back as dxFeed keeps candles of the length.
        DxFeed,
        Vci,
        // A year of days, and as far back as it keeps the finer ones.
        Deriv,
        // As far back as the terminal keeps.
        MetaTrader,
        // As far back as its legs go.
        Formula,
        Custom,
    ];
    let pools = [
        Timeframe::MINUTE_1,
        Timeframe::MINUTE_2,
        Timeframe::MINUTE_3,
        Timeframe::MINUTE_5,
        Timeframe::MINUTE_10,
        Timeframe::MINUTE_15,
        Timeframe::MINUTE_30,
        Timeframe::HOUR_1,
        Timeframe::HOUR_2,
        Timeframe::HOUR_3,
        Timeframe::HOUR_4,
        Timeframe::HOUR_6,
        Timeframe::HOUR_8,
    ];
    for source in DataSource::ALL {
        for timeframe in Timeframe::PRESETS {
            let expected = match source {
                source if exchanges.contains(&source) => true,
                DexScreener => pools.contains(&timeframe),
                _ => false,
            };
            assert_eq!(
                pages_back(source, timeframe),
                expected,
                "{source:?} {timeframe}"
            );
        }
    }
}

/// Live BCS Trade API: a saved refresh token (or `DEGENVIEW_BCS_REFRESH_TOKEN`) must bring real
/// MOEX data through the app's own stack. Run with
/// `cargo test -p degenview --lib bcs_live_market_data -- --ignored`.
#[test]
#[ignore = "live BCS Trade API; needs DEGENVIEW_BCS_REFRESH_TOKEN or a saved token"]
fn bcs_live_market_data() {
    let access = crate::service::keychain::bcs_tokens::access_token().expect("refresh exchange");
    assert!(!access.is_empty());
    crate::service::bcs_test_connection().expect("connection test");

    for (symbol, timeframe) in [
        ("SBER", Timeframe::MINUTE_1),
        ("SBER", Timeframe::HOUR_1),
        ("SRZ6", Timeframe::HOUR_1),
    ] {
        let candles = fetch_klines(Bcs, symbol, timeframe, 20).expect(symbol);
        assert!(!candles.is_empty(), "{symbol} {timeframe:?}");
        assert!(
            candles
                .windows(2)
                .all(|pair| pair[0].open_time < pair[1].open_time),
            "{symbol} {timeframe:?} is oldest first"
        );
        assert!(candles.last().unwrap().close > 0.0, "{symbol}");
    }

    let requests = [
        QuoteRequest {
            symbol: VenueSymbol::new(Bcs, "SBER"),
            chain: None,
        },
        QuoteRequest {
            symbol: VenueSymbol::new(Bcs, "SRZ6"),
            chain: None,
        },
    ];
    let answer = for_source(Bcs)
        .quotes()
        .expect("BCS quotes")
        .fetch_quotes(Market::Spot, &requests)
        .expect("quote round");
    assert_eq!(
        answer.outcome.quotes.len(),
        2,
        "{:?}",
        answer.outcome.failed
    );
    assert!(
        answer
            .outcome
            .quotes
            .values()
            .all(|quote| quote.price > 0.0)
    );
}

#[test]
fn a_cancelled_choice_fetch_makes_no_requests_and_keeps_nothing() {
    use crate::service::CHOICE_FETCH_PARALLELISM;
    use crate::service::cache;
    use degenview_market::venue::candles::Cancel;
    use degenview_market_core::{Kline, PmSeries};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    let bar = Kline {
        open_time: 60_000,
        close_time: 119_999,
        open: 1.0,
        high: 1.0,
        low: 1.0,
        close: 1.0,
        volume: 0.0,
    };
    let choice = |token: &str| PmSeries {
        token_id: token.to_owned(),
        label: token.to_owned(),
    };

    // Cancelled before start: no choice is fetched at all.
    let choices = [choice("a"), choice("b")];
    let cancelled = AtomicBool::new(true);
    let check = || cancelled.load(Ordering::Acquire);
    let cancel = Cancel::new(&check);
    let calls = AtomicUsize::new(0);
    let error = crate::service::fetch_choices_with(Coinbase, &choices, Some(cancel), |_, _| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(vec![bar.clone()])
    })
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert_eq!(calls.load(Ordering::SeqCst), 0);

    // Cancelled after a choice answered: its answer is interrupted and not returned.
    let cancelled = AtomicBool::new(false);
    let check = || cancelled.load(Ordering::Acquire);
    let cancel = Cancel::new(&check);
    let calls = AtomicUsize::new(0);
    let error =
        crate::service::fetch_choices_with(Coinbase, &choices[..1], Some(cancel), |_, cancel| {
            assert!(cancel.is_some());
            calls.fetch_add(1, Ordering::SeqCst);
            cancelled.store(true, Ordering::Release);
            Ok(vec![bar.clone()])
        })
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Cancelled during the first batch of six: the seventh choice in the next batch never runs.
    let choices: Vec<PmSeries> = (0..7).map(|index| choice(&format!("c{index}"))).collect();
    let cancelled = AtomicBool::new(false);
    let check = || cancelled.load(Ordering::Acquire);
    let cancel = Cancel::new(&check);
    let calls = AtomicUsize::new(0);
    let error = crate::service::fetch_choices_with(Coinbase, &choices, Some(cancel), |_, _| {
        if calls.fetch_add(1, Ordering::SeqCst) + 1 == CHOICE_FETCH_PARALLELISM {
            cancelled.store(true, Ordering::Release);
        }
        Ok(vec![bar.clone()])
    })
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert_eq!(
        calls.load(Ordering::SeqCst),
        CHOICE_FETCH_PARALLELISM,
        "the next batch of choices is never asked for"
    );

    // A cancelled multi-choice fetch does not even touch the shared cache in front of a venue.
    let cancelled = AtomicBool::new(true);
    let check = || cancelled.load(Ordering::Acquire);
    let cancel = Cancel::new(&check);
    let symbol = VenueSymbol::new(Coinbase, "CANCEL-CHOICE-CACHE");
    let timeframe = Timeframe::HOUR_1;
    assert!(
        cache::policy(symbol.listing(), timeframe).is_some(),
        "Coinbase caches candles"
    );
    let error = crate::service::fetch_choices_until(
        Coinbase,
        &[choice("CANCEL-CHOICE-CACHE")],
        timeframe,
        10,
        Some(cancel),
    )
    .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert!(cache::age(&symbol, timeframe).is_none());
}
