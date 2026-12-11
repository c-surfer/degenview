//! BCS Trade API's ids are MOEX's own: `SBER`, `GAZP`, `SRZ6`, `SiZ6`. The exchange spells three
//! FORTS roots with a lowercase second letter (`Eu`, `Si`, `Su`), and the live catalog returns
//! those contracts that way; every form typed (`siz6`, `SIZ6`, `SiZ6`) is filed as the venue's
//! own `SiZ6`, and every other ticker is filed in capitals. A ticker is the asset itself: BCS
//! names no pair, so there is no quote to take out of one.

use super::SymbolGrammar;

pub struct Grammar;

impl SymbolGrammar for Grammar {
    /// A FORTS code is filed as the venue writes it (`SiZ6`, `EuZ6`, `SuZ6`) whatever case was
    /// typed; anything else is a MOEX ticker and is written in capitals (`sber` → `SBER`).
    fn id(&self, symbol: &str) -> String {
        let upper = symbol.to_uppercase();
        // The exchange spells three FORTS roots with a lowercase second letter; the live catalog
        // lists exactly `Eu`, `Si` and `Su`, and their contracts end in a month letter and a year
        // digit. `siz6`, `SIZ6` and `SiZ6` are one contract.
        for root in ["Eu", "Si", "Su"] {
            let capitals = root.to_uppercase();
            if let Some(rest) = upper.strip_prefix(&capitals)
                && is_contract_end(rest)
            {
                return format!("{root}{rest}");
            }
        }
        upper
    }

    /// `SiZ6` and `SIZ6` name one contract; [`Self::id`] files both as the venue's `SiZ6`, and a
    /// comparison ignores the case a person typed.
    fn folds_case(&self) -> bool {
        true
    }

    /// What a chart and a watchlist row show: the id itself, so a contract is not rewritten into a
    /// spelling the venue does not know.
    fn display(&self, symbol: &str) -> String {
        self.id(symbol)
    }

    fn base_asset(&self, symbol: &str) -> String {
        // The ticker is the asset itself.
        self.id(symbol)
    }

    /// No ticker of this venue names a pair, whatever it ends in.
    fn split_pair<'a>(&self, _symbol: &'a str) -> Option<(&'a str, &'static str)> {
        None
    }
}

/// Whether `rest` is a FORTS contract's month letter and year digit (`Z6`), the part after the
/// ticker's root (`Si` + `Z6`).
fn is_contract_end(rest: &str) -> bool {
    let mut bytes = rest.bytes();
    matches!(
        (bytes.next(), bytes.next(), bytes.next()),
        (Some(month), Some(year), None)
            if b"FGHJKMNQUVXZ".contains(&month) && year.is_ascii_digit()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exchange::Market;
    use crate::{DataSource, InstrumentId};

    #[test]
    fn an_ordinary_ticker_is_filed_in_capitals_and_a_forts_code_keeps_its_case() {
        assert_eq!(Grammar.id("sber"), "SBER");
        assert_eq!(Grammar.id("Sber"), "SBER");
        assert_eq!(Grammar.id("SBER"), "SBER");
        // A live contract is spelled `SiZ6`: the lowercase stays.
        assert_eq!(Grammar.id("SiZ6"), "SiZ6");
        assert_eq!(Grammar.id("EuZ6"), "EuZ6");
        // Any case typed is filed as the venue's own spelling, never as `SIZ6`.
        assert_eq!(Grammar.id("SIZ6"), "SiZ6");
        assert_eq!(Grammar.id("siz6"), "SiZ6");
        assert_eq!(Grammar.id("SuZ6"), "SuZ6");
        assert_eq!(Grammar.id("suz6"), "SuZ6");
        // `BRZ6` is already written as the venue writes it.
        assert_eq!(Grammar.id("BRZ6"), "BRZ6");
        // A digit-led contract has no case to keep and is left as it is.
        assert_eq!(Grammar.id("92F7"), "92F7");
        // The one place a saved market is filed: the slug and the id.
        assert_eq!(InstrumentId::new(DataSource::Bcs, "sber").key(), "BCS:SBER");
        assert_eq!(InstrumentId::new(DataSource::Bcs, "SiZ6").key(), "BCS:SiZ6");
        let grammar = crate::market::grammar::of(DataSource::Bcs);
        assert!(grammar.folds_case());
        assert_eq!(grammar.market("SBER"), Market::Spot);
        assert_eq!(grammar.market("SiZ6"), Market::Spot);
    }

    #[test]
    fn what_is_shown_is_the_venue_spelling() {
        assert_eq!(Grammar.display("sber"), "SBER");
        assert_eq!(Grammar.display("SiZ6"), "SiZ6");
        assert_eq!(Grammar.display("92F7"), "92F7");
        // The text a person types is trimmed where it becomes an id, as for every venue.
        assert_eq!(DataSource::Bcs.display_symbol(" sber "), "SBER");
        assert_eq!(DataSource::Bcs.display_symbol(" SiZ6 "), "SiZ6");
    }

    #[test]
    fn the_ticker_is_the_asset_and_names_no_pair() {
        assert_eq!(Grammar.base_asset("SiZ6"), "SiZ6");
        assert_eq!(Grammar.base_asset("sber"), "SBER");
        assert_eq!(Grammar.quote_asset("SBER"), None);
        assert_eq!(Grammar.split_pair("SBER"), None);
        assert_eq!(Grammar.split_pair("SBERUSD"), None);
        assert_eq!(DataSource::Bcs.quote_asset("SBER"), None);
        assert_eq!(DataSource::Bcs.base_asset(" SiZ6 "), "SiZ6");
        assert_eq!(DataSource::Bcs.base_asset(" sber "), "SBER");
    }
}
