//! DEXScreener candles. It publishes none on its free tier, so they come from GeckoTerminal,
//! which indexes the same pools.

use super::DexScreener;
use crate::error::ProviderError;
use crate::venue::candles::{CandleRequest, CandleSource, check_cancel};
use degenview_market_core::Kline;

impl CandleSource for DexScreener {
    fn fetch_candles(&self, request: &CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError> {
        let source = request.symbol.source();
        check_cancel(request.cancel, source)?;
        let result = self.geckoterminal.fetch_candles(request);
        check_cancel(request.cancel, source)?;
        result
    }
}
