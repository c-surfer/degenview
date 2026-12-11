//! The markets picked before, kept in the store so they can be picked again without searching.

use crate::service::keychain::api_keys;
use degenview_market::venue::search::SearchResult;
use degenview_market_core::market::asset_name::AssetNames;
use degenview_market_core::{DataSource, InstrumentId};
use serde::{Deserialize, Serialize};

/// Markets remembered as recent: the pickers and the new-tab page both list them, and both scroll.
pub(crate) const RECENT_LIMIT: usize = 24;

const RECENT_KEY: &str = "addTicker.recentMarkets";

/// A market picked before, kept so it can be picked again without searching. The price is
/// dropped, since it would be stale.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RecentMarket {
    pub symbol: String,
    pub full_symbol: String,
    pub source: DataSource,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quote: Option<String>,
    #[serde(default)]
    pub names: AssetNames,
    /// An exchange-traded fund, which the ETFs tab lists and the Stocks tab does not.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub etf: bool,
}

/// The markets picked before, newest first (shared with an empty tab's shortcuts). A market the
/// Russian exchange lists under two feeds is listed once.
pub fn load_recents(store: &crate::store::Store) -> Vec<RecentMarket> {
    let mut recents: Vec<RecentMarket> = store
        .setting::<Vec<RecentMarket>>(RECENT_KEY)
        .unwrap_or_default();
    // A store written before BCS's token was saved, or after it was removed, may hold one market
    // under both names; it opens as one. What a frame knows, without a Keychain read.
    drop_duplicates(&mut recents, api_keys::ru_source_looked_up());
    recents
}

pub fn store_recents(store: &crate::store::Store, recents: &[RecentMarket]) {
    let _ = if recents.is_empty() {
        store.remove_setting(RECENT_KEY)
    } else {
        store.set_setting(RECENT_KEY, &recents)
    };
}

/// Puts `result` first in `recents`, the one place both sheets record a pick. Prediction markets
/// and CoinMarketCap indices are not kept; returns whether the list changed.
pub(crate) fn record_recent(recents: &mut Vec<RecentMarket>, result: &SearchResult) -> bool {
    if result.source.is_prediction_market() || result.source == DataSource::CoinMarketCap {
        return false;
    }
    recents.retain(|recent| {
        // Nor is the same market left under the other Russian feed's name: MOEX's and BCS's rows
        // of one ticker are one market, and both sheets list one row per market.
        (recent.source != result.source || recent.full_symbol != result.full_symbol)
            && !on_the_other_russian_feed(recent, result)
    });
    recents.insert(
        0,
        RecentMarket {
            symbol: result.symbol.clone(),
            full_symbol: result.full_symbol.clone(),
            source: result.source,
            base: result.base.clone(),
            quote: result.quote.clone(),
            names: (*result.names).clone(),
            etf: result.etf,
        },
    );
    recents.truncate(RECENT_LIMIT);
    true
}

/// Whether `recent` is the market `result` on the other Russian feed. MOEX and BCS list the same
/// tickers, so `MOEX:SBER` and `BCS:SBER` are one market; a FORTS code keeps its case and only a
/// spelling the other feed also writes names the same contract.
fn on_the_other_russian_feed(recent: &RecentMarket, result: &SearchResult) -> bool {
    let russian = |source| matches!(source, DataSource::Moex | DataSource::Bcs);
    recent.source != result.source
        && russian(recent.source)
        && russian(result.source)
        && InstrumentId::new(result.source, recent.full_symbol.as_str()).canonical_symbol()
            == result.full_symbol
}

/// Drops an entry another one already names: the key is the market it opens as today, so MOEX's
/// row and BCS's row of one ticker are one key, and the feed in use is the row kept.
fn drop_duplicates(recents: &mut Vec<RecentMarket>, russian: DataSource) {
    let mut keys: Vec<(DataSource, String)> = Vec::new();
    let mut unique: Vec<RecentMarket> = Vec::with_capacity(recents.len());
    for recent in recents.drain(..) {
        let opened = recent.result_with(russian);
        let key = match opened.source {
            DataSource::Moex | DataSource::Bcs => (
                russian,
                InstrumentId::new(russian, opened.full_symbol.as_str()).canonical_symbol(),
            ),
            source => (source, opened.full_symbol.clone()),
        };
        match keys.iter().position(|held| *held == key) {
            Some(at) if recent.source == russian && unique[at].source != russian => {
                unique[at] = recent;
            }
            Some(_) => {}
            None => {
                keys.push(key);
                unique.push(recent);
            }
        }
    }
    *recents = unique;
}

