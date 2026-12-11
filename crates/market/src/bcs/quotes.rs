//! BCS's watchlist prices: `POST /api/v1/quotes` prices up to 100 `(ticker, classCode)` pairs in
//! one snapshot. The REST read is W2's; until then a round prices nothing.

use super::Bcs;
use super::wire;
use crate::error::ProviderError;
use crate::venue::quotes::{Fetched, QuoteRequest, QuoteSource};
use degenview_market_core::exchange::Market;

/// `/api/v1/quotes` takes at most 100 instruments a request.
const BATCH: usize = wire::QUOTES_BATCH;

/// The book as the last round saw it, so a round prices the whole watchlist from one answer (W2).
#[derive(Default)]
pub(crate) struct Quotes {}

impl QuoteSource for Bcs {
    fn batch_size(&self, _: Market) -> usize {
        BATCH
    }

    fn fetch_quotes(&self, _: Market, _: &[QuoteRequest]) -> Result<Fetched, ProviderError> {
        // W2 asks `/api/v1/quotes` and reads its records here.
        Ok(Fetched::default())
    }
}
