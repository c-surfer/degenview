use crate::model::indicators::IndicatorConfig;
use crate::model::pine::instance::PineInstance;
use degenview_chart_core::grid::{self, ChartColumn, ColumnSizes};
use degenview_market_core::market::session::SessionMode;
use degenview_market_core::{DataSource, Timeframe};
use serde::{Deserialize, Serialize};

/// The per-chart configuration that participates in a layout fingerprint.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct ChartConfig {
    pub id: u64,
    pub symbol: String,
    pub source: DataSource,
    /// The chart's own timeframe while the layout's are unlinked.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeframe: Option<Timeframe>,
    #[serde(default)]
    pub scale_mode: crate::model::chart::price_scale::PriceScaleMode,
    /// Whether the price scale grows downward: a change is a change to the layout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub scale_inverted: bool,
    /// Whether autoscale counts the price alone (the fork's "Ignore indicator scale"): a change
    /// is a change to the layout.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub ignore_indicator_scale: bool,
    /// The hours the chart shows: a change is a change to the layout.
    #[serde(default, skip_serializing_if = "SessionMode::is_regular")]
    pub session: SessionMode,
    #[serde(default)]
    pub appearance: crate::model::ChartAppearance,
    /// Set for a portfolio card; its kind, scope and range are part of the layout.
    #[serde(default)]
    pub card: Option<crate::model::portfolio::card::PortfolioCard>,
    /// The compared markets and how they look: a change is a change to the layout.
    #[serde(
        default,
        skip_serializing_if = "crate::model::overlay::OverlayList::is_empty"
    )]
    pub overlays: crate::model::overlay::OverlayList,
    /// The indicators and scripts on the chart. Every fingerprint a tab takes has them; `None`
    /// only in a base the session stored with a build that did not compare them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub studies: Option<ChartStudies>,
    /// The chart is kept in the tab but hidden from the grid (a smaller preset hid it): showing
    /// or hiding it is a change to the layout. Left out of a shown chart's entry.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub hidden: bool,
}

/// The built-in indicators and Pine scripts on a chart, as a layout's fingerprint compares them.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct ChartStudies {
    /// The built-in indicators and which of them are hidden.
    pub indicators: IndicatorConfig,
    /// The scripts in their draw order, without their pane layouts
    /// ([`PineInstance::without_pane_layout`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scripts: Vec<PineInstance>,
}

/// The text and name of a saved or bundled script are the library's or the app's, not the layout's:
/// a chart takes them when the script is saved and when it is loaded, and neither is a change to
/// the layout.
impl PartialEq for ChartStudies {
    fn eq(&self, other: &Self) -> bool {
        let same = |a: &PineInstance, b: &PineInstance| {
            // Only a script put on the chart without being saved owns its text.
            if a.script_id.is_none() {
                return a == b;
            }
            let mut a = a.clone();
            a.source = b.source.clone();
            a.name.clone_from(&b.name);
            a == *b
        };
        self.indicators == other.indicators
            && self.scripts.len() == other.scripts.len()
            && self
                .scripts
                .iter()
                .zip(&other.scripts)
                .all(|(a, b)| same(a, b))
    }
}

impl ChartStudies {
    pub fn new(indicators: IndicatorConfig, scripts: &[PineInstance]) -> Self {
        Self {
            indicators,
            scripts: scripts
                .iter()
                .map(PineInstance::without_pane_layout)
                .collect(),
        }
    }
}

/// The part of a workspace a saved layout owns, reduced to what decides
/// "has this changed?". Zoom, pane heights and folding, focus, and watchlist edits are excluded;
/// drawings are compared apart, chart by chart.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LayoutSnapshot {
    pub timeframe: Timeframe,
    pub configs: Vec<ChartConfig>,
    pub columns: Vec<Vec<u64>>,
    /// The widths and heights the user dragged; empty for an even grid.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sizes: Vec<ColumnSizes>,
    /// Linking is part of the layout: changing it is a change to be saved.
    #[serde(default)]
    pub sync: crate::model::ChartSyncSettings,
}

