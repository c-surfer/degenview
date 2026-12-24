//! Price-alert domain: conditions, rules, trigger events, runtime health and the
//! snapshot a store persists. Pure data — evaluation lives in `alert::engine`, saving in
//! the store. Prices are `f64` (the Swift app used `Decimal`); crossings compare the
//! quote's own digits, so rounding at the display edge never moves a trigger.

pub mod draft;
pub mod engine;
pub mod feed;
pub mod line;
pub mod message;
pub mod notification;
pub mod pine;
pub mod price_line;
pub mod unit;

pub use price_line::{PriceLine, PriceLineKind};
pub use unit::{FxRates, PriceUnit};

use crate::model::watchlist::new_id;
use degenview_market_core::exchange::Market;
use degenview_market_core::market::quote::OwnReading;
use degenview_market_core::{DataSource, InstrumentId};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

pub type AlertId = u64;

// MARK: Rules

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertFrequency {
    #[default]
    Once,
    EveryTime,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertState {
    #[default]
    Active,
    Paused,
    Triggered,
    Unsupported,
}

/// The sound an alert plays when it fires. Each name is also the message a person reads, so the
/// choice follows the app's language.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertSound {
    #[default]
    Chime,
    Bell,
    Tick,
}

impl AlertSound {
    pub const ALL: [Self; 3] = [Self::Chime, Self::Bell, Self::Tick];

    pub fn label(self) -> &'static str {
        match self {
            Self::Chime => crate::i18n::tr!("Chime"),
            Self::Bell => crate::i18n::tr!("Bell"),
            Self::Tick => crate::i18n::tr!("Tick"),
        }
    }
}

/// How many times an alert's sound is played, one after another.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertSoundRepeat {
    #[default]
    Once,
    Twice,
    ThreeTimes,
    FiveTimes,
}

impl AlertSoundRepeat {
    pub const ALL: [Self; 4] = [Self::Once, Self::Twice, Self::ThreeTimes, Self::FiveTimes];

    /// The play count this choice asks for.
    pub fn count(self) -> u8 {
        match self {
            Self::Once => 1,
            Self::Twice => 2,
            Self::ThreeTimes => 3,
            Self::FiveTimes => 5,
        }
    }

    /// "1 time", "2 times": a counted message, so each language gets its own plural forms.
    pub fn label(self) -> String {
        crate::i18n::tr_n!(self.count(), "{count} time", "{count} times")
    }
}

/// The sound an alert plays when it fires: which one and how often. An alert holds one as
/// `Some`, or none to stay silent, so "on" and "what it plays" never disagree.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AlertSoundChoice {
    pub sound: AlertSound,
    pub repeat: AlertSoundRepeat,
}

/// Which way through its level an alert fires: up through it, down through it, or either.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Way {
    Up,
    Down,
    Both,
}

/// What an alert watches for. `RisesBy`/`FallsBy` carry the reference price and the
/// target derived from it when the alert was made, so only `target` is evaluated.
#[derive(Clone, Debug, PartialEq)]
pub enum AlertCondition {
    CrossesAbove {
        target: f64,
    },
    CrossesBelow {
        target: f64,
    },
    /// Crosses `target` in either direction: up through it or down through it.
    Crosses {
        target: f64,
    },
    /// Crosses the sloped price line `line` in the market's own quote currency (at the quote's
    /// time), in the direction `way`. The line's geometry is stored whole so a background agent
    /// evaluates it without the chart or the drawing.
    CrossesLine {
        line: PriceLine,
        way: Way,
    },
    RisesBy {
        percent: f64,
        reference: f64,
        target: f64,
    },
    FallsBy {
        percent: f64,
        reference: f64,
        target: f64,
    },
    /// A condition written by a newer version. Every field it came with is kept in `rest`, so the
    /// row survives a round trip whole: an older build that saves the alert again, or syncs it
    /// back to the Mac that wrote it, must not strip the level from it.
    Unsupported {
        tag: String,
        rest: serde_json::Map<String, serde_json::Value>,
    },
}

impl AlertCondition {
    /// A condition this build does not know, with nothing but its tag.
    #[cfg(test)]
    pub fn unsupported(tag: impl Into<String>) -> Self {
        Self::Unsupported {
            tag: tag.into(),
            rest: serde_json::Map::new(),
        }
    }

    pub fn rises_by(percent: f64, reference: f64) -> Self {
        Self::RisesBy {
            percent,
            reference,
            target: moved(reference, percent),
        }
    }

    pub fn falls_by(percent: f64, reference: f64) -> Self {
        Self::FallsBy {
            percent,
            reference,
            target: moved(reference, -percent),
        }
    }

    pub fn target(&self) -> Option<f64> {
        match self {
            Self::CrossesAbove { target }
            | Self::CrossesBelow { target }
            | Self::Crosses { target }
            | Self::RisesBy { target, .. }
            | Self::FallsBy { target, .. } => Some(*target),
            // A line has no fixed level; its level is a function of the quote's time.
            Self::CrossesLine { .. } | Self::Unsupported { .. } => None,
        }
    }

    /// The line and the way through it, when this condition watches a price line.
    pub fn line(&self) -> Option<(&PriceLine, Way)> {
        match self {
            Self::CrossesLine { line, way } => Some((line, *way)),
            _ => None,
        }
    }

    /// Whether this condition watches a sloped price line rather than a fixed level.
    pub fn is_line(&self) -> bool {
        self.line().is_some()
    }

    /// The way through its level this condition fires; `None` for one this build does not know.
    pub fn way(&self) -> Option<Way> {
        match self {
            Self::CrossesAbove { .. } | Self::RisesBy { .. } => Some(Way::Up),
            Self::CrossesBelow { .. } | Self::FallsBy { .. } => Some(Way::Down),
            Self::Crosses { .. } => Some(Way::Both),
            Self::CrossesLine { way, .. } => Some(*way),
            Self::Unsupported { .. } => None,
        }
    }

    /// Whether `current` went through the target from `previous`, in the way this condition
    /// watches. Standing exactly on the level counts as reached, so touching it fires. A price
    /// line has no fixed target and cannot be judged without the quote's time; see
    /// [`Self::crossed_at`].
    pub fn crossed(&self, previous: f64, current: f64) -> bool {
        let (Some(target), Some(way)) = (self.target(), self.way()) else {
            return false;
        };
        crossing(way, target, previous, target, current)
    }