/// The source a recent market opens as today, given the Russian feed in use: a MOEX market is
/// BCS's once its token is saved, since the same ticker is published in real time there and an old
/// recent would otherwise keep the fifteen-minute ISS feed. An index stays MOEX's: BCS lists none.
fn open_as(source: DataSource, symbol: &str, russian: DataSource) -> DataSource {
    if source == DataSource::Moex && russian == DataSource::Bcs && !source.is_index(symbol) {
        DataSource::Bcs
    } else {
        source
    }
}

impl RecentMarket {
    pub fn result(&self) -> SearchResult {
        self.result_with(api_keys::ru_source_looked_up())
    }

    /// [`Self::result`] for a caller that already knows which Russian feed is in use.
    fn result_with(&self, russian: DataSource) -> SearchResult {
        let source = open_as(self.source, &self.full_symbol, russian);
        SearchResult {
            symbol: self.symbol.clone(),
            full_symbol: if source == self.source {
                self.full_symbol.clone()
            } else {
                InstrumentId::new(source, self.full_symbol.as_str()).canonical_symbol()
            },
            source,
            price: None,
            event: None,
            base: self.base.clone(),
            quote: self.quote.clone(),
            names: Box::new(self.names.clone()),
            etf: self.etf,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recent(source: DataSource, symbol: &str) -> RecentMarket {
        RecentMarket {
            symbol: symbol.to_owned(),
            full_symbol: symbol.to_owned(),
            source,
            base: None,
            quote: None,
            names: AssetNames::default(),
            etf: false,
        }
    }

    #[test]
    fn a_moex_recent_opens_as_bcs_once_its_token_is_saved() {
        let sber = recent(DataSource::Moex, "SBER");
        let opened = sber.result_with(DataSource::Bcs);
        assert_eq!(opened.source, DataSource::Bcs);
        assert_eq!(opened.full_symbol, "SBER");
        // The spelling is the grammar's: a ticker is filed in capitals, a FORTS code keeps its case.
        assert_eq!(
            recent(DataSource::Moex, "sber")
                .result_with(DataSource::Bcs)
                .full_symbol,
            "SBER"
        );
        assert_eq!(
            recent(DataSource::Moex, "SiZ6")
                .result_with(DataSource::Bcs)
                .full_symbol,
            "SiZ6"
        );
        // Without the token, and for an index MOEX alone lists, nothing changes.
        assert_eq!(sber.result_with(DataSource::Moex).source, DataSource::Moex);
        let imoex = recent(DataSource::Moex, "IMOEX");
        assert_eq!(
            imoex.result_with(DataSource::Bcs).source,
            DataSource::Moex,
            "BCS lists no index"
        );
        // A BCS row is not turned into a MOEX one.
        assert_eq!(
            recent(DataSource::Bcs, "SBER")
                .result_with(DataSource::Moex)
                .source,
            DataSource::Bcs
        );
    }

    #[test]
    fn one_market_is_one_recent_however_each_feed_writes_it() {
        let mut recents = vec![
            recent(DataSource::Moex, "SBER"),
            recent(DataSource::Bcs, "SBER"),
            recent(DataSource::Binance, "SBER"),
        ];
        drop_duplicates(&mut recents, DataSource::Bcs);
        assert_eq!(
            recents
                .iter()
                .map(|recent| recent.source)
                .collect::<Vec<_>>(),
            [DataSource::Bcs, DataSource::Binance],
            "the feed in use is the row kept"
        );
        // A BCS contract typed in another case is the same market: `SiZ6` is how the venue lists it.
        let mut contracts = vec![
            recent(DataSource::Bcs, "SIZ6"),
            recent(DataSource::Bcs, "SiZ6"),
        ];
        drop_duplicates(&mut contracts, DataSource::Bcs);
        assert_eq!(contracts.len(), 1);
        // Recording one drops the same market under the other feed's name.
        let mut recents = vec![
            recent(DataSource::Moex, "SBER"),
            recent(DataSource::Yahoo, "AAPL"),
        ];
        let recorded = recent(DataSource::Bcs, "SBER").result_with(DataSource::Bcs);
        assert!(record_recent(&mut recents, &recorded));
        assert_eq!(
            recents
                .iter()
                .map(|recent| (recent.source, recent.full_symbol.as_str()))
                .collect::<Vec<_>>(),
            [(DataSource::Bcs, "SBER"), (DataSource::Yahoo, "AAPL")]
        );
    }
}
