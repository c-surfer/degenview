//! The forming candle of a chart's market, from BCS's `market-data/ws` socket (`dataType` 1,
//! `timeFrame`). The socket and its parser are W3's: a chart polls the REST candles until then, so
//! `open` answers `None`.

use super::Bcs;
use crate::venue::streams::{CandleSockets, CandleStream};
use degenview_market_core::{DataSource, Listing, Timeframe, VenueSymbol};

const LISTINGS: [Listing; 1] = [Listing::spot(DataSource::Bcs)];

impl CandleStream for Bcs {
    fn listings(&self) -> &'static [Listing] {
        &LISTINGS
    }

    fn partial(&self) -> bool {
        false
    }

    fn open(&self, _: Listing, _: &[VenueSymbol], _: Timeframe) -> Option<CandleSockets> {
        // W3 opens the socket here, one subscription a candle length.
        None
    }
}