    /// [`Self::crossed`] at the quotes' own times, for a condition whose level moves: a price
    /// line is evaluated at `previous_at_ms` and `current_at_ms` and scaled by `unit_rate` (how
    /// many of the alert's units one unit of the market's quote is). A fixed condition ignores
    /// the times and scale, so old conditions behave exactly as before.
    pub fn crossed_at(
        &self,
        previous: f64,
        previous_at_ms: i64,
        current: f64,
        current_at_ms: i64,
        unit_rate: f64,
    ) -> bool {
        let Self::CrossesLine { line, way } = self else {
            return self.crossed(previous, current);
        };
        if !valid_rate(unit_rate) {
            return false;
        }
        let (Some(before), Some(after)) = (
            scaled(line.value_at(previous_at_ms), unit_rate),
            scaled(line.value_at(current_at_ms), unit_rate),
        ) else {
            return false;
        };
        crossing(*way, before, previous, after, current)
    }

    /// Whether a price standing at `price` is on the side of `target` the alert has yet
    /// to cross from, i.e. the alert is armed. An alert that watches both ways has no such side:
    /// it is ready whatever the price. A price line needs the quote's time; see
    /// [`Self::is_armed_at_time`].
    pub fn is_armed_at(&self, price: f64) -> Option<bool> {
        let target = self.target()?;
        Some(armed_way(self.way()?, price, target))
    }

    /// [`Self::is_armed_at`] for a quote at `time_ms`, with a price line evaluated there and
    /// scaled by `unit_rate`. `None` where the line is undefined at that time or the rate is
    /// unusable.
    pub fn is_armed_at_time(&self, price: f64, time_ms: i64, unit_rate: f64) -> Option<bool> {
        let Self::CrossesLine { line, way } = self else {
            return self.is_armed_at(price);
        };
        if !valid_rate(unit_rate) {
            return None;
        }
        let target = scaled(line.value_at(time_ms), unit_rate)?;
        Some(armed_way(*way, price, target))
    }

    /// The condition's level at `time_ms` in the alert's unit: the fixed target, or the price
    /// line at that time scaled by `unit_rate`.
    pub fn level_at(&self, time_ms: i64, unit_rate: f64) -> Option<f64> {
        let Self::CrossesLine { line, .. } = self else {
            return self.target();
        };
        if !valid_rate(unit_rate) {
            return None;
        }
        scaled(line.value_at(time_ms), unit_rate)
    }
}

/// A positive, finite quote-to-alert-unit rate, or `1.0` when no conversion applies.
fn valid_rate(unit_rate: f64) -> bool {
    unit_rate.is_finite() && unit_rate > 0.0
}

fn scaled(level: Option<f64>, unit_rate: f64) -> Option<f64> {
    let value = level? * unit_rate;
    value.is_finite().then_some(value)
}

/// Whether `current` went through the level that was at `before_level` from `previous`, in the
/// way `way` watches. Touching the level counts as reached.
fn crossing(way: Way, before_level: f64, previous: f64, after_level: f64, current: f64) -> bool {
    let up = previous < before_level && current >= after_level;
    let down = previous > before_level && current <= after_level;
    match way {
        Way::Up => up,
        Way::Down => down,
        Way::Both => up || down,
    }
}

/// Whether `price` stands on the side an alert watching `way` still has to cross from.
fn armed_way(way: Way, price: f64, target: f64) -> bool {
    match way {
        Way::Up => price < target,
        Way::Down => price > target,
        Way::Both => true,
    }
}

/// `reference` moved by `percent` of its own size: up for a positive percent, on either side of
/// zero.
fn moved(reference: f64, percent: f64) -> f64 {
    let signed = if reference < 0.0 { -percent } else { percent };
    reference * (1.0 + signed / 100.0)
}

/// A known field that can be absent, present with a value, or present as JSON `null`:
/// `None` for absent, `Some(None)` for an explicit null, `Some(Some(value))` otherwise.
fn deserialize_optional_field<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: Deserializer<'de>,
    T: Deserialize<'de>,
{
    Option::<T>::deserialize(deserializer).map(Some)
}

/// The on-disk shape: `{"tag":"crossesAbove","target":1.0}`, unknown tags tolerated.
#[derive(Deserialize, Serialize)]
struct RawCondition {
    tag: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    target: Option<Option<f64>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    percent: Option<Option<f64>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    reference: Option<Option<f64>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    line: Option<Option<serde_json::Value>>,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_field",
        skip_serializing_if = "Option::is_none"
    )]
    way: Option<Option<serde_json::Value>>,
    /// What a newer version wrote beside the fields above.
    #[serde(flatten)]
    rest: serde_json::Map<String, serde_json::Value>,
}

/// The on-disk shape of a sloped-line condition: `{"tag":"crossesLine","line":{...},"way":"up"}`.
#[derive(Serialize)]
struct RawLineCondition<'a> {
    tag: &'static str,
    line: &'a PriceLine,
    way: Way,
}

impl Serialize for AlertCondition {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        if let Self::CrossesLine { line, way } = self {
            return RawLineCondition {
                tag: "crossesLine",
                line,
                way: *way,
            }
            .serialize(serializer);
        }
        let raw = |tag: &str, target: Option<f64>, percent: Option<f64>, reference: Option<f64>| {
            RawCondition {
                tag: tag.to_owned(),
                target: target.map(Some),
                percent: percent.map(Some),
                reference: reference.map(Some),
                line: None,
                way: None,
                rest: serde_json::Map::new(),
            }
        };
        match self {
            Self::CrossesAbove { target } => raw("crossesAbove", Some(*target), None, None),
            Self::CrossesBelow { target } => raw("crossesBelow", Some(*target), None, None),
            Self::Crosses { target } => raw("crosses", Some(*target), None, None),
            Self::RisesBy {
                percent,
                reference,
                target,
            } => raw("risesBy", Some(*target), Some(*percent), Some(*reference)),
            Self::FallsBy {
                percent,
                reference,
                target,
            } => raw("fallsBy", Some(*target), Some(*percent), Some(*reference)),
            Self::Unsupported { tag, rest } => {
                let mut fields = rest.clone();
                fields.insert("tag".into(), tag.clone().into());
                return fields.serialize(serializer);
            }
            Self::CrossesLine { .. } => unreachable!("handled above"),
        }
        .serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for AlertCondition {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawCondition::deserialize(deserializer)?;
        // A known tag missing a required field is as unusable as an unknown tag.
        let known = match raw.tag.as_str() {
            "crossesAbove" => raw
                .target
                .flatten()
                .map(|target| Self::CrossesAbove { target }),
            "crossesBelow" => raw
                .target
                .flatten()
                .map(|target| Self::CrossesBelow { target }),
            "crosses" => raw.target.flatten().map(|target| Self::Crosses { target }),
            "crossesLine" if raw.rest.is_empty() => {
                let line = raw.line.as_ref().and_then(Option::as_ref);
                let way = raw.way.as_ref().and_then(Option::as_ref);
                match (line, way) {
                    (Some(line), Some(way)) => serde_json::from_value::<PriceLine>(line.clone())
                        .ok()
                        .zip(serde_json::from_value::<Way>(way.clone()).ok())
                        .map(|(line, way)| Self::CrossesLine { line, way }),
                    _ => None,
                }
            }
            "risesBy" => match (
                raw.percent.flatten(),
                raw.reference.flatten(),
                raw.target.flatten(),
            ) {
                (Some(percent), Some(reference), Some(target)) => Some(Self::RisesBy {
                    percent,
                    reference,
                    target,
                }),
                _ => None,
            },
            "fallsBy" => match (
                raw.percent.flatten(),
                raw.reference.flatten(),
                raw.target.flatten(),
            ) {
                (Some(percent), Some(reference), Some(target)) => Some(Self::FallsBy {
                    percent,
                    reference,
                    target,
                }),
                _ => None,
            },
            _ => None,
        };
        Ok(known.unwrap_or_else(|| {
            // Keep everything the row said, the named fields included (explicit nulls too), for
            // the way back out.
            let mut rest = raw.rest;
            let number = |field: Option<Option<f64>>| {
                field.map(|value| value.map_or(serde_json::Value::Null, serde_json::Value::from))
            };
            let value = |field: Option<Option<serde_json::Value>>| {
                field.map(|value| value.unwrap_or(serde_json::Value::Null))
            };
            for (name, field) in [
                ("target", number(raw.target)),
                ("percent", number(raw.percent)),
                ("reference", number(raw.reference)),
                ("line", value(raw.line)),
                ("way", value(raw.way)),
            ] {
                if let Some(value) = field {
                    rest.insert(name.into(), value);
                }
            }
            Self::Unsupported { tag: raw.tag, rest }
        }))
    }
}

