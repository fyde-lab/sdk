//! The currencies amounts are read in: every ISO 4217 code, and the
//! symbols and names English and French documents write them with.

/// Every active ISO 4217 currency, with how many digits its minor unit has
/// (2 for most, 0 for the yen or the CFA francs, 3 for the dinars of
/// Kuwait or Tunisia). Funds and units of account (`CLF`, `UYI`, `XDR`...)
/// aren't money anyone is paid in.
pub(super) const CODES: &[(&str, u32)] = &[
    ("AED", 2),
    ("AFN", 2),
    ("ALL", 2),
    ("AMD", 2),
    ("AOA", 2),
    ("ARS", 2),
    ("AUD", 2),
    ("AWG", 2),
    ("AZN", 2),
    ("BAM", 2),
    ("BBD", 2),
    ("BDT", 2),
    ("BGN", 2),
    ("BHD", 3),
    ("BIF", 0),
    ("BMD", 2),
    ("BND", 2),
    ("BOB", 2),
    ("BRL", 2),
    ("BSD", 2),
    ("BTN", 2),
    ("BWP", 2),
    ("BYN", 2),
    ("BZD", 2),
    ("CAD", 2),
    ("CDF", 2),
    ("CHF", 2),
    ("CLP", 0),
    ("CNY", 2),
    ("COP", 2),
    ("CRC", 2),
    ("CUP", 2),
    ("CVE", 2),
    ("CZK", 2),
    ("DJF", 0),
    ("DKK", 2),
    ("DOP", 2),
    ("DZD", 2),
    ("EGP", 2),
    ("ERN", 2),
    ("ETB", 2),
    ("EUR", 2),
    ("FJD", 2),
    ("FKP", 2),
    ("GBP", 2),
    ("GEL", 2),
    ("GHS", 2),
    ("GIP", 2),
    ("GMD", 2),
    ("GNF", 0),
    ("GTQ", 2),
    ("GYD", 2),
    ("HKD", 2),
    ("HNL", 2),
    ("HTG", 2),
    ("HUF", 2),
    ("IDR", 2),
    ("ILS", 2),
    ("INR", 2),
    ("IQD", 3),
    ("IRR", 2),
    ("ISK", 0),
    ("JMD", 2),
    ("JOD", 3),
    ("JPY", 0),
    ("KES", 2),
    ("KGS", 2),
    ("KHR", 2),
    ("KMF", 0),
    ("KPW", 2),
    ("KRW", 0),
    ("KWD", 3),
    ("KYD", 2),
    ("KZT", 2),
    ("LAK", 2),
    ("LBP", 2),
    ("LKR", 2),
    ("LRD", 2),
    ("LSL", 2),
    ("LYD", 3),
    ("MAD", 2),
    ("MDL", 2),
    ("MGA", 2),
    ("MKD", 2),
    ("MMK", 2),
    ("MNT", 2),
    ("MOP", 2),
    ("MRU", 2),
    ("MUR", 2),
    ("MVR", 2),
    ("MWK", 2),
    ("MXN", 2),
    ("MYR", 2),
    ("MZN", 2),
    ("NAD", 2),
    ("NGN", 2),
    ("NIO", 2),
    ("NOK", 2),
    ("NPR", 2),
    ("NZD", 2),
    ("OMR", 3),
    ("PAB", 2),
    ("PEN", 2),
    ("PGK", 2),
    ("PHP", 2),
    ("PKR", 2),
    ("PLN", 2),
    ("PYG", 0),
    ("QAR", 2),
    ("RON", 2),
    ("RSD", 2),
    ("RUB", 2),
    ("RWF", 0),
    ("SAR", 2),
    ("SBD", 2),
    ("SCR", 2),
    ("SDG", 2),
    ("SEK", 2),
    ("SGD", 2),
    ("SHP", 2),
    ("SLE", 2),
    ("SOS", 2),
    ("SRD", 2),
    ("SSP", 2),
    ("STN", 2),
    ("SVC", 2),
    ("SYP", 2),
    ("SZL", 2),
    ("THB", 2),
    ("TJS", 2),
    ("TMT", 2),
    ("TND", 3),
    ("TOP", 2),
    ("TRY", 2),
    ("TTD", 2),
    ("TWD", 2),
    ("TZS", 2),
    ("UAH", 2),
    ("UGX", 0),
    ("USD", 2),
    ("UYU", 2),
    ("UZS", 2),
    ("VES", 2),
    ("VND", 0),
    ("VUV", 0),
    ("WST", 2),
    ("XAF", 0),
    ("XCD", 2),
    ("XCG", 2),
    ("XOF", 0),
    ("XPF", 0),
    ("YER", 2),
    ("ZAR", 2),
    ("ZMW", 2),
    ("ZWG", 2),
];

