//! MOEX's ids are the ISS `SECID`s: `SBER`, `GAZP`, `IMOEX`, `SiZ6`. They are filed and asked for
//! in capitals, and a `SECID` is the asset itself: MOEX writes no pair, so there is no quote to
//! take out of one.

use super::SymbolGrammar;

pub struct Grammar;

impl SymbolGrammar for Grammar {
    fn id(&self, symbol: &str) -> String {
        symbol.to_uppercase()
    }

    fn base_asset(&self, symbol: &str) -> String {
        // The SECID is the asset itself.
        self.id(symbol)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DataSource;
    use crate::exchange::Market;

    #[test]
    fn a_secid_is_one_market_however_it_is_typed() {
        for typed in ["sber", "SBER", " Sber "] {
            assert_eq!(Grammar.id(typed.trim()), "SBER", "{typed}");
        }
        assert_eq!(Grammar.id("siz6"), "SIZ6");
        assert_eq!(Grammar.display("gazp"), "GAZP");
        // The one match on a venue names MOEX by this grammar, and MOEX reads its SECIDs in any case.
        let grammar = crate::market::grammar::of(DataSource::Moex);
        assert!(grammar.folds_case());
        assert_eq!(grammar.market("SBER"), Market::Spot);
    }

    #[test]
    fn the_secid_is_the_asset_and_names_no_quote() {
        assert_eq!(Grammar.base_asset("sber"), "SBER");
        assert_eq!(Grammar.quote_asset("SBER"), None);
        assert_eq!(DataSource::Moex.quote_asset("SiZ6"), None);
        assert_eq!(DataSource::Moex.base_asset(" sber "), "SBER");
        assert_eq!(DataSource::Moex.display_symbol(" sber "), "SBER");
    }
}
