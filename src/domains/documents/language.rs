//! The language a document is written in, guessed from its transcript with
//! `whatlang` (trigram statistics and scripts, pure Rust, no model file), as
//! an ISO 639-1 code (`"fr"`, `"en"`...).
//!
//! On `fyde-lab/dataset-public`'s 1,008 transcripts (30 languages), this
//! names a language for 92 % of them and gets 96 % of those right
//! ([`MIN_CONFIDENCE`]); the rest are mostly OCR noise and short or
//! bilingual documents, which get `None` rather than a guess.

use whatlang::Lang;

/// Only the start of a long transcript is read: a few pages settle the
/// language, and detection time grows with the text.
const SAMPLE_CHARS: usize = 8_000;

/// Below this many letters there's too little text to tell (a scan with a
/// few words in its text layer, a form of numbers and boxes).
const MIN_LETTERS: usize = 20;

/// `whatlang`'s confidence (0–1) under which [`detect`] says `None`. 0.5
/// keeps 92 % of dataset-public's documents at 96 % accuracy; its own
/// "reliable" bar (0.9) would keep 86 % at 98 %.
const MIN_CONFIDENCE: f64 = 0.5;

/// The ISO 639-1 code of the language `text` is written in, `None` when
/// there's too little text or the guess isn't confident enough.
pub(crate) fn detect(text: &str) -> Option<&'static str> {
    let sample = match text.char_indices().nth(SAMPLE_CHARS) {
        Some((end, _)) => &text[..end],
        None => text,
    };
    if sample.chars().filter(|c| c.is_alphabetic()).count() < MIN_LETTERS {
        return None;
    }
    let info = whatlang::detect(sample)?;
    (info.confidence() >= MIN_CONFIDENCE).then(|| iso_639_1(info.lang()))
}

/// `whatlang`'s ISO 639-3 language as ISO 639-1. Exhaustive on purpose: a
/// `whatlang` bump adding a language fails to build until it's mapped here.
fn iso_639_1(lang: Lang) -> &'static str {
    match lang {
        Lang::Epo => "eo",
        Lang::Eng => "en",
        Lang::Rus => "ru",
        Lang::Cmn => "zh",
        Lang::Spa => "es",
        Lang::Por => "pt",
        Lang::Ita => "it",
        Lang::Ben => "bn",
        Lang::Fra => "fr",
        Lang::Deu => "de",
        Lang::Ukr => "uk",
        Lang::Kat => "ka",
        Lang::Ara => "ar",
        Lang::Hin => "hi",
        Lang::Jpn => "ja",
        Lang::Heb => "he",
        Lang::Yid => "yi",
        Lang::Pol => "pl",
        Lang::Amh => "am",
        Lang::Jav => "jv",
        Lang::Kor => "ko",
        Lang::Nob => "nb",
        Lang::Dan => "da",
        Lang::Swe => "sv",
        Lang::Fin => "fi",
        Lang::Tur => "tr",
        Lang::Nld => "nl",
        Lang::Hun => "hu",
        Lang::Ces => "cs",
        Lang::Ell => "el",
        Lang::Bul => "bg",
        Lang::Bel => "be",
        Lang::Mar => "mr",
        Lang::Kan => "kn",
        Lang::Ron => "ro",
        Lang::Slv => "sl",
        Lang::Hrv => "hr",
        Lang::Srp => "sr",
        Lang::Mkd => "mk",
        Lang::Lit => "lt",
        Lang::Lav => "lv",
        Lang::Est => "et",
        Lang::Tam => "ta",
        Lang::Vie => "vi",
        Lang::Urd => "ur",
        Lang::Tha => "th",
        Lang::Guj => "gu",
        Lang::Uzb => "uz",
        Lang::Pan => "pa",
        Lang::Aze => "az",
        Lang::Ind => "id",
        Lang::Tel => "te",
        Lang::Pes => "fa",
        Lang::Mal => "ml",
        Lang::Ori => "or",
        Lang::Mya => "my",
        Lang::Nep => "ne",
        Lang::Sin => "si",
        Lang::Khm => "km",
        Lang::Tuk => "tk",
        Lang::Aka => "ak",
        Lang::Zul => "zu",
        Lang::Sna => "sn",
        Lang::Afr => "af",
        Lang::Lat => "la",
        Lang::Slk => "sk",
        Lang::Cat => "ca",
        Lang::Tgl => "tl",
        Lang::Hye => "hy",
        Lang::Cym => "cy",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_the_language_of_a_document() {
        let cases = [
            (
                "fr",
                "Facture n° F-2024-118. Nous vous remercions de votre commande. \
                 Le montant total est à régler avant le 12 avril 2024 par virement.",
            ),
            (
                "en",
                "Invoice number 2024-118. Thank you very much for your order. \
                 The total amount of this invoice is due before the twelfth of \
                 April, and should be paid by bank transfer to the account below.",
            ),
            (
                "de",
                "Rechnung Nr. 2024-118. Vielen Dank für Ihre Bestellung. Der \
                 Gesamtbetrag ist bis zum 12. April 2024 per Überweisung zu zahlen.",
            ),
            (
                "ja",
                "請求書番号 2024-118。ご注文いただきありがとうございます。\
                 合計金額は2024年4月12日までに銀行振込でお支払いください。",
            ),
        ];
        for (expected, text) in cases {
            assert_eq!(detect(text), Some(expected), "{text}");
        }
    }

    #[test]
    fn says_nothing_about_too_little_text() {
        assert_eq!(detect(""), None);
        assert_eq!(detect("   \n\n  "), None);
        assert_eq!(detect("Total 45,60 € 12/04/2024"), None);
        assert_eq!(detect("1234 5678 9012 3456 7890 1234 5678 9012"), None);
    }

    #[test]
    fn reads_only_the_start_of_a_long_text() {
        let french = "Le contrat est conclu pour une durée de trois ans. ".repeat(200);
        let english = "The contract is concluded for a term of three years. ".repeat(2_000);
        assert_eq!(detect(&format!("{french}{english}")), Some("fr"));
    }

    #[test]
    fn cuts_the_sample_on_a_character_boundary() {
        let text = "é".repeat(SAMPLE_CHARS + 10);
        // Must not panic slicing inside a two-byte character.
        let _ = detect(&text);
    }
}
