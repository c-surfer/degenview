//! Watchlist prices from BCS's `market-data/ws` socket (`dataType` 3, quotes), one connection for
//! the whole watchlist (100 instruments a connection). The frames and the ticks they carry are
//! W3's; until then no message is a price, and the watchlist polls the REST quotes.

use super::Bcs;
use super::wire;
use crate::venue::socket::Session;
use crate::venue::streams::{QuoteStream, StreamTick, TickParser};
use degenview_market_core::VenueSymbol;
use degenview_market_core::exchange::Market;
use serde_json::json;

impl QuoteStream for Bcs {
    fn carries(&self, market: Market) -> bool {
        market == Market::Spot
    }

    fn open(&self, products: &[VenueSymbol]) -> (Session, TickParser) {
        let instruments: Vec<_> = products
            .iter()
            .map(|product| {
                json!({
                    "ticker": product.as_str(),
                    "classCode": self.class_code(product.as_str()),
                })
            })
            .collect();
        // `dataType` 3 is a quote, `subscribeType` 0 a subscription; the ack is `Quotes`-less.
        let subscribe = json!({
            "subscribeType": 0,
            "dataType": 3,
            "instruments": instruments,
        })
        .to_string();
        let token = self.token().ok();
        (wire::session(token.as_deref(), vec![subscribe]), parse_tick)
    }
}

/// W3 reads `Quotes` frames here; a message that is no quote is no tick.
fn parse_tick(_text: &str) -> Vec<StreamTick> {
    Vec::new()
}