/// The fiat currencies an alert can convert a market's price to.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum AlertCurrency {
    #[default]
    Usd,
    Eur,
    Gbp,
    Jpy,
    Chf,
}

impl AlertCurrency {
    pub const ALL: [Self; 5] = [Self::Usd, Self::Eur, Self::Gbp, Self::Jpy, Self::Chf];

    pub fn code(self) -> &'static str {
        match self {
            Self::Usd => "USD",
            Self::Eur => "EUR",
            Self::Gbp => "GBP",
            Self::Jpy => "JPY",
            Self::Chf => "CHF",
        }
    }

    /// The sign written before a typed price: "$", "€", "CHF".
    pub fn glyph(self) -> &'static str {
        self.symbol().trim_end()
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::Usd => crate::i18n::tr!("US Dollar"),
            Self::Eur => crate::i18n::tr!("Euro"),
            Self::Gbp => crate::i18n::tr!("British Pound"),
            Self::Jpy => crate::i18n::tr!("Japanese Yen"),
            Self::Chf => crate::i18n::tr!("Swiss Franc"),
        }
    }

    fn symbol(self) -> &'static str {
        match self {
            Self::Usd => "$",
            Self::Eur => "€",
            Self::Gbp => "£",
            Self::Jpy => "¥",
            Self::Chf => "CHF ",
        }
    }

    /// A price as an alert states it: `$67,432.19`, `$1.2346`, `$0.00000278`. A converted
    /// quote carries a long fractional tail and a micro-cap token needs its leading zeros
    /// plus a few digits to mean anything, so precision follows magnitude: two decimals from
    /// 1,000 up, two to four from one unit, and below one four significant figures
    /// (never fewer than two decimals). Yen has no fractional unit from one up.
    pub fn format_price(self, value: f64) -> String {
        let text = self.digits_text(value.abs());
        let (whole, fraction) = match text.split_once('.') {
            Some((whole, fraction)) => (whole.to_owned(), format!(".{fraction}")),
            None => (text, String::new()),
        };
        let sign = if value < 0.0 { "-" } else { "" };
        format!("{sign}{}{}{fraction}", self.symbol(), group(&whole))
    }

    /// The same digits as `format_price`, with no symbol and no grouping: a plain number
    /// a text field can hold and parse back (`70000.50`, `0.00000278`).
    pub fn plain_price_text(self, value: f64) -> String {
        let sign = if value < 0.0 { "-" } else { "" };
        format!("{sign}{}", self.digits_text(value.abs()))
    }

    fn digits_text(self, magnitude: f64) -> String {
        let (min, max) = fraction_digits(magnitude, self == Self::Jpy);
        let mut text = format!("{magnitude:.max$}");
        // Trim trailing zeros down to the minimum digit count.
        if let Some(dot) = text.find('.') {
            let keep = dot + 1 + min;
            while text.len() > keep && text.ends_with('0') {
                text.pop();
            }
            if text.ends_with('.') {
                text.pop();
            }
        }
        text
    }
}

const MAX_PRICE_DECIMALS: usize = 12;

/// The `(minimum, maximum)` fraction digits for a price of this size.
fn fraction_digits(magnitude: f64, whole_units: bool) -> (usize, usize) {
    if whole_units && magnitude >= 1.0 {
        return (0, 0);
    }
    let floor = if whole_units { 0 } else { 2 };
    if magnitude >= 1_000.0 {
        return (floor.max(2), floor.max(2));
    }
    if magnitude >= 1.0 {
        return (floor, floor.max(4));
    }
    if magnitude == 0.0 {
        return (floor, floor);
    }
    let mut leading_zeros = 0;
    let mut scaled = magnitude;
    while scaled < 0.1 && leading_zeros < MAX_PRICE_DECIMALS {
        scaled *= 10.0;
        leading_zeros += 1;
    }
    (floor, floor.max(MAX_PRICE_DECIMALS.min(leading_zeros + 4)))
}

fn group(digits: &str) -> String {
    let mut output = String::new();
    for (index, character) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            output.push(',');
        }
        output.push(character);
    }
    output
}

/// The market an alert watches: identity plus the labels a row shows.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AlertAsset {
    pub instrument: InstrumentId,
    /// "BTC", "AAPL".
    pub symbol: String,
    /// "Bitcoin".
    pub name: String,
}

impl AlertAsset {
    /// Whether an alert on this market can have `level`: a price is above zero, a value of the
    /// user's own series is any number.
    pub fn accepts_level(&self, level: f64) -> bool {
        level.is_finite() && (level > 0.0 || self.instrument.source.takes_alert_levels_below_zero())
    }

    pub fn new(
        instrument: InstrumentId,
        symbol: impl Into<String>,
        name: impl Into<String>,
    ) -> Self {
        Self {
            instrument,
            symbol: symbol.into(),
            name: name.into(),
        }
    }

    /// Source-qualified identity, the key quotes are matched on.
    pub fn key(&self) -> String {
        self.instrument.key()
    }

    pub fn source(&self) -> DataSource {
        self.instrument.source
    }

