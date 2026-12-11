//! BCS Trade API's ids are MOEX's own: `SBER`, `GAZP`, `SRZ6`, `SiZ6`. Unlike ISS, BCS tells its
//! FORTS codes apart by case (`SiZ6` is not `SIZ6`, and the live catalog returns it spelled with a
//! lowercase `i`), so a mixed-case contract is kept as typed while every ordinary ticker is filed
//! in capitals. A ticker is the asset itself: BCS names no pair, so there is no quote to take out
//! of one.

use super::SymbolGrammar;

pub struct Grammar;

impl SymbolGrammar for Grammar {
    /// A FORTS code keeps its case (`SiZ6`, `EuZ6`); anything else is a MOEX ticker and is written
    /// in capitals (`sber`, `Sber` → `SBER`). A code is recognized by its shape: a capital, a
    /// lowercase, then nothing lowercase — `SiZ6` fits, `Sber` does not.
    fn id(&self, symbol: &str) -> String {
        if keeps_its_case(symbol) {
            symbol.to_owned()
        } else {
            symbol.to_uppercase()
        }
    }

    /// `SiZ6` and `SIZ6` are two contracts on BCS, so nothing is filed together by case.
    fn folds_case(&self) -> bool {
        false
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

/// Whether `symbol` is a FORTS code the venue spells in mixed case: a capital, a lowercase and no
/// other lowercase letter (`SiZ6`, `EuZ6`). Every other ticker is a MOEX one, filed in capitals.
fn keeps_its_case(symbol: &str) -> bool {
    matches!(
        symbol.as_bytes(),
        [first, second, rest @ ..]
            if first.is_ascii_uppercase()
                && second.is_ascii_lowercase()
                && rest.iter().all(|byte| !byte.is_ascii_lowercase())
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
        assert_ne!(Grammar.id("SiZ6"), Grammar.id("SIZ6"));
        // `BRZ6` is already written as the venue writes it.
        assert_eq!(Grammar.id("BRZ6"), "BRZ6");
        // A digit-led contract has no case to keep and is left as it is.
        assert_eq!(Grammar.id("92F7"), "92F7");
        // The one place a saved market is filed: the slug and the id.
        assert_eq!(InstrumentId::new(DataSource::Bcs, "sber").key(), "BCS:SBER");
        assert_eq!(InstrumentId::new(DataSource::Bcs, "SiZ6").key(), "BCS:SiZ6");
        let grammar = crate::market::grammar::of(DataSource::Bcs);
        assert!(!grammar.folds_case());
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
