//! BCS Trade API's ids are MOEX's own: `SBER`, `GAZP`, `SRZ5`, `SiZ6`. Unlike ISS, BCS tells its
//! FORTS codes apart by case (`SiZ6` is not `SIZ6`), so an id is kept exactly as it was typed and
//! is asked for that way. A ticker is the asset itself: BCS names no pair, so there is no quote to
//! take out of one.

use super::SymbolGrammar;

pub struct Grammar;

impl SymbolGrammar for Grammar {
    /// Kept as typed: the venue's FORTS codes are case-sensitive.
    fn id(&self, symbol: &str) -> String {
        symbol.to_owned()
    }

    /// `SiZ6` and `SIZ6` are two contracts on BCS, so nothing is filed together by case.
    fn folds_case(&self) -> bool {
        false
    }

    fn display(&self, symbol: &str) -> String {
        symbol.to_uppercase()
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DataSource;
    use crate::exchange::Market;

    #[test]
    fn a_ticker_keeps_the_case_it_was_typed_in() {
        for typed in ["sber", "SBER", " Sber "] {
            assert_eq!(Grammar.id(typed.trim()), typed.trim(), "{typed}");
        }
        // A FORTS code is case-sensitive, so its id is not folded to capitals.
        assert_eq!(Grammar.id("SiZ6"), "SiZ6");
        assert_ne!(Grammar.id("SiZ6"), Grammar.id("SIZ6"));
        // What is shown is upper case all the same.
        assert_eq!(Grammar.display("SiZ6"), "SIZ6");
        assert_eq!(Grammar.display("sber"), "SBER");
        let grammar = crate::market::grammar::of(DataSource::Bcs);
        assert!(!grammar.folds_case());
        assert_eq!(grammar.market("SBER"), Market::Spot);
        assert_eq!(grammar.market("SiZ6"), Market::Spot);
    }

    #[test]
    fn the_ticker_is_the_asset_and_names_no_pair() {
        assert_eq!(Grammar.base_asset("SiZ6"), "SiZ6");
        assert_eq!(Grammar.base_asset("sber"), "sber");
        assert_eq!(Grammar.quote_asset("SBER"), None);
        assert_eq!(Grammar.split_pair("SBER"), None);
        assert_eq!(Grammar.split_pair("SBERUSD"), None);
        assert_eq!(DataSource::Bcs.quote_asset("SBER"), None);
        assert_eq!(DataSource::Bcs.base_asset(" SiZ6 "), "SiZ6");
        assert_eq!(DataSource::Bcs.display_symbol(" sber "), "SBER");
    }
}