    /// How late the market's prices are published; `None` where they are current.
    pub fn data_delay(&self) -> Option<std::time::Duration> {
        self.instrument.source.data_delay(&self.instrument.symbol)
    }
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PriceAlert {
    pub id: AlertId,
    pub asset: AlertAsset,
    pub condition: AlertCondition,
    /// What the condition's prices are in.
    #[serde(default)]
    pub unit: PriceUnit,
    #[serde(default)]
    pub frequency: AlertFrequency,
    #[serde(default)]
    pub state: AlertState,
    #[serde(default)]
    pub note: String,
    /// Whether the price is on the far side of the target, so the next cross counts.
    #[serde(default = "yes")]
    pub armed: bool,
    #[serde(default)]
    pub previous_value: Option<f64>,
    /// The time of the quote `previous_value` is from, to know a correction from a new value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_at_ms: Option<i64>,
    /// For a formula made with the user's data: the newest of each series `previous_value` was
    /// made from.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub previous_own: Vec<OwnReading>,
    #[serde(default)]
    pub last_fingerprint: Option<String>,
    #[serde(default)]
    pub created_at_ms: i64,
    #[serde(default)]
    pub updated_at_ms: i64,
    /// Webhook endpoints notified when this alert triggers. Empty leaves delivery as it
    /// was before webhooks existed.
    #[serde(default)]
    pub webhook_endpoint_ids: Vec<u64>,
    /// The webhook body with `{{placeholders}}`; `None` sends the default template.
    #[serde(default)]
    pub webhook_message: Option<String>,
    /// The sound firing plays; `None` is silent, as alerts used to be. Not named `sound`: a row
    /// saved by a development build that kept the choice in `sound_enabled`, `sound` and
    /// `sound_repeat` still opens, silent, instead of failing to decode.
    #[serde(default)]
    pub sound_choice: Option<AlertSoundChoice>,
}

fn yes() -> bool {
    true
}

impl PriceAlert {
    pub fn new(asset: AlertAsset, condition: AlertCondition, now_ms: i64) -> Self {
        Self {
            id: new_id(),
            asset,
            condition,
            unit: PriceUnit::Quote,
            frequency: AlertFrequency::Once,
            state: AlertState::Active,
            note: String::new(),
            armed: true,
            previous_value: None,
            previous_at_ms: None,
            previous_own: Vec::new(),
            last_fingerprint: None,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
            webhook_endpoint_ids: Vec::new(),
            webhook_message: None,
            sound_choice: None,
        }
    }

    /// A new, active alert with this one's definition: the same rule, note, webhooks and sound,
    /// under a new id and none of this alert's runtime progress. Every field `same_definition`
    /// compares is carried over, so a new setting is copied in one place.
    pub fn duplicate(&self, now_ms: i64) -> Self {
        let mut copy = Self::new(self.asset.clone(), self.condition.clone(), now_ms);
        copy.unit = self.unit;
        copy.frequency = self.frequency;
        copy.note = self.note.clone();
        copy.webhook_endpoint_ids = self.webhook_endpoint_ids.clone();
        copy.webhook_message = self.webhook_message.clone();
        copy.sound_choice = self.sound_choice;
        copy
    }

    /// `value` as this alert states a price.
    pub fn format_price(&self, value: f64) -> String {
        self.unit.format_price(&self.asset, value)
    }

