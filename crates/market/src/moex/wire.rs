//! What ISS (MOEX's public data gateway) answers in, whatever the request: every answer is an
//! object of tables, `{"<name>": {"columns": [...], "data": [[...], ...]}}`, with the columns in
//! whatever order ISS felt like (candles are `open, close, high, low, …`, not OHLC), and the times
//! are naive Moscow time.
//!
//! ISS knows nothing of a SECID, a board, an engine or a market it does not list: it answers
//! `HTTP 200` with an empty `data` array. So a status says almost nothing, and the tables of
//! statuses below are kept for the failures it does give (a 403 from a host it refuses), while an
//! unknown market shows as an empty answer.

use super::Moex;
use crate::error::{ErrorKind, ProviderError, Statuses};
use crate::ports::http::Request;
use degenview_market_core::DataSource;
use degenview_market_core::calendar::{civil_from_days, parse_timestamp};
use serde_json::Value;

/// ISS's gateway, before the engine and market a request names.
pub(crate) const ISS: &str = "https://iss.moex.com/iss";

/// Moscow is UTC+3 all year, no daylight saving since 2014.
pub(crate) const MSK_OFFSET_MS: i64 = 3 * 3_600_000;

/// A request that names a market (candles): a 400 or a 404 is the one status a gateway may give
/// for a path it does not know, though in practice an unknown SECID or board is a 200 with no rows.
/// A 403 is a host or region refusing.
pub(crate) const MARKET_STATUSES: Statuses = &[
    (400, ErrorKind::UnknownSymbol),
    (404, ErrorKind::UnknownSymbol),
    (403, ErrorKind::Blocked),
];

/// A request that names no market (a board's list, its whole market data): a 403 is a refusal,
/// and a 400 says nothing about any symbol.
pub(crate) const LIST_STATUSES: Statuses = &[(403, ErrorKind::Blocked)];

impl Moex {
    /// One GET of ISS whose statuses mean what `statuses` says.
    pub(super) fn get(&self, url: &str, statuses: Statuses) -> Result<String, ProviderError> {
        self.http
            .fetch(DataSource::Moex, &Request::get(url).statuses(statuses))
    }
}

/// One table of an ISS answer: its column names and its rows, addressed by column name.
///
/// ISS is read by name because the columns are not in a documented order (a candle is
/// `open, close, high, low`, and boards disagree on the rest), and a name that is missing is
/// `None` rather than a shifted field.
pub(crate) struct Rows {
    columns: Vec<String>,
    data: Vec<Value>,
}

impl Rows {
    /// The table's rows, each an array of values in column order.
    pub(crate) fn rows(&self) -> impl Iterator<Item = &Value> {
        self.data.iter()
    }

    /// The value a row holds under `column`, if the table has that column at all.
    pub(crate) fn value<'a>(&self, row: &'a Value, column: &str) -> Option<&'a Value> {
        row.get(self.column(column)?)
    }

    /// `column` of a row as text, when it is text and not `null`.
    pub(crate) fn text<'a>(&self, row: &'a Value, column: &str) -> Option<&'a str> {
        self.value(row, column).and_then(Value::as_str)
    }

    /// `column` of a row as a number, whether ISS wrote it as a number or as text.
    pub(crate) fn number(&self, row: &Value, column: &str) -> Option<f64> {
        crate::venue::ticker::number(self.value(row, column))
    }

    fn column(&self, name: &str) -> Option<usize> {
        self.columns.iter().position(|column| column == name)
    }
}

/// The `name` table of an ISS answer, its columns and rows taken out of the parsed document.
pub(crate) fn table(body: &str, name: &str) -> Result<Rows, ProviderError> {
    let mut value: Value = serde_json::from_str(body)
        .map_err(|error| ProviderError::malformed(DataSource::Moex, error))?;
    let table = value
        .get_mut(name)
        .ok_or_else(|| ProviderError::malformed(DataSource::Moex, format!("no {name} table")))?;
    let columns = match table.get_mut("columns") {
        Some(Value::Array(columns)) => std::mem::take(columns),
        _ => {
            return Err(ProviderError::malformed(
                DataSource::Moex,
                format!("no columns in {name}"),
            ));
        }
    };
    let data = match table.get_mut("data") {
        Some(Value::Array(data)) => std::mem::take(data),
        _ => {
            return Err(ProviderError::malformed(
                DataSource::Moex,
                format!("no data in {name}"),
            ));
        }
    };
    let columns = columns
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_owned)
        .collect();
    Ok(Rows { columns, data })
}

/// The instant an ISS `YYYY-MM-DD HH:MM:SS` Moscow stamp names, in epoch milliseconds (UTC).
pub(crate) fn parse_msk(text: &str) -> Option<i64> {
    parse_timestamp(text).map(|msk| msk - MSK_OFFSET_MS)
}

/// `epoch_ms` as ISS writes a `till` cursor: `YYYY-MM-DD HH:MM:SS` in Moscow time, whole seconds.
pub(crate) fn msk_text(epoch_ms: i64) -> String {
    let seconds = (epoch_ms + MSK_OFFSET_MS).div_euclid(1_000);
    let (year, month, day) = civil_from_days(seconds.div_euclid(86_400));
    let clock = seconds.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        clock / 3_600,
        clock % 3_600 / 60,
        clock % 60
    )
}