/// Turns the weights older builds kept for the grid into the sizes columns carry now: a width on
/// each column and a height on each card. Nothing is done when the columns already carry sizes, or
/// when the weights do not line up with them.
pub fn adopt_legacy_weights(
    columns: &mut [ChartColumn],
    column_weights: &[f32],
    row_weights: &std::collections::HashMap<u64, Vec<f32>>,
) {
    if columns.is_empty()
        || grid::sizes(columns)
            .iter()
            .any(|sizes| sizes.width.is_some() || !sizes.heights.is_empty())
    {
        return;
    }
    let shares = |weights: &[f32]| -> Vec<u32> {
        weights
            .iter()
            // Percent shares: what the presets themselves use (65/35 for a wide first column).
            .map(|&weight| (f64::from(weight.max(0.0)) * 100.0).round().max(1.0) as u32)
            .collect()
    };
    if column_weights.len() == columns.len() {
        grid::set_widths(columns, &shares(column_weights));
    }
    let ids: Vec<u64> = columns.iter().map(|column| column.id).collect();
    for id in ids {
        let Some(column) = columns.iter().find(|column| column.id == id) else {
            continue;
        };
        let Some(weights) = row_weights.get(&id) else {
            continue;
        };
        if weights.len() == column.chart_ids().len() {
            grid::set_row_heights(columns, id, &shares(weights));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_grid_weights_become_column_sizes() {
        let mut columns = vec![
            ChartColumn::new(1, vec![1]),
            ChartColumn::new(2, vec![2, 3]),
        ];
        let rows = std::collections::HashMap::from([(2u64, vec![0.7, 0.3])]);
        adopt_legacy_weights(&mut columns, &[0.65, 0.35], &rows);
        let sizes = grid::sizes(&columns);
        assert_eq!(sizes[0].width, Some(65));
        assert_eq!(sizes[1].width, Some(35));
        assert_eq!(sizes[1].heights, vec![70, 30]);
    }

    #[test]
    fn layout_snapshot_round_trips() {
        let snapshot = LayoutSnapshot {
            timeframe: Timeframe::HOUR_1,
            configs: vec![
                ChartConfig {
                    session: Default::default(),
                    id: 1,
                    symbol: "BTCUSDT".into(),
                    source: DataSource::Binance,
                    timeframe: None,
                    scale_mode: Default::default(),
                    scale_inverted: false,
                    ignore_indicator_scale: false,
                    appearance: crate::model::ChartAppearance::default(),
                    card: None,
                    overlays: Default::default(),
                    studies: None,
                    hidden: false,
                },
                ChartConfig {
                    session: Default::default(),
                    id: 2,
                    symbol: "ETHUSDT".into(),
                    source: DataSource::Binance,
                    timeframe: None,
                    scale_mode: crate::model::chart::price_scale::PriceScaleMode::Logarithmic,
                    scale_inverted: false,
                    ignore_indicator_scale: false,
                    appearance: crate::model::ChartAppearance::default(),
                    card: None,
                    overlays: Default::default(),
                    studies: None,
                    hidden: false,
                },
            ],
            columns: vec![vec![1], vec![2]],
            sizes: Vec::new(),
            sync: crate::model::ChartSyncSettings {
                timeframe: true,
                relinked: false,
                horizontal_position: true,
                horizontal_zoom: true,
                symbol: false,
            },
        };
        let encoded = serde_json::to_string(&snapshot).expect("serialize");
        let decoded: LayoutSnapshot = serde_json::from_str(&encoded).expect("deserialize");
        assert_eq!(decoded, snapshot);
    }

    #[test]
    fn a_chart_type_change_is_a_layout_change_and_a_restyle_is_too() {
        let base = LayoutSnapshot {
            timeframe: Timeframe::HOUR_1,
            configs: vec![ChartConfig {
                session: Default::default(),
                id: 1,
                symbol: "BTCUSDT".into(),
                source: DataSource::Binance,
                timeframe: None,
                scale_mode: Default::default(),
                scale_inverted: false,
                ignore_indicator_scale: false,
                appearance: crate::model::ChartAppearance::default(),
                card: None,
                overlays: Default::default(),
                studies: None,
                hidden: false,
            }],
            columns: vec![vec![1]],
            sizes: Vec::new(),
            sync: Default::default(),
        };
        let mut other = base.clone();
        assert_eq!(base, other);
        let mut linked = base.clone();
        linked.sync.horizontal_zoom = false;
        assert_ne!(base, linked, "unlinking charts is a change to the layout");
        other.configs[0].appearance.style.chart_type = crate::model::ChartType::HeikinAshi;
        assert_ne!(
            base, other,
            "the chart type is part of the layout's fingerprint"
        );
        let mut price_only = base.clone();
        price_only.configs[0].ignore_indicator_scale = true;
        assert_ne!(
            base, price_only,
            "counting the price alone is a change to the layout"
        );
        let base_row = serde_json::to_value(&base).unwrap();
        assert!(
            base_row["configs"][0]
                .get("ignore_indicator_scale")
                .is_none(),
            "a row that leaves the overlays in is byte-for-byte what older builds write"
        );
        let mut old_row = serde_json::to_value(&price_only).unwrap();
        old_row["configs"][0]
            .as_object_mut()
            .unwrap()
            .remove("ignore_indicator_scale");
        assert!(
            !serde_json::from_value::<LayoutSnapshot>(old_row)
                .unwrap()
                .configs[0]
                .ignore_indicator_scale,
            "a row from before the switch counts every line"
        );
        let encoded_price_only = serde_json::to_string(&price_only).unwrap();
        assert_eq!(
            serde_json::from_str::<LayoutSnapshot>(&encoded_price_only).unwrap(),
            price_only
        );
        let encoded = serde_json::to_string(&other).unwrap();
        assert_eq!(
            serde_json::from_str::<LayoutSnapshot>(&encoded).unwrap(),
            other
        );
    }
}