    /// Whether `other` is this alert as far as a planned edit is concerned: the same market,
    /// condition, currency, frequency, state, note, webhook settings and sound. What the runtime
    /// keeps moving on its own (armed flag, last price, fingerprint, timestamps) is not compared,
    /// so a quote tick does not invalidate a plan.
    pub fn same_definition(&self, other: &Self) -> bool {
        self.id == other.id
            && self.asset.key() == other.asset.key()
            && self.condition == other.condition
            && self.unit == other.unit
            && self.frequency == other.frequency
            && self.state == other.state
            && self.note == other.note
            && self.webhook_endpoint_ids == other.webhook_endpoint_ids
            && self.webhook_message == other.webhook_message
            && self.sound_choice == other.sound_choice
    }
}

// MARK: Events

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertEventOrigin {
    #[default]
    Live,
    CatchUp,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertDeliveryState {
    #[default]
    Pending,
    Delivered,
    Suppressed,
    Failed,
}

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct AlertDeliveryRecord {
    pub state: AlertDeliveryState,
    #[serde(default)]
    pub attempt_count: u32,
    #[serde(default)]
    pub last_attempt_at_ms: Option<i64>,
    #[serde(default)]
    pub next_retry_at_ms: Option<i64>,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AlertTriggerEvent {
    pub id: u64,
    pub alert_id: AlertId,
    pub asset: AlertAsset,
    pub observed_value: f64,
    pub target: f64,
    #[serde(default)]
    pub unit: PriceUnit,
    pub timestamp_ms: i64,
    pub quote_fingerprint: String,
    #[serde(default)]
    pub origin: AlertEventOrigin,
    #[serde(default)]
    pub delivery: AlertDeliveryRecord,
    /// The sound this trigger plays, decided when it fired: the alert's own choice, unless the
    /// master sound switch was off. The chime on the notification is silenced by this alone, so
    /// the two are never heard together whatever happens to the alert or the switch afterwards.
    #[serde(default)]
    pub sound: Option<AlertSoundChoice>,
}

impl AlertTriggerEvent {
    /// `value` as the alert that fired stated a price.
    pub fn format_price(&self, value: f64) -> String {
        self.unit.format_price(&self.asset, value)
    }
}

/// A fresh price for one market, as the quote layer hands it to the engine.
#[derive(Clone, Debug, PartialEq)]
pub struct MarketQuote {
    pub asset: AlertAsset,
    pub price: f64,
    pub unit: PriceUnit,
    pub source_timestamp_ms: i64,
    pub received_at_ms: i64,
    pub maximum_age_secs: f64,
    pub fingerprint: String,
    /// For a formula made with the user's data: the newest of each series in it.
    pub own: Vec<OwnReading>,
}

impl MarketQuote {
    /// A quote older than its window must not trigger an alert.
    pub fn is_fresh(&self) -> bool {
        (self.received_at_ms - self.source_timestamp_ms) as f64 / 1_000.0 <= self.maximum_age_secs
    }
}

/// Something that happened to an alert, published the moment the app learns of it.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AlertDomainEvent {
    /// A price alert fired: the id of its `AlertTriggerEvent`.
    PriceAlertTriggered {
        event_id: u64,
        at_ms: i64,
    },
    ScriptAlertTriggered {
        event_id: u64,
        at_ms: i64,
    },
}

impl AlertDomainEvent {
    pub fn event_id(&self) -> u64 {
        match self {
            Self::PriceAlertTriggered { event_id, .. }
            | Self::ScriptAlertTriggered { event_id, .. } => *event_id,
        }
    }

    pub fn occurred_at_ms(&self) -> i64 {
        match self {
            Self::PriceAlertTriggered { at_ms, .. } | Self::ScriptAlertTriggered { at_ms, .. } => {
                *at_ms
            }
        }
    }
}

// MARK: Settings, health, snapshot

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AlertNotificationSettings {
    pub delivery_enabled: bool,
    pub sound_enabled: bool,
    pub in_app_banners_enabled: bool,
    pub macos_notifications_enabled: bool,
}

impl Default for AlertNotificationSettings {
    fn default() -> Self {
        Self {
            delivery_enabled: true,
            sound_enabled: true,
            in_app_banners_enabled: true,
            macos_notifications_enabled: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertRuntimeOwner {
    #[default]
    None,
    App,
    Agent,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertServiceState {
    #[default]
    Unavailable,
    Disabled,
    Enabled,
    RequiresApproval,
    NotFound,
    Failed,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertNotificationPermission {
    #[default]
    Unknown,
    NotDetermined,
    Denied,
    Authorized,
    Provisional,
    Ephemeral,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AlertProviderHealth {
    pub source: DataSource,
    /// Which of the source's markets this is about: they are separate APIs, which fail apart.
    #[serde(default)]
    pub market: Market,
    #[serde(default)]
    pub last_successful_quote_ms: Option<i64>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(default)]
    pub retry_at_ms: Option<i64>,
    #[serde(default)]
    pub has_data_gap: bool,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default)]
pub struct AlertRuntimeHealth {
    pub owner: AlertRuntimeOwner,
    pub service_state: AlertServiceState,
    pub heartbeat_ms: Option<i64>,
    pub notification_permission: AlertNotificationPermission,
    pub providers: Vec<AlertProviderHealth>,
    pub unreconciled_gaps: Vec<String>,
    /// `build_info::BUILD_ID` of the process that wrote this. The login-item agent outlives an
    /// update of the app (it is a separate process, still running from the bundle that was
    /// replaced), so the app compares it with its own to see an agent it must restart. Empty
    /// for health written before this field existed.
    pub build: String,
}

/// Everything the alert runtime persists, written whole with a rising revision.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct AlertPersistenceSnapshot {
    pub revision: u64,
    pub alerts: Vec<PriceAlert>,
    pub history: Vec<AlertTriggerEvent>,
    pub settings: AlertNotificationSettings,
    pub processed_command_ids: Vec<u64>,
    /// Commands whose precondition no longer held when they were applied, newest last. Their
    /// ids are also in `processed_command_ids`; this says why nothing happened.
    pub rejected_commands: Vec<AlertCommandRejection>,
    pub health: AlertRuntimeHealth,
}

/// What must still be true when the runtime applies a command. The planner checked it against a
/// snapshot that can be a second old (or older, when the background agent owns the runtime), and
/// several requests plan against the same snapshot, so the owner of the data checks again.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum AlertPrecondition {
    /// A `Save` that adds a new alert: its id is unused, there are fewer than `max_alerts`, and
    /// no other alert has the same market, condition, currency and frequency.
    Create { max_alerts: usize },
    /// A `Save` that edits an alert: it still exists and still has the definition the edit was
    /// planned from ([`PriceAlert::same_definition`]). Prevents lost updates and bringing a
    /// deleted alert back.
    Unchanged(Box<PriceAlert>),
}

/// Why a command was not applied.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum AlertRejectReason {
    /// An identical alert exists (or an alert with this id).
    Duplicate,
    LimitReached,
    /// The alert was deleted since the edit was planned.
    Missing,
    /// The alert was changed since the edit was planned.
    Changed,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct AlertCommandRejection {
    pub command_id: u64,
    pub reason: AlertRejectReason,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub enum AlertRuntimeCommandPayload {
    Save {
        alert: Box<PriceAlert>,
        baseline: Option<f64>,
    },
    SetState {
        id: AlertId,
        state: AlertState,
        baseline: Option<f64>,
    },
    Delete(AlertId),
    ClearHistory,
    UpdateSettings(AlertNotificationSettings),
    RequestNotificationAuthorization,
}

/// A change requested by the UI and applied exactly once by whoever owns the runtime
/// (the app, or the background agent), identified so a replay is ignored.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct AlertRuntimeCommand {
    pub id: u64,
    pub created_at_ms: i64,
    /// Checked by the runtime right before the payload is applied; `None` always applies.
    #[serde(default)]
    pub precondition: Option<AlertPrecondition>,
    pub payload: AlertRuntimeCommandPayload,
}

impl AlertRuntimeCommand {
    pub fn new(payload: AlertRuntimeCommandPayload, now_ms: i64) -> Self {
        Self {
            id: new_id(),
            created_at_ms: now_ms,
            precondition: None,
            payload,
        }
    }

    #[cfg(test)]
    pub fn with_precondition(mut self, precondition: AlertPrecondition) -> Self {
        self.precondition = Some(precondition);
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asset() -> AlertAsset {
        AlertAsset::new(
            InstrumentId::new(DataSource::Binance, "btcusdt"),
            "BTC",
            "Bitcoin",
        )
    }

    #[test]
    fn conditions_round_trip_and_unknown_tags_survive() {
        let conditions = [
            AlertCondition::CrossesAbove { target: 100.0 },
            AlertCondition::CrossesBelow { target: 90.5 },
            AlertCondition::Crosses { target: 100.0 },
            // Binary-exact targets: serde_json's default float parse can be an ulp off.
            AlertCondition::rises_by(50.0, 100.0),
            AlertCondition::falls_by(25.0, 200.0),
        ];
        for condition in conditions {
            let json = serde_json::to_string(&condition).unwrap();
            assert_eq!(
                serde_json::from_str::<AlertCondition>(&json).unwrap(),
                condition
            );
        }
        let future: AlertCondition =
            serde_json::from_str(r#"{"tag":"touchesVwap","target":1}"#).unwrap();
        assert!(matches!(&future, AlertCondition::Unsupported { tag, .. } if tag == "touchesVwap"));
        assert_eq!(future.target(), None);
        // Everything the row said is preserved on the way back out, the level included: an older
        // build that saves the alert again must not strip it.
        let wide: AlertCondition =
            serde_json::from_str(r#"{"tag":"touchesVwap","target":1.5,"band":{"k":2}}"#).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&serde_json::to_string(&wide).unwrap())
                .unwrap(),
            serde_json::json!({"tag":"touchesVwap","target":1.5,"band":{"k":2}})
        );
        // A known tag missing its fields is unusable, not a decode failure.
        let broken: AlertCondition =
            serde_json::from_str(r#"{"tag":"risesBy","target":1}"#).unwrap();
        assert!(matches!(&broken, AlertCondition::Unsupported { tag, .. } if tag == "risesBy"));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&serde_json::to_string(&broken).unwrap())
                .unwrap(),
            serde_json::json!({"tag":"risesBy","target":1.0})
        );
    }

    #[test]
    fn a_crossing_condition_round_trips_through_its_own_tag() {
        let condition = AlertCondition::Crosses { target: 100.0 };
        assert_eq!(
            serde_json::to_string(&condition).unwrap(),
            r#"{"tag":"crosses","target":100.0}"#
        );
        assert_eq!(
            serde_json::from_str::<AlertCondition>(r#"{"tag":"crosses","target":100.0}"#).unwrap(),
            condition
        );
        // Rows written before the direction existed still decode as they did.
        for (json, expected) in [
            (
                r#"{"tag":"crossesAbove","target":100.0}"#,
                AlertCondition::CrossesAbove { target: 100.0 },
            ),
            (
                r#"{"tag":"crossesBelow","target":100.0}"#,
                AlertCondition::CrossesBelow { target: 100.0 },
            ),
        ] {
            assert_eq!(
                serde_json::from_str::<AlertCondition>(json).unwrap(),
                expected
            );
        }
    }

    #[test]
    fn a_crossing_fires_whichever_way_the_price_goes() {
        let crossing = AlertCondition::Crosses { target: 100.0 };
        assert_eq!(crossing.way(), Some(Way::Both));
        assert_eq!(crossing.target(), Some(100.0));
        assert_eq!(crossing.is_armed_at(150.0), Some(true));
        assert_eq!(crossing.is_armed_at(50.0), Some(true));
        assert_eq!(crossing.is_armed_at(100.0), Some(true));
        // Up through the level, down through it, and a price that merely sits on it.
        assert!(crossing.crossed(99.0, 101.0));
        assert!(crossing.crossed(101.0, 99.0));
        assert!(crossing.crossed(99.0, 100.0), "touching the level counts");
        assert!(crossing.crossed(101.0, 100.0));
        assert!(crossing.crossed(99.0, 100.5));
        assert!(crossing.crossed(101.0, 99.5));
        assert!(!crossing.crossed(100.0, 101.0), "already at the level");
        assert!(!crossing.crossed(99.0, 98.0));

        // The four existing directions keep their one side.
        let above = AlertCondition::CrossesAbove { target: 100.0 };
        assert!(above.crossed(99.0, 100.0));
        assert!(!above.crossed(101.0, 99.0));
        assert_eq!(above.way(), Some(Way::Up));
        let below = AlertCondition::CrossesBelow { target: 100.0 };
        assert!(below.crossed(101.0, 100.0));
        assert!(!below.crossed(99.0, 101.0));
        assert_eq!(below.way(), Some(Way::Down));
        let rises = AlertCondition::rises_by(10.0, 100.0);
        assert!(rises.crossed(109.0, 111.0));
        assert!(!rises.crossed(112.0, 109.0));
        let falls = AlertCondition::falls_by(10.0, 100.0);
        assert!(falls.crossed(91.0, 90.0));
        assert!(!falls.crossed(89.0, 91.0));
        assert!(!AlertCondition::unsupported("x").crossed(1.0, 2.0));
        assert_eq!(AlertCondition::unsupported("x").way(), None);
    }

    #[test]
    fn percent_conditions_derive_their_target() {
        let up = AlertCondition::rises_by(10.0, 100.0);
        assert!((up.target().unwrap() - 110.0).abs() < 1e-9);
        assert_eq!(up.way(), Some(Way::Up));
        let down = AlertCondition::falls_by(25.0, 80.0);
        assert!((down.target().unwrap() - 60.0).abs() < 1e-9);
        assert_eq!(down.way(), Some(Way::Down));
    }

    #[test]
    fn armed_means_the_price_still_has_to_cross() {
        let above = AlertCondition::CrossesAbove { target: 100.0 };
        assert_eq!(above.is_armed_at(99.0), Some(true));
        assert_eq!(
            above.is_armed_at(100.0),
            Some(false),
            "standing on the target is already crossed"
        );
        let below = AlertCondition::CrossesBelow { target: 100.0 };
        assert_eq!(below.is_armed_at(101.0), Some(true));
        assert_eq!(below.is_armed_at(100.0), Some(false));
        assert_eq!(AlertCondition::unsupported("x").is_armed_at(1.0), None);
    }

    fn sample_line() -> PriceLine {
        use crate::model::drawings::Anchor;
        PriceLine::new(
            Anchor {
                time_ms: 1_000,
                price: 100.0,
            },
            Anchor {
                time_ms: 11_000,
                price: 200.0,
            },
            false,
            false,
        )
    }

    fn line_condition(way: Way) -> AlertCondition {
        AlertCondition::CrossesLine {
            line: sample_line(),
            way,
        }
    }

    #[test]
    fn a_line_condition_round_trips_with_its_geometry_and_way() {
        for (condition, way) in [
            (line_condition(Way::Up), "up"),
            (line_condition(Way::Down), "down"),
            (line_condition(Way::Both), "both"),
        ] {
            let json = serde_json::to_value(&condition).unwrap();
            assert_eq!(json["tag"], "crossesLine");
            assert_eq!(json["way"], way);
            assert!(
                json.get("target").is_none()
                    && json.get("percent").is_none()
                    && json.get("reference").is_none(),
                "a line carries no fixed target fields an older build would strip"
            );
            assert_eq!(
                serde_json::from_value::<AlertCondition>(json.clone()).unwrap(),
                condition
            );
        }
        use crate::model::alert::PriceLineKind;
        let extended = AlertCondition::CrossesLine {
            line: PriceLine::new(sample_line().a, sample_line().b, true, true)
                .with_kind(PriceLineKind::ExtendedLine),
            way: Way::Both,
        };
        let json = serde_json::to_string(&extended).unwrap();
        assert_eq!(
            serde_json::from_str::<AlertCondition>(&json).unwrap(),
            extended
        );
        // A row written before the line's drawing kind existed decodes as a plain price line.
        let old = serde_json::json!({
            "tag": "crossesLine",
            "line": sample_line_json(),
            "way": "both"
        });
        assert_eq!(
            serde_json::from_value::<AlertCondition>(old).unwrap(),
            AlertCondition::CrossesLine {
                line: sample_line(),
                way: Way::Both
            }
        );
    }

    #[test]
    fn a_line_condition_a_future_or_partial_row_cannot_decode_is_preserved() {
        // Unknown tag carrying line fields (as an older build would see a future line tag).
        let raw = serde_json::json!({
            "tag": "touchesLine",
            "line": {
                "a": {"time_ms": 0, "price": 1.5},
                "b": {"time_ms": 60_000, "price": 2.5},
                "extend_left": true,
                "extend_right": false
            },
            "way": "up",
            "band": 0.25
        });
        let future: AlertCondition = serde_json::from_value(raw.clone()).unwrap();
        assert!(matches!(&future, AlertCondition::Unsupported { tag, .. } if tag == "touchesLine"));
        assert_eq!(future.target(), None);
        assert_eq!(future.way(), None);
        assert_eq!(serde_json::to_value(&future).unwrap(), raw);

        // A known tag missing or spoiling a field falls back whole, not to a different rule.
        for raw in [
            serde_json::json!({"tag":"crossesLine","line":sample_line_json(),"way":"up","extra":1}),
            serde_json::json!({"tag":"crossesLine","line":sample_line_json()}),
            serde_json::json!({"tag":"crossesLine","way":"sideways"}),
        ] {
            let broken: AlertCondition = serde_json::from_value(raw.clone()).unwrap();
            assert!(
                matches!(&broken, AlertCondition::Unsupported { tag, .. } if tag == "crossesLine"),
                "{raw}"
            );
            assert_eq!(serde_json::to_value(&broken).unwrap(), raw);
        }
        // A future field inside the line object is preserved whole too, never dropped.
        let mut line = sample_line_json();
        line["a"]["future"] = serde_json::json!(true);
        let raw = serde_json::json!({"tag":"crossesLine","line":line,"way":"up"});
        let future_field: AlertCondition = serde_json::from_value(raw.clone()).unwrap();
        assert!(matches!(future_field, AlertCondition::Unsupported { .. }));
        assert_eq!(serde_json::to_value(&future_field).unwrap(), raw);

        // A drawing kind from a newer build is preserved whole too, not mistaken for a line.
        let mut line = sample_line_json();
        line["kind"] = serde_json::json!("channel");
        let raw = serde_json::json!({"tag":"crossesLine","line":line,"way":"up"});
        let future_kind: AlertCondition = serde_json::from_value(raw.clone()).unwrap();
        assert!(matches!(future_kind, AlertCondition::Unsupported { .. }));
        assert_eq!(serde_json::to_value(&future_kind).unwrap(), raw);
    }

    #[test]
    fn an_unsupported_condition_keeps_explicit_nulls_and_absent_fields_apart() {
        for raw in [
            serde_json::json!({"tag":"touchesLine","line":null,"way":null,"target":null}),
            serde_json::json!({
                "tag":"touchesLine",
                "target":null,
                "percent":null,
                "reference":null,
                "line":null,
                "way":null,
                "band":0.25
            }),
            serde_json::json!({"tag":"touchesLine","way":"up"}),
        ] {
            let condition: AlertCondition = serde_json::from_value(raw.clone()).unwrap();
            assert!(
                matches!(&condition, AlertCondition::Unsupported { tag, .. } if tag == "touchesLine")
            );
            assert_eq!(serde_json::to_value(&condition).unwrap(), raw);
        }
    }

    fn sample_line_json() -> serde_json::Value {
        serde_json::json!({
            "a": {"time_ms": 1_000, "price": 100.0},
            "b": {"time_ms": 11_000, "price": 200.0},
            "extend_left": false,
            "extend_right": false
        })
    }

    #[test]
    fn line_conditions_cross_and_arm_at_the_quotes_own_times() {
        let up = line_condition(Way::Up);
        let line = sample_line();
        assert_eq!(up.target(), None);
        assert!(up.is_line());
        assert_eq!(up.way(), Some(Way::Up));
        assert_eq!(up.line(), Some((&line, Way::Up)));
        assert!(!up.crossed(99.0, 201.0), "a line needs the quote times");
        assert_eq!(up.is_armed_at(99.0), None);

        // Level at t=1000 is 100, at t=11000 is 200, at t=6000 is 150.
        assert_eq!(up.level_at(6_000, 1.0), Some(150.0));
        assert!(up.is_armed_at_time(149.0, 6_000, 1.0).unwrap());
        assert!(!up.is_armed_at_time(150.0, 6_000, 1.0).unwrap());
        assert!(up.crossed_at(99.0, 1_000, 151.0, 6_000, 1.0));
        assert!(
            up.crossed_at(99.0, 1_000, 150.0, 6_000, 1.0),
            "touching counts"
        );
        assert!(!up.crossed_at(151.0, 6_000, 101.0, 1_000, 1.0));

        let down = line_condition(Way::Down);
        assert!(down.is_armed_at_time(151.0, 6_000, 1.0).unwrap());
        assert!(!down.is_armed_at_time(150.0, 6_000, 1.0).unwrap());
        assert!(!down.crossed_at(149.0, 6_000, 151.0, 6_000, 1.0));
        assert!(
            down.crossed_at(151.0, 6_000, 150.0, 6_000, 1.0),
            "touching counts"
        );
        assert!(down.crossed_at(151.0, 6_000, 149.0, 6_000, 1.0));

        let both = line_condition(Way::Both);
        assert_eq!(both.is_armed_at_time(150.0, 6_000, 1.0), Some(true));
        assert!(both.crossed_at(99.0, 1_000, 150.0, 6_000, 1.0));
        assert!(both.crossed_at(201.0, 11_000, 149.0, 6_000, 1.0));
        assert!(!both.crossed_at(150.0, 6_000, 151.0, 6_000, 1.0));

        // A line undefined at either quote's time cannot cross.
        assert!(!up.crossed_at(50.0, 0, 201.0, 11_000, 1.0));
        assert_eq!(up.is_armed_at_time(50.0, 0, 1.0), None);
        assert_eq!(up.level_at(0, 1.0), None);
        let extended = AlertCondition::CrossesLine {
            line: PriceLine::new(sample_line().a, sample_line().b, true, true),
            way: Way::Up,
        };
        // Extended level at t=0 is 90.
        assert_eq!(extended.level_at(0, 1.0), Some(90.0));
        assert!(extended.crossed_at(89.0, 0, 201.0, 11_000, 1.0));

        // Converted unit: both the price and the line are in the alert's unit.
        assert_eq!(up.level_at(11_000, 0.9), Some(180.0));
        assert!(!up.is_armed_at_time(180.0, 11_000, 0.9).unwrap());
        assert!(up.is_armed_at_time(179.0, 11_000, 0.9).unwrap());
        assert!(!up.crossed_at(181.0, 11_000, 179.0, 11_000, 0.9));
        assert!(
            up.crossed_at(179.0, 11_000, 180.0, 11_000, 0.9),
            "touch in unit"
        );
        assert!(up.crossed_at(179.0, 11_000, 181.0, 11_000, 0.9));
        assert_eq!(up.level_at(11_000, 0.0), None);
        assert!(!up.crossed_at(100.0, 11_000, 250.0, 11_000, f64::NAN));
        assert_eq!(up.is_armed_at_time(100.0, 11_000, -1.0), None);
    }

    #[test]
    fn fixed_conditions_ignore_quote_times_and_rates() {
        let above = AlertCondition::CrossesAbove { target: 100.0 };
        assert!(above.crossed_at(99.0, 0, 100.0, 10, f64::NAN));
        assert!(!above.crossed_at(101.0, 0, 99.0, 10, 0.0));
        assert_eq!(above.is_armed_at_time(99.0, 123, 0.0), Some(true));
        assert_eq!(above.level_at(123, 0.0), Some(100.0));
    }

    #[test]
    fn old_alert_rows_decode_with_defaults() {
        let json = r#"{
            "id": 7,
            "asset": {"instrument":{"source":"binance","symbol":"BTCUSDT"},"symbol":"BTC","name":"Bitcoin"},
            "condition": {"tag":"crossesAbove","target":70000}
        }"#;
        let alert: PriceAlert = serde_json::from_str(json).unwrap();
        assert_eq!(alert.id, 7);
        assert!(alert.armed, "a missing flag arms the alert");
        assert_eq!(alert.state, AlertState::Active);
        assert_eq!(alert.frequency, AlertFrequency::Once);
        assert_eq!(alert.unit, PriceUnit::Quote);
        assert!(alert.webhook_endpoint_ids.is_empty());
        assert_eq!(alert.webhook_message, None);
        assert_eq!(alert.sound_choice, None, "a missing sound keeps it silent");
    }

    /// A development build kept the choice in three fields, `sound` among them as a bare name.
    /// Such a row must still open (silent), not fail to decode: an alert that cannot be read stops
    /// the whole alert host from loading.
    #[test]
    fn a_row_saved_with_the_first_sound_fields_still_decodes_silent() {
        let json = r#"{
            "id": 7,
            "asset": {"instrument":{"source":"binance","symbol":"BTCUSDT"},"symbol":"BTC","name":"Bitcoin"},
            "condition": {"tag":"crossesAbove","target":70000},
            "sound_enabled": true, "sound": "Bell", "sound_repeat": "Twice"
        }"#;
        let alert: PriceAlert = serde_json::from_str(json).unwrap();
        assert_eq!(alert.sound_choice, None);
    }

    /// A copy carries everything `same_definition` compares: made equal in id, it is the same
    /// alert. A setting added to the alert and missed by `duplicate` fails here.
    #[test]
    fn a_duplicate_keeps_the_whole_definition_under_a_new_id() {
        let mut original =
            PriceAlert::new(asset(), AlertCondition::CrossesAbove { target: 1.0 }, 5);
        original.unit = PriceUnit::Converted(AlertCurrency::Eur);
        original.frequency = AlertFrequency::EveryTime;
        original.note = "swing".into();
        original.webhook_endpoint_ids = vec![3, 4];
        original.webhook_message = Some("{{ticker}} up".into());
        original.sound_choice = Some(AlertSoundChoice {
            sound: AlertSound::Bell,
            repeat: AlertSoundRepeat::FiveTimes,
        });
        original.armed = false;
        original.previous_value = Some(0.5);

        let mut copy = original.duplicate(99);
        assert_ne!(copy.id, original.id);
        assert_eq!(copy.created_at_ms, 99);
        assert!(copy.armed, "runtime progress is not copied");
        assert_eq!(copy.previous_value, None);
        copy.id = original.id;
        assert!(copy.same_definition(&original));
    }

    #[test]
    fn a_changed_sound_is_a_changed_definition() {
        let alert = PriceAlert::new(asset(), AlertCondition::CrossesAbove { target: 1.0 }, 5);
        assert!(alert.same_definition(&alert.clone()));
        let mut toggled = alert.clone();
        toggled.sound_choice = Some(AlertSoundChoice::default());
        assert!(!alert.same_definition(&toggled));
        let mut other_sound = toggled.clone();
        other_sound.sound_choice = Some(AlertSoundChoice {
            sound: AlertSound::Bell,
            ..Default::default()
        });
        assert!(!toggled.same_definition(&other_sound));
        let mut other_repeat = toggled.clone();
        other_repeat.sound_choice = Some(AlertSoundChoice {
            repeat: AlertSoundRepeat::FiveTimes,
            ..Default::default()
        });
        assert!(!toggled.same_definition(&other_repeat));
    }

    #[test]
    fn snapshots_round_trip_and_tolerate_missing_sections() {
        let mut snapshot = AlertPersistenceSnapshot::default();
        snapshot.alerts.push(PriceAlert::new(
            asset(),
            AlertCondition::CrossesAbove { target: 1.0 },
            5,
        ));
        snapshot.revision = 3;
        let json = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(
            serde_json::from_str::<AlertPersistenceSnapshot>(&json).unwrap(),
            snapshot
        );
        let empty: AlertPersistenceSnapshot = serde_json::from_str("{}").unwrap();
        assert!(empty.settings.delivery_enabled);
        assert_eq!(empty.revision, 0);
    }

    #[test]
    fn quotes_go_stale_after_their_window() {
        let quote = |received: i64| MarketQuote {
            asset: asset(),
            price: 1.0,
            unit: PriceUnit::Quote,
            source_timestamp_ms: 1_000_000,
            received_at_ms: received,
            maximum_age_secs: 30.0,
            fingerprint: "f".into(),
            own: Vec::new(),
        };
        assert!(quote(1_030_000).is_fresh());
        assert!(!quote(1_030_001).is_fresh());
    }

    #[test]
    fn prices_read_naturally_at_every_magnitude() {
        let usd = AlertCurrency::Usd;
        assert_eq!(usd.format_price(67_432.19), "$67,432.19");
        assert_eq!(usd.format_price(67_432.199), "$67,432.20");
        assert_eq!(usd.format_price(1.234_567), "$1.2346");
        assert_eq!(usd.format_price(1.5), "$1.50");
        assert_eq!(usd.format_price(0.000_002_78), "$0.00000278");
        assert_eq!(usd.format_price(0.0), "$0.00");
        assert_eq!(usd.format_price(1_234_567.0), "$1,234,567.00");
        assert_eq!(usd.format_price(-12.5), "-$12.50");
    }

    #[test]
    fn plain_prices_parse_back() {
        assert_eq!(AlertCurrency::Usd.plain_price_text(67_432.19), "67432.19");
        assert_eq!(
            AlertCurrency::Usd.plain_price_text(0.000_002_78),
            "0.00000278"
        );
        assert_eq!(AlertCurrency::Jpy.plain_price_text(10_234.6), "10235");
        assert_eq!(AlertCurrency::Usd.plain_price_text(-3.5), "-3.50");
        for value in [67_432.19, 1.2346, 0.000_002_78] {
            let text = AlertCurrency::Usd.plain_price_text(value);
            assert!((text.parse::<f64>().unwrap() - value).abs() < value * 1e-3);
        }
    }

    #[test]
    fn yen_has_no_fraction_from_one_up_and_other_symbols_prefix() {
        assert_eq!(AlertCurrency::Jpy.format_price(10_234.6), "¥10,235");
        assert_eq!(AlertCurrency::Jpy.format_price(0.5), "¥0.5");
        assert_eq!(AlertCurrency::Eur.format_price(2.0), "€2.00");
        assert_eq!(AlertCurrency::Gbp.format_price(3.14161), "£3.1416");
        assert_eq!(AlertCurrency::Chf.format_price(1_000.0), "CHF 1,000.00");
        assert_eq!(AlertCurrency::Usd.code(), "USD");
    }
}
