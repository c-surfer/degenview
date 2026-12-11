//! BCS's candles: `GET /api/v1/candles-chart` takes `classCode`, `ticker`, `startDate`, `endDate`
//! and `timeFrame` (`M1` … `MN`) and answers at most 1,440 bars. The REST read is W2's; a chart
//! asks for its native lengths through the planner either way, so an interval BCS cannot make is
//! refused before any request.

use super::Bcs;
use crate::candles::plan;
use crate::error::{ErrorKind, ProviderError};
use crate::venue::candles::{CandleRequest, CandleSource};
use degenview_market_core::{DataSource, Kline};

/// `/candles-chart` documents 1,440 bars a request, but a third-party SDK reports the effective
/// limit as 1,000 since 2026-03-02. A thousand is safe either way, and the history is capped at
/// [`wire::MAX_BARS`] anyway.
const REQUEST_REACH: usize = 1_000;

impl CandleSource for Bcs {
    fn fetch_candles(&self, request: &CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError> {
        // A length BCS cannot fold to is refused here, before a token is read or a request made.
        plan(DataSource::Bcs, request.timeframe)?;
        // W2 asks `/candles-chart` and folds the answer here.
        Err(ProviderError::new(DataSource::Bcs, ErrorKind::NoData))
    }

    fn request_reach(&self) -> Option<usize> {
        Some(REQUEST_REACH)
    }
}