/// Symbols and abbreviations, matched case-sensitively: lowercased, short
/// ones ("da", "dt") are everyday words. A space in one matches an
/// optional space ("$ CA" also reads "$CA").
pub(super) const SYMBOLS: &[(&str, &str)] = &[
    ("€", "EUR"),
    ("$", "USD"),
    ("US$", "USD"),
    ("$ US", "USD"),
    ("C$", "CAD"),
    ("CA$", "CAD"),
    ("CAN$", "CAD"),
    ("$ CA", "CAD"),
    ("$ CAN", "CAD"),
    ("A$", "AUD"),
    ("AU$", "AUD"),
    ("$ AU", "AUD"),
    ("NZ$", "NZD"),
    ("$ NZ", "NZD"),
    ("S$", "SGD"),
    ("HK$", "HKD"),
    ("£", "GBP"),
    ("¥", "JPY"),
    ("₹", "INR"),
    ("Rs", "INR"),
    ("Rs.", "INR"),
    ("₦", "NGN"),
    ("₵", "GHS"),
    ("GH₵", "GHS"),
    ("₱", "PHP"),
    ("KSh", "KES"),
    ("Fr", "CHF"),
    ("Fr.", "CHF"),
    ("fr.", "CHF"),
    ("FCFA", "XOF"),
    ("F CFA", "XOF"),
    ("CFA", "XOF"),
    ("F CFP", "XPF"),
    ("CFP", "XPF"),
    ("DH", "MAD"),
    ("Dhs", "MAD"),
    ("DA", "DZD"),
    ("DT", "TND"),
];

/// Currency names, in English and French, matched case-insensitively.
pub(super) const NAMES: &[(&str, &str)] = &[
    ("eur", "EUR"),
    ("euro", "EUR"),
    ("euros", "EUR"),
    ("euro(s)", "EUR"),
    ("dollar", "USD"),
    ("dollars", "USD"),
    ("dollar(s)", "USD"),
    ("us dollars", "USD"),
    ("dollars us", "USD"),
    ("dollars américains", "USD"),
    ("canadian dollars", "CAD"),
    ("dollars canadiens", "CAD"),
    ("australian dollars", "AUD"),
    ("dollars australiens", "AUD"),
    ("pound", "GBP"),
    ("pounds", "GBP"),
    ("pounds sterling", "GBP"),
    ("sterling", "GBP"),
    ("livre sterling", "GBP"),
    ("livres sterling", "GBP"),
    ("swiss francs", "CHF"),
    ("franc suisse", "CHF"),
    ("francs suisses", "CHF"),
    ("franc cfa", "XOF"),
    ("francs cfa", "XOF"),
    ("franc cfp", "XPF"),
    ("francs cfp", "XPF"),
    ("dirham", "MAD"),
    ("dirhams", "MAD"),
    ("dinar algérien", "DZD"),
    ("dinars algériens", "DZD"),
    ("dinar tunisien", "TND"),
    ("dinars tunisiens", "TND"),
    ("gourde", "HTG"),
    ("gourdes", "HTG"),
    ("yen", "JPY"),
    ("rupee", "INR"),
    ("rupees", "INR"),
    ("roupie", "INR"),
    ("roupies", "INR"),
    ("rand", "ZAR"),
    ("rands", "ZAR"),
    ("naira", "NGN"),
    ("cedi", "GHS"),
    ("cedis", "GHS"),
];

/// The markers a bare "$" or "dollar" is: the US dollar, unless the amount
/// is written the French way ("12,50 $"), as in Quebec, then the Canadian.
pub(super) const DOLLARS: &[&str] = &["$", "dollar", "dollars", "dollar(s)"];

/// `code`'s minor unit digits, `None` for no currency of [`CODES`].
pub(super) fn exponent(code: &str) -> Option<u32> {
    CODES
        .iter()
        .find(|(c, _)| *c == code)
        .map(|&(_, exponent)| exponent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_iso_4217_codes_listed_once_in_order() {
        for pair in CODES.windows(2) {
            assert!(pair[0].0 < pair[1].0, "{:?}", pair);
        }
        for (code, exponent) in CODES {
            assert!(code.len() == 3 && code.chars().all(|c| c.is_ascii_uppercase()));
            assert!([0, 2, 3].contains(exponent), "{code}");
        }
    }

    #[test]
    fn every_symbol_and_name_is_a_listed_currency() {
        for (marker, code) in SYMBOLS.iter().chain(NAMES) {
            assert!(exponent(code).is_some(), "{marker} → {code}");
        }
        assert!(exponent("CAD").is_some());
        for dollar in DOLLARS {
            assert!(
                SYMBOLS
                    .iter()
                    .chain(NAMES)
                    .any(|(marker, _)| marker == dollar)
            );
        }
    }
}
