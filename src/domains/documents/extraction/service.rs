use std::collections::{BTreeMap, HashSet};
use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex, PoisonError};

use async_trait::async_trait;
use regex::Regex;

use super::super::DocumentType;
use super::super::attributes::Attribute;
use super::super::gliner::{Label, Span, SpanFinder};
use super::{EXTRACTION_RETRY_AFTER, Service, currency};
use crate::{ErrorContext as _, Result};

// The labels, decoys, descriptions, thresholds and selection rules below
// are the ones tuned in the `attributes` repository's `pocs/gliner2`
// (`configs/best_fr_statements.json` for French documents,
// `configs/best_en.json` for the others): change them only by tuning them
// again there.

/// Spans scoring lower are ignored, for a label not tuned otherwise.
/// GLiNER's default is 0.5; this one keeps weaker candidates since only
/// one value per attribute is kept anyway.
const THRESHOLD: f32 = 0.3;

/// The threshold of a label never extracted, but still asked for: which
/// labels are asked for changes the scores of every one.
const NEVER: f32 = f32::INFINITY;

/// Attribute values sit at the top of documents; reading further only costs
/// time.
const MAX_WORDS: usize = 1200;

/// The currency of an amount written without one in a document that writes
/// none anywhere (see [`document_currency`]): the documents read are mostly
/// French.
const DEFAULT_CURRENCY: &str = "EUR";

/// The language a document's thresholds and descriptions are tuned for.
/// Labels and decoys are the same, in English, whatever the document's
/// language, so extraction works for documents in any.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Language {
    French,
    /// Any other language, or an unknown one.
    English,
}

impl Language {
    /// The tuning for a document written in `language` (ISO 639-1, see
    /// `documents::language`): English, the fallback, unless it's French.
    fn of(language: Option<&str>) -> Self {
        match language {
            Some("fr") => Self::French,
            _ => Self::English,
        }
    }
}

/// How a label is asked for in the documents of one [`Language`].
#[derive(Debug, Clone, Copy, PartialEq)]
struct Tuning {
    /// Its spans scoring lower are ignored.
    threshold: f32,
    /// What it means, sent to GLiNER2 along with it.
    description: Option<&'static str>,
}

/// A label GLiNER2 is asked for, a target's or a decoy's: a short entity
/// type works better than a sentence.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Asked {
    label: &'static str,
    french: Tuning,
    english: Tuning,
}

const fn asked(label: &'static str) -> Asked {
    let tuning = Tuning {
        threshold: THRESHOLD,
        description: None,
    };
    Asked {
        label,
        french: tuning,
        english: tuning,
    }
}

impl Asked {
    /// Its spans need `french` in French documents, `english` in others.
    const fn thresholds(mut self, french: f32, english: f32) -> Self {
        self.french.threshold = french;
        self.english.threshold = english;
        self
    }

    /// It's described as `description` in documents of any language.
    const fn described(self, description: &'static str) -> Self {
        self.described_in_french(description)
            .described_in_english(description)
    }

    const fn described_in_french(mut self, description: &'static str) -> Self {
        self.french.description = Some(description);
        self
    }

    const fn described_in_english(mut self, description: &'static str) -> Self {
        self.english.description = Some(description);
        self
    }

    fn tuning(&self, language: Language) -> Tuning {
        match language {
            Language::French => self.french,
            Language::English => self.english,
        }
    }
}

/// What an attribute's span is parsed as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// An [`Attribute::Amount`], in the currency it's written in.
    Amount,
    /// An [`Attribute::Date`].
    Date,
    /// A month or a date range, stored as two [`Attribute::Date`]s,
    /// `{name}_start` and `{name}_end`.
    Period,
    /// An [`Attribute::Integer`] year.
    Year,
    /// An [`Attribute::String`], the span's text.
    Text,
}

/// Which of an attribute's spans is its value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    /// The best-scored one.
    Best,
    /// Of an amount or a year, the largest of its spans above its
    /// threshold, still free when its best one comes (an invoice's total,
    /// next to the subtotals and taxes it adds up).
    Largest,
    /// Likewise, the smallest (a tax notice's income year, next to the
    /// year it's issued in).
    Smallest,
}

/// An attribute looked for.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Target {
    /// The name its value is stored under, or the prefix of its two names
    /// for a [`Kind::Period`]: each a default attribute definition (see
    /// `attributes::default_attributes`) where one fits, with the type
    /// `kind` gives it.
    name: &'static str,
    kind: Kind,
    asked: Asked,
    /// A [`Kind::Text`] span reading as only this or its label is no value
    /// but a caption ("Employer" for "employer company name").
    caption: &'static str,
    pick: Pick,
}

const fn target(name: &'static str, kind: Kind, label: &'static str) -> Target {
    Target {
        name,
        kind,
        asked: asked(label),
        caption: label,
        pick: Pick::Best,
    }
}

impl Target {
    const fn thresholds(mut self, french: f32, english: f32) -> Self {
        self.asked = self.asked.thresholds(french, english);
        self
    }

    const fn described(mut self, description: &'static str) -> Self {
        self.asked = self.asked.described(description);
        self
    }

    const fn described_in_english(mut self, description: &'static str) -> Self {
        self.asked = self.asked.described_in_english(description);
        self
    }

    const fn caption(mut self, caption: &'static str) -> Self {
        self.caption = caption;
        self
    }

    const fn pick(mut self, pick: Pick) -> Self {
        self.pick = pick;
        self
    }

    /// `raw` (a span's whitespace-collapsed text) as this target's value,
    /// `None` if it doesn't read as its kind or is only its caption. An
    /// amount written without a currency is in `currency`.
    fn value(&self, raw: &str, currency: &'static str) -> Option<Value> {
        let letters = |s: &str| -> String {
            s.chars()
                .filter(|c| c.is_alphanumeric())
                .flat_map(char::to_lowercase)
                .collect()
        };
        if self.kind == Text
            && [self.asked.label, self.caption]
                .iter()
                .any(|caption| letters(caption) == letters(raw))
        {
            return None;
        }
        Value::parse(self.kind, raw, currency)
    }
}

/// Asked for alongside the attributes but never reported: look-alikes (an
/// id, a company's share capital) that GLiNER would otherwise take for an
/// attribute. Taking their span first keeps it from being one.
const DECOYS: &[Asked] = &[
    asked("share capital"),
    asked("VAT number"),
    asked("company registration number"),
    asked("social security number"),
    asked("reference number"),
    asked("rate"),
];

/// What to look for in the documents of a type.
#[derive(Debug)]
struct Class {
    targets: &'static [Target],
    /// Look-alikes specific to the type, asked for on top of [`DECOYS`].
    decoys: &'static [Asked],
}

impl Class {
    /// Every label GLiNER is asked for: the targets', in order (so a span's
    /// label index is its target's), then the decoys'.
    fn asked(&self) -> impl Iterator<Item = &Asked> {
        self.targets
            .iter()
            .map(|target| &target.asked)
            .chain(DECOYS)
            .chain(self.decoys)
    }

    /// The labels asked for, described as in `language`.
    fn labels(&self, language: Language) -> Vec<Label> {
        self.asked()
            .map(|asked| Label {
                name: asked.label.to_string(),
                description: asked.tuning(language).description.map(str::to_string),
            })
            .collect()
    }

    /// The lowest of the labels' thresholds in `language`: no span scoring
    /// lower is ever used.
    fn threshold(&self, language: Language) -> f32 {
        self.asked()
            .map(|asked| asked.tuning(language).threshold)
            .fold(THRESHOLD, f32::min)
    }
}

use Kind::{Amount, Date, Period, Text, Year};

const INVOICE: Class = Class {
    targets: &[
        target("issuer", Text, "supplier")
            .thresholds(0.55, 0.55)
            .described_in_english("the seller, not the customer"),
        target("reference", Text, "invoice number")
            .thresholds(0.8, 0.8)
            .described_in_english("the invoice's own number"),
        target("issued_on", Date, "invoice date")
            .thresholds(0.75, 0.3)
            .described_in_english("date the invoice was issued"),
        target("total_amount", Amount, "total amount including tax")
            .thresholds(0.6, 0.5)
            .described_in_english("final total to pay, tax included")
            .pick(Pick::Largest),
    ],
    decoys: &[
        asked("customer").described_in_english("the buyer the invoice is addressed to"),
        asked("insurer").described_in_english("an insurance company mentioned, not the seller"),
        asked("late payment fee").described_in_english("penalty charged for paying late"),
    ],
};
const PAYSLIP: Class = Class {
    targets: &[
        target("employer", Text, "employer company name")
            .thresholds(0.7, 0.7)
            .caption("employer"),
        target("period", Period, "pay period").thresholds(0.1, 0.1),
        target("gross_pay", Amount, "gross salary").thresholds(0.65, 0.65),
        target("net_pay", Amount, "net pay").thresholds(0.45, 0.45),
    ],
    decoys: &[
        asked("base salary"),
        asked("employee"),
        asked("job title"),
        asked("social contribution"),
        asked("contribution fund"),
        asked("social security ceiling"),
        asked("year-to-date total").thresholds(0.5, 0.5),
    ],
};
const TAX_NOTICE: Class = Class {
    targets: &[
        target("tax_year", Year, "income year")
            .thresholds(THRESHOLD, 0.95)
            .pick(Pick::Smallest),
        target("reference_tax_income", Amount, "reference taxable income"),
        target("tax_amount", Amount, "amount of your tax").thresholds(0.8, 0.55),
    ],
    decoys: &[asked("fine amount"), asked("property tax amount")],
};
/// Tuned on French statements only: English ones get the default
/// thresholds.
const STATEMENT: Class = Class {
    targets: &[
        target("bank", Text, "bank").thresholds(0.85, THRESHOLD),
        target("statement_date", Date, "statement date").thresholds(NEVER, THRESHOLD),
        target("balance", Amount, "new balance").thresholds(0.65, THRESHOLD),
    ],
    decoys: &[
        asked("previous balance"),
        asked("account number"),
        asked("transaction amount"),
        asked("total of transactions"),
    ],
};
const HEALTH_REIMBURSEMENT: Class = Class {
    targets: &[
        target("insurer", Text, "health insurer"),
        target("care_date", Date, "date of care"),
        target("reimbursed_amount", Amount, "total reimbursed"),
    ],
    decoys: &[],
};
const DONATION: Class = Class {
    targets: &[
        target("organization", Text, "charity").thresholds(THRESHOLD, 0.95),
        target("donation_date", Date, "donation date").thresholds(THRESHOLD, 0.85),
        target("donation_amount", Amount, "donation amount").thresholds(THRESHOLD, 0.5),
    ],
    decoys: &[],
};
const GENERIC: Class = Class {
    targets: &[
        target("issuer", Text, "issuing organization")
            .thresholds(NEVER, 0.95)
            .described(
                "the company, administration or organization that issued the document, not its recipient",
            ),
        target("document_date", Date, "document date")
            .thresholds(0.95, NEVER)
            .described("the date the document was issued"),
        target("amount", Amount, "amount")
            .thresholds(NEVER, NEVER)
            .described("the document's main amount"),
    ],
    decoys: &[asked("recipient"), asked("customer number")],
};

/// What to look for in a document of type `r#type`. `doc-ai-poc` chose by
/// category instead, which documents no longer have: its local tax, rent
/// and benefits classes have no type of their own, so such documents get
/// their type's (a local tax notice is a [`DocumentType::TaxNotice`], a
/// rent receipt a [`DocumentType::Receipt`]) or the generic one.
fn class(r#type: Option<DocumentType>) -> &'static Class {
    match r#type {
        Some(DocumentType::Invoice | DocumentType::Receipt) => &INVOICE,
        Some(DocumentType::Payslip) => &PAYSLIP,
        Some(DocumentType::TaxNotice) => &TAX_NOTICE,
        Some(DocumentType::Statement) => &STATEMENT,
        Some(DocumentType::ReimbursementStatement) => &HEALTH_REIMBURSEMENT,
        // Donation receipts are tax certificates: the reduction they open.
        Some(DocumentType::TaxCertificate) => &DONATION,
        _ => &GENERIC,
    }
}

/// The default [`Service`], finding spans with GLiNER.
pub(super) struct Extractor {
    spans: Arc<dyn SpanFinder>,
    /// When finding spans last failed (see [`EXTRACTION_RETRY_AFTER`]).
    failed_at: Mutex<Option<tokio::time::Instant>>,
}

impl Extractor {
    pub(super) fn new(spans: Arc<dyn SpanFinder>) -> Self {
        Self {
            spans,
            failed_at: Mutex::new(None),
        }
    }

    fn failed_at(&self) -> std::sync::MutexGuard<'_, Option<tokio::time::Instant>> {
        self.failed_at
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }
}

#[async_trait]
impl Service for Extractor {
    async fn extract(
        &self,
        transcript: &str,
        r#type: Option<DocumentType>,
        language: Option<String>,
    ) -> Result<BTreeMap<String, Attribute>> {
        if self
            .failed_at()
            .is_some_and(|at| at.elapsed() < EXTRACTION_RETRY_AFTER)
        {
            tracing::debug!("not extracting attributes, the GLiNER model failed recently");
            return Ok(BTreeMap::new());
        }

        let class = class(r#type);
        let language = Language::of(language.as_deref());
        let spans = match self
            .spans
            .spans(
                transcript.to_string(),
                class.labels(language),
                class.threshold(language),
                MAX_WORDS,
            )
            .await
        {
            Ok(spans) => spans,
            Err(err) => {
                *self.failed_at() = Some(tokio::time::Instant::now());
                return Err(err).context("failed to look for attribute values with GLiNER");
            }
        };
        Ok(attributes(transcript, class, language, spans))
    }
}

/// A span's value, parsed as its target's [`Kind`].
#[derive(Debug, Clone, PartialEq)]
enum Value {
    Amount {
        minor_units: i64,
        /// An ISO 4217 code.
        currency: &'static str,
    },
    Date(String),
    Period {
        start: String,
        end: String,
    },
    Year(u32),
    Text(String),
}

impl Value {
    /// `raw` (a span's whitespace-collapsed text) parsed as `kind`, `None`
    /// if it doesn't read as one. An amount written without a currency is
    /// in `currency`.
    fn parse(kind: Kind, raw: &str, currency: &'static str) -> Option<Self> {
        Some(match kind {
            Amount => {
                let (minor_units, currency) = parse_amount(raw, currency)?;
                Self::Amount {
                    minor_units,
                    currency,
                }
            }
            Date => Self::Date(parse_date(raw)?),
            Period => {
                let (start, end) = parse_period(raw)?;
                Self::Period { start, end }
            }
            Year => Self::Year(parse_year(raw)?),
            Text => Self::Text(raw.to_string()),
        })
    }

    /// An amount's minor units or a year, to compare for [`Pick`].
    fn number(&self) -> Option<i64> {
        match self {
            Self::Amount { minor_units, .. } => Some(*minor_units),
            Self::Year(year) => Some(i64::from(*year)),
            Self::Date(_) | Self::Period { .. } | Self::Text(_) => None,
        }
    }

    /// The attributes this value is stored as under `name`: a period as its
    /// `{name}_start` and `{name}_end` dates.
    fn into_attributes(self, name: &str) -> Vec<(String, Attribute)> {
        match self {
            Self::Amount {
                minor_units,
                currency,
            } => vec![(
                name.to_string(),
                Attribute::Amount {
                    minor_units,
                    currency: currency.to_string(),
                },
            )],
            Self::Date(date) => vec![(name.to_string(), Attribute::Date(date))],
            Self::Period { start, end } => vec![
                (format!("{name}_start"), Attribute::Date(start)),
                (format!("{name}_end"), Attribute::Date(end)),
            ],
            Self::Year(year) => vec![(name.to_string(), Attribute::Integer(i64::from(year)))],
            Self::Text(text) => vec![(name.to_string(), Attribute::String(text))],
        }
    }
}

/// The value GLiNER found in `text` for each of `class`'s targets, as
/// attributes. Spans scoring under their label's threshold in `language`
/// are dropped, then, best first, a span overlapping one already taken (a
/// decoy's included) is (GLiNER's flat decoding), so one piece of text is
/// never two attributes; so is a span that doesn't read as its target's
/// value (see [`Target::value`]), without taking its text. A target's
/// value is its best span's, or for a [`Pick::Largest`] or
/// [`Pick::Smallest`] one, the largest or smallest of its spans still free
/// then. A span outside `text`, or not on its character boundaries, is
/// ignored. An amount written without a currency is in the one `text`
/// writes the most (see [`document_currency`]).
fn attributes(
    text: &str,
    class: &Class,
    language: Language,
    mut spans: Vec<Span>,
) -> BTreeMap<String, Attribute> {
    // Stable: equal scores keep GLiNER's order.
    spans.sort_by(|a, b| b.score.total_cmp(&a.score));
    let asked: Vec<&Asked> = class.asked().collect();
    let currency = document_currency(text);
    let raw = |span: &Span| -> Option<String> {
        let raw = text.get(span.bytes.clone())?;
        Some(raw.split_whitespace().collect::<Vec<_>>().join(" "))
    };
    let number = |target: &Target, span: &Span| target.value(&raw(span)?, currency)?.number();
    let overlaps = |taken: &[Range<usize>], bytes: &Range<usize>| {
        taken
            .iter()
            .any(|t| bytes.start < t.end && t.start < bytes.end)
    };

    let mut taken: Vec<Range<usize>> = Vec::new();
    let mut found: HashSet<&str> = HashSet::new();
    let mut attributes = BTreeMap::new();
    for best in &spans {
        let Some(threshold) = asked
            .get(best.label)
            .map(|asked| asked.tuning(language).threshold)
        else {
            continue;
        };
        if best.score < threshold {
            continue;
        }
        let target = class.targets.get(best.label);
        let mut span = best;
        if let Some(target) = target.filter(|target| {
            target.pick != Pick::Best
                && !found.contains(target.name)
                && number(target, best).is_some()
        }) {
            // The first of equal values (the best-scored) wins.
            let mut picked: Option<(&Span, i64)> = None;
            for other in spans.iter().filter(|other| {
                other.label == best.label
                    && other.score >= threshold
                    && !overlaps(&taken, &other.bytes)
            }) {
                let Some(n) = number(target, other) else {
                    continue;
                };
                let better = picked.is_none_or(|(_, p)| match target.pick {
                    Pick::Largest => n > p,
                    Pick::Smallest => n < p,
                    Pick::Best => false,
                });
                if better {
                    picked = Some((other, n));
                }
            }
            if let Some((other, _)) = picked {
                span = other;
            }
        }

        if overlaps(&taken, &span.bytes) {
            continue;
        }
        let Some(raw) = raw(span) else {
            continue;
        };
        let Some(target) = target else {
            // A decoy's.
            taken.push(span.bytes.clone());
            continue;
        };
        let Some(value) = target.value(&raw, currency) else {
            continue;
        };
        taken.push(span.bytes.clone());
        if found.insert(target.name) {
            attributes.extend(value.into_attributes(target.name));
        }
    }
    attributes
}

/// Every currency marker ([`currency::CODES`], [`currency::SYMBOLS`],
/// [`currency::NAMES`]) as one regex alternation, longest first: an
/// alternation takes the first alternative that matches ("$ CA" before
/// "$"). Codes and symbols match their case only, names any case.
static MARKERS: LazyLock<String> = LazyLock::new(|| {
    let pattern = |marker: &str| {
        marker
            .split(' ')
            .map(regex::escape)
            .collect::<Vec<_>>()
            .join(r"\s?")
    };
    let mut markers: Vec<(usize, String)> = currency::CODES
        .iter()
        .map(|(code, _)| (code.len(), format!("(?-i:{code})")))
        .chain(
            currency::SYMBOLS
                .iter()
                .map(|(symbol, _)| (symbol.chars().count(), format!("(?-i:{})", pattern(symbol)))),
        )
        .chain(
            currency::NAMES
                .iter()
                .map(|(name, _)| (name.chars().count(), format!("(?i:{})", pattern(name)))),
        )
        .collect();
    markers.sort_by_key(|(length, _)| std::cmp::Reverse(*length));
    markers
        .into_iter()
        .map(|(_, pattern)| pattern)
        .collect::<Vec<_>>()
        .join("|")
});

/// The currency `marker` (text [`MARKERS`] matched) stands for, in an
/// amount written `number`: a bare "$" or "dollars" is Canadian when the
/// amount is written the French way ("12,50 $"), as in Quebec.
fn currency_of(marker: &str, number: &str) -> Option<&'static str> {
    let normalized = |m: &str| -> String {
        m.chars()
            .filter(|c| !c.is_whitespace())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let marker_normalized = normalized(marker);
    let code = currency::SYMBOLS
        .iter()
        .chain(currency::NAMES)
        .find(|(m, _)| normalized(m) == marker_normalized)
        .map(|&(_, code)| code)
        .or_else(|| {
            currency::CODES
                .iter()
                .find(|(code, _)| *code == marker)
                .map(|&(code, _)| code)
        })?;
    let dollar = currency::DOLLARS
        .iter()
        .any(|d| normalized(d) == marker_normalized);
    let decimal_comma = number.rfind(['.', ',']).is_some_and(|at| {
        let decimals = &number[at + 1..];
        number[at..].starts_with(',')
            && (1..=2).contains(&decimals.len())
            && decimals.bytes().all(|b| b.is_ascii_digit())
    });
    Some(if dollar && decimal_comma { "CAD" } else { code })
}

/// The currency `text` writes its amounts in the most (the first written
/// among equals), for those of its amounts written without one ("Salaire
/// brut 2 450,00" on a payslip ending "Net à payer 1 912,35 €"):
/// [`DEFAULT_CURRENCY`] if it writes none.
fn document_currency(text: &str) -> &'static str {
    #[allow(
        clippy::expect_used,
        reason = "a pattern built from constants, checked by the tests"
    )]
    static WRITTEN: LazyLock<Regex> = LazyLock::new(|| {
        let markers = &*MARKERS;
        Regex::new(&format!(
            r"(?:^|[^\p{{L}}])(?P<before>{markers})\s?-?\s?[0-9]|(?P<number>[0-9](?:[0-9.,]*[0-9])?)\s?(?P<after>{markers})(?:[^\p{{L}}]|$)"
        ))
        .expect("the written currency regex is valid")
    });
    let mut counts: Vec<(&'static str, usize)> = Vec::new();
    for c in WRITTEN.captures_iter(text) {
        let (marker, number) = match (c.name("before"), c.name("after")) {
            (Some(marker), _) => (marker.as_str(), ""),
            (None, Some(marker)) => (marker.as_str(), c.name("number").map_or("", |m| m.as_str())),
            (None, None) => continue,
        };
        let Some(code) = currency_of(marker, number) else {
            continue;
        };
        match counts.iter_mut().find(|(c, _)| *c == code) {
            Some((_, count)) => *count += 1,
            None => counts.push((code, 1)),
        }
    }
    counts
        .into_iter()
        .fold(
            None,
            |best: Option<(&'static str, usize)>, (code, count)| match best {
                Some((_, most)) if most >= count => best,
                _ => Some((code, count)),
            },
        )
        .map_or(DEFAULT_CURRENCY, |(code, _)| code)
}

/// "1 234,56 €", "1.234,56", "$1,234.56", "CHF 1'234.50", "₹1,23,456",
/// "12 EUR", "9,77 euro(s)", "10 000 FCFA", "12,500 DT", "- 1 138,93 €-"
/// → minor units of their currency, `currency` for one written without.
/// Anything else (an id, "10 jours", "Page 1/1", "203,49 hrs", a bare
/// "83", more decimals than the currency has) is no amount.
fn parse_amount(s: &str, currency: &'static str) -> Option<(i64, &'static str)> {
    // `[0-9]`, not `\d`, which takes any script's digits: they'd then be
    // dropped below ("1２3,45 €" read as 13,45 €).
    #[allow(
        clippy::expect_used,
        reason = "a pattern built from constants, checked by the tests"
    )]
    static AMOUNT: LazyLock<Regex> = LazyLock::new(|| {
        let markers = &*MARKERS;
        Regex::new(&format!(
            r"^(?P<lead>-)?\s*(?:(?P<prefix>{markers})\s*)?(?P<sign>-)?\s*(?P<number>[0-9](?:[0-9 .,'’\u{{a0}}\u{{202f}}]*[0-9])?)\s*(?P<suffix>{markers})?(?P<padding>-)?(?:\s*(?i:ttc|ht))?$"
        ))
        .expect("the amount regex is valid")
    });
    let c = AMOUNT.captures(s.trim())?;
    let number = &c["number"];
    let marked = |name| c.name(name).map(|m| currency_of(m.as_str(), number));
    let currency = match (marked("prefix"), marked("suffix")) {
        (Some(prefix), Some(suffix)) if prefix != suffix => return None,
        (Some(code), _) | (None, Some(code)) => code?,
        (None, None) => currency,
    };
    let exponent = currency::exponent(currency)?;
    let (units, decimals) = split_number(number, exponent, c.name("prefix").is_some())?;
    // A bare integer is more often a count, a day or an id than money.
    let grouped = units.contains(|ch: char| !ch.is_ascii_digit());
    let written = c.name("prefix").is_some() || c.name("suffix").is_some();
    if decimals.is_none() && !grouped && !written {
        return None;
    }
    // Spreadsheets' accounting format pads amounts with dashes
    // ("- 1 138,93 €-"): no sign then.
    let sign = match (c.name("lead"), c.name("sign")) {
        (Some(_), Some(_)) => return None,
        (lead, sign) => lead.or(sign).is_some(),
    };
    let negative = match (c.name("padding"), c.name("suffix")) {
        (Some(_), Some(_)) => false,
        (Some(_), None) => return None,
        (None, _) => sign,
    };
    let units: i64 = units_digits(units)?.parse().ok()?;
    // Decimals past the currency's own are only zeros ("¥1,200.00").
    let decimals = decimals.unwrap_or("");
    let digits = usize::try_from(exponent).ok()?;
    let (decimals, past) = decimals.split_at(decimals.len().min(digits));
    if past.bytes().any(|b| b != b'0') {
        return None;
    }
    let minor: i64 = match digits {
        0 => 0,
        _ => format!("{decimals:0<digits$}").parse().ok()?,
    };
    let value = units
        .checked_mul(10_i64.checked_pow(exponent)?)?
        .checked_add(minor)?;
    Some((if negative { -value } else { value }, currency))
}

/// `number` split at its decimal separator, the last "," or "." if one or
/// two digits follow it. Three digits ("1.234") are a thousands group,
/// unless another separator groups the units before them ("1 234,500") or
/// the currency has three decimals (`exponent`, "12,500 DT" being 12.5
/// dinars). A lone "," before three digits is ambiguous ("1,859 €" is
/// 1.859 € the French way, 1 859 € the English way): no number, unless the
/// currency is written first, the English way (`prefixed`, "$1,859"), or
/// has no decimals ("¥1,500").
fn split_number(number: &str, exponent: u32, prefixed: bool) -> Option<(&str, Option<&str>)> {
    let Some(at) = number.rfind(['.', ',']) else {
        return Some((number, None));
    };
    let (units, decimals) = (&number[..at], &number[at + 1..]);
    let separator = number[at..].chars().next()?;
    if !decimals.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let grouped = units.contains(|c: char| !c.is_ascii_digit());
    let decimal = match decimals.len() {
        1 | 2 => true,
        3 if units.contains(separator) => false,
        3 if grouped || exponent == 3 => true,
        3 if separator == ',' && exponent != 0 && !prefixed => return None,
        _ => false,
    };
    if !decimal {
        return Some((number, None));
    }
    // "1,234,56": the decimal separator can't also group the units.
    if units.contains(separator) {
        return None;
    }
    Some((units, Some(decimals)))
}

/// The digits of `units`, ungrouped (up to 7 digits) or grouped by
/// thousands with one kind of separator ("1 234 567", "1.234", "1'234",
/// "1,234"), or the Indian way ("1,23,456"). `None` for anything else
/// ("1 94 03 53", "1.234 567").
fn units_digits(units: &str) -> Option<String> {
    let kind = |c: char| match c {
        '\'' | '’' => '\'',
        c if c.is_whitespace() => ' ',
        c => c,
    };
    let mut separators = units.chars().filter(|c| !c.is_ascii_digit()).map(kind);
    let Some(separator) = separators.next() else {
        return (1..=7).contains(&units.len()).then(|| units.to_string());
    };
    if separators.any(|other| other != separator) {
        return None;
    }
    let groups: Vec<&str> = units.split(|c: char| !c.is_ascii_digit()).collect();
    let (head, tail) = groups.split_first()?;
    let (last, middle) = tail.split_last()?;
    let thousands = (1..=3).contains(&head.len()) && tail.iter().all(|g| g.len() == 3);
    let indian = separator == ','
        && (1..=2).contains(&head.len())
        && middle.iter().all(|g| g.len() == 2)
        && last.len() == 3;
    (thousands || indian).then(|| groups.concat())
}

/// "05/03/2024", "2024-03-05", "5 mars 2024", "1er janvier 2016" →
/// "YYYY-MM-DD". A day the month doesn't have ("31/04/2024") is no date.
fn parse_date(s: &str) -> Option<String> {
    let (y, m, d) = day_month_year(s)?;
    (d <= days_in_month(y, m)).then(|| iso(y, m, d))
}

/// (year, month, day), the day only checked to be 1 to 31.
fn day_month_year(s: &str) -> Option<(u32, u32, u32)> {
    let tokens = tokens(s);
    tokens.windows(3).find_map(|w| {
        let (y, m, d) = if w[0].len() == 4 {
            (number(&w[0])?, month(&w[1])?, number(&w[2])?)
        } else {
            (number(&w[2])?, month(&w[1])?, number(&w[0])?)
        };
        let y = if y < 100 { 2000 + y } else { y };
        ((1900..2100).contains(&y) && (1..=31).contains(&d)).then_some((y, m, d))
    })
}

/// "du 1/01/2026 au 31/01/2026" → ("2026-01-01", "2026-01-31"),
/// "mars 2016" → its first and last days. An end past its month's last day
/// ("au 31/02/2026") is that last day: payslips print such ends.
fn parse_period(s: &str) -> Option<(String, String)> {
    let dates: Vec<(u32, u32, u32)> = s
        .split([' ', '-'])
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .split(|w| matches!(w.to_lowercase().as_str(), "au" | "à" | "to"))
        .filter_map(|part| day_month_year(&part.join(" ")))
        .collect();
    match dates[..] {
        [(y1, m1, d1), (y2, m2, d2), ..] => {
            if d1 > days_in_month(y1, m1) || (y1, m1, d1) > (y2, m2, d2) {
                return None;
            }
            return Some((iso(y1, m1, d1), iso(y2, m2, d2.min(days_in_month(y2, m2)))));
        }
        [_] => return None,
        [] => {}
    }
    tokens(s).windows(2).find_map(|w| {
        let m = month(&w[0])?;
        let y = number(&w[1]).filter(|y| (1900..2100).contains(y))?;
        Some((iso(y, m, 1), iso(y, m, days_in_month(y, m))))
    })
}

/// The first four-digit year from 1900 to 2099 in `s`.
fn parse_year(s: &str) -> Option<u32> {
    s.split(|c: char| !c.is_ascii_digit())
        .filter(|t| t.len() == 4)
        .filter_map(|t| t.parse().ok())
        .find(|y| (1900..2100).contains(y))
}

/// `s`'s alphanumeric runs, lowercased.
fn tokens(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(str::to_lowercase)
        .collect()
}

fn iso(y: u32, m: u32, d: u32) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}

fn days_in_month(y: u32, m: u32) -> u32 {
    match m {
        2 if y.is_multiple_of(4) && (!y.is_multiple_of(100) || y.is_multiple_of(400)) => 29,
        2 => 28,
        4 | 6 | 9 | 11 => 30,
        _ => 31,
    }
}

/// Leading digits ("1er" → 1).
fn number(t: &str) -> Option<u32> {
    let digits: String = t.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// A month, as a number from 1 to 12 or a French or English name
/// (abbreviated or not).
fn month(t: &str) -> Option<u32> {
    if let Some(m) = number(t) {
        return (1..=12).contains(&m).then_some(m);
    }
    const NAMES: &[(&str, u32)] = &[
        ("janv", 1),
        ("jan", 1),
        ("févr", 2),
        ("fevr", 2),
        ("fév", 2),
        ("fev", 2),
        ("feb", 2),
        ("mar", 3),
        ("avr", 4),
        ("apr", 4),
        ("mai", 5),
        ("may", 5),
        ("juin", 6),
        ("jun", 6),
        ("juil", 7),
        ("jul", 7),
        ("août", 8),
        ("aout", 8),
        ("aug", 8),
        ("sep", 9),
        ("oct", 10),
        ("nov", 11),
        ("déc", 12),
        ("dec", 12),
    ];
    (t.chars().count() >= 3)
        .then(|| {
            NAMES
                .iter()
                .find(|(p, _)| t.starts_with(p))
                .map(|&(_, m)| m)
        })
        .flatten()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::super::super::attributes::check_values;
    use super::super::super::gliner::{MockSpanFinder, OnnxGliner};
    use super::*;
    use crate::ErrorKind;
    use crate::tools::models::ModelStore;

    #[test]
    fn every_target_named_after_a_default_has_its_type() {
        use super::super::super::attributes::{AttributeType, default_attributes};

        let defaults = default_attributes();
        for class in [
            &INVOICE,
            &PAYSLIP,
            &TAX_NOTICE,
            &STATEMENT,
            &HEALTH_REIMBURSEMENT,
            &DONATION,
            &GENERIC,
        ] {
            for target in class.targets {
                let (names, r#type) = match target.kind {
                    Kind::Amount => (vec![target.name.to_string()], AttributeType::Amount),
                    Kind::Date => (vec![target.name.to_string()], AttributeType::Date),
                    Kind::Period => (
                        vec![
                            format!("{}_start", target.name),
                            format!("{}_end", target.name),
                        ],
                        AttributeType::Date,
                    ),
                    Kind::Year => (vec![target.name.to_string()], AttributeType::Integer),
                    Kind::Text => (vec![target.name.to_string()], AttributeType::String),
                };
                for name in names {
                    if let Some(default) = defaults.iter().find(|default| default.name() == name) {
                        assert_eq!(default.r#type(), r#type, "{name}");
                    }
                }
            }
        }
    }

    /// A span of `text` covering the first `needle` in it.
    fn span(text: &str, needle: &str, label: usize, score: f32) -> Span {
        let start = text.find(needle).unwrap();
        Span {
            label,
            bytes: start..start + needle.len(),
            score,
        }
    }

    fn euros(minor_units: i64) -> Attribute {
        Attribute::Amount {
            minor_units,
            currency: "EUR".to_string(),
        }
    }

    fn date(value: &str) -> Attribute {
        Attribute::Date(value.to_string())
    }

    fn found(entries: &[(&str, Attribute)]) -> BTreeMap<String, Attribute> {
        entries
            .iter()
            .map(|(name, attribute)| (name.to_string(), attribute.clone()))
            .collect()
    }

    fn names(labels: &[Label]) -> Vec<&str> {
        labels.iter().map(|label| label.name.as_str()).collect()
    }

    #[tokio::test]
    async fn extract_looks_for_the_types_labels_then_the_decoys() {
        let mut spans = MockSpanFinder::new();
        spans
            .expect_spans()
            .withf(|text, labels, threshold, max_words| {
                text == "Bulletin de paie"
                    && names(&labels[..5])
                        == [
                            "employer company name",
                            "pay period",
                            "gross salary",
                            "net pay",
                            "share capital",
                        ]
                    && labels.last().map(|label| label.name.as_str())
                        == Some("year-to-date total")
                    && labels.len() == 4 + DECOYS.len() + PAYSLIP.decoys.len()
                    // The pay period's: the lowest.
                    && *threshold == 0.1
                    && *max_words == MAX_WORDS
            })
            .times(1)
            .returning(|_, _, _, _| Ok(Vec::new()));
        let extractor = Extractor::new(Arc::new(spans));

        let found = extractor
            .extract(
                "Bulletin de paie",
                Some(DocumentType::Payslip),
                Some("fr".to_string()),
            )
            .await
            .unwrap();

        assert!(found.is_empty());
    }

    #[tokio::test]
    async fn extract_looks_for_what_any_document_carries_without_a_type() {
        for r#type in [None, Some(DocumentType::Letter), Some(DocumentType::Other)] {
            let mut spans = MockSpanFinder::new();
            spans
                .expect_spans()
                .withf(|_, labels, _, _| {
                    names(&labels[..3]) == ["issuing organization", "document date", "amount"]
                })
                .times(1)
                .returning(|_, _, _, _| Ok(Vec::new()));
            let extractor = Extractor::new(Arc::new(spans));

            extractor.extract("Courrier", r#type, None).await.unwrap();
        }
    }

    /// The descriptions `extract` sends for an invoice in `language`, by
    /// label.
    async fn invoice_descriptions(language: Option<&'static str>) -> Vec<(String, String)> {
        let sent = Arc::new(Mutex::new(Vec::new()));
        let mut spans = MockSpanFinder::new();
        let capture = sent.clone();
        spans
            .expect_spans()
            .times(1)
            .returning(move |_, labels, _, _| {
                *capture.lock().unwrap() = labels;
                Ok(Vec::new())
            });
        let extractor = Extractor::new(Arc::new(spans));

        extractor
            .extract(
                "Facture",
                Some(DocumentType::Invoice),
                language.map(str::to_string),
            )
            .await
            .unwrap();

        let sent = sent.lock().unwrap();
        sent.iter()
            .filter_map(|label| Some((label.name.clone(), label.description.clone()?)))
            .collect()
    }

    #[tokio::test]
    async fn extract_describes_labels_as_tuned_for_the_documents_language() {
        assert!(invoice_descriptions(Some("fr")).await.is_empty());

        for language in [Some("en"), Some("de"), None] {
            let described = invoice_descriptions(language).await;

            let labels: Vec<&str> = described.iter().map(|(label, _)| label.as_str()).collect();
            assert_eq!(
                labels,
                [
                    "supplier",
                    "invoice number",
                    "invoice date",
                    "total amount including tax",
                    "customer",
                    "insurer",
                    "late payment fee"
                ],
                "{language:?}"
            );
            assert_eq!(described[0].1, "the seller, not the customer");
        }
    }

    #[tokio::test]
    async fn extract_keeps_spans_above_their_labels_threshold_in_the_documents_language() {
        let text = "Avis d'impôt 2025 sur les revenus 2024";
        // The income year needs 0.3 in French documents, 0.95 in others.
        let returned = vec![span(text, "revenus 2024", 0, 0.7)];
        let mut spans = MockSpanFinder::new();
        spans
            .expect_spans()
            .times(3)
            .returning(move |_, _, _, _| Ok(returned.clone()));
        let extractor = Extractor::new(Arc::new(spans));
        let extract = |language: Option<&str>| {
            extractor.extract(
                text,
                Some(DocumentType::TaxNotice),
                language.map(str::to_string),
            )
        };

        assert_eq!(
            extract(Some("fr")).await.unwrap(),
            found(&[("tax_year", Attribute::Integer(2024))])
        );
        assert!(extract(Some("en")).await.unwrap().is_empty());
        assert!(extract(None).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn extract_reads_each_targets_best_span_as_its_type() {
        let text = "Employeur : Atelier  Exemple\nPériode du 1/01/2026 au 31/01/2026\n\
                    Salaire brut : 2 500,00 €\nNet à payer : 1 950,40 €";
        let returned = vec![
            span(text, "1 950,40 €", 3, 0.9),
            span(text, "Atelier  Exemple", 0, 0.8),
            span(text, "1/01/2026 au 31/01/2026", 1, 0.7),
            span(text, "2 500,00 €", 2, 0.66),
            // Worse than the net pay found first.
            span(text, "2 500,00", 3, 0.5),
        ];
        let mut spans = MockSpanFinder::new();
        spans
            .expect_spans()
            .times(1)
            .returning(move |_, _, _, _| Ok(returned.clone()));
        let extractor = Extractor::new(Arc::new(spans));

        let found = extractor
            .extract(text, Some(DocumentType::Payslip), Some("fr".to_string()))
            .await
            .unwrap();

        assert_eq!(
            found,
            self::found(&[
                ("employer", Attribute::String("Atelier Exemple".to_string())),
                ("period_start", date("2026-01-01")),
                ("period_end", date("2026-01-31")),
                ("gross_pay", euros(250_000)),
                ("net_pay", euros(195_040)),
            ])
        );
    }

    #[tokio::test(start_paused = true)]
    async fn extract_fails_then_finds_nothing_for_a_while_after_the_model_fails() {
        let mut spans = MockSpanFinder::new();
        spans
            .expect_spans()
            .times(2)
            .returning(|_, _, _, _| Err(ErrorKind::ModelDownloadStatus(503).into()));
        let extractor = Extractor::new(Arc::new(spans));
        let extract = || extractor.extract("Facture", Some(DocumentType::Invoice), None);

        let err = extract().await.unwrap_err();
        assert!(err.has_context());

        tokio::time::advance(EXTRACTION_RETRY_AFTER - std::time::Duration::from_secs(1)).await;
        assert!(extract().await.unwrap().is_empty());

        tokio::time::advance(std::time::Duration::from_secs(1)).await;
        extract().await.unwrap_err();
    }

    #[test]
    fn languages_other_than_french_are_tuned_as_english() {
        assert_eq!(Language::of(Some("fr")), Language::French);
        for language in [Some("en"), Some("es"), Some("FR"), None] {
            assert_eq!(Language::of(language), Language::English, "{language:?}");
        }
    }

    #[test]
    fn every_label_is_asked_for_once_per_class() {
        for class in [
            &INVOICE,
            &PAYSLIP,
            &TAX_NOTICE,
            &STATEMENT,
            &HEALTH_REIMBURSEMENT,
            &DONATION,
            &GENERIC,
        ] {
            let mut labels: Vec<&str> = class.asked().map(|asked| asked.label).collect();
            let count = labels.len();
            labels.sort_unstable();
            labels.dedup();

            assert_eq!(labels.len(), count, "{class:?}");
        }
    }

    #[test]
    fn attributes_drop_a_span_overlapping_a_better_one_a_decoys_included() {
        let text = "Capital social 10 000 € - Montant total TTC 180,00 €";
        let decoy = INVOICE.targets.len();
        let spans = vec![
            span(text, "Capital social 10 000 €", decoy, 0.9),
            span(text, "10 000 €", 3, 0.8),
            span(text, "180,00 €", 3, 0.7),
        ];

        assert_eq!(
            attributes(text, &INVOICE, Language::French, spans),
            found(&[("total_amount", euros(18_000))])
        );
    }

    #[test]
    fn attributes_never_let_a_decoy_under_its_threshold_take_a_span() {
        let text = "Cumul annuel 25 000,00 € - Net à payer 1 950,40 €";
        let year_to_date = PAYSLIP.targets.len() + DECOYS.len() + PAYSLIP.decoys.len() - 1;
        assert_eq!(PAYSLIP.decoys.last().unwrap().label, "year-to-date total");
        // Net pay needs 0.45, the decoy 0.5: the decoy comes first.
        let spans = |decoy_score| {
            vec![
                span(text, "Cumul annuel 25 000,00 €", year_to_date, decoy_score),
                span(text, "25 000,00 €", 3, 0.46),
            ]
        };

        assert_eq!(
            attributes(text, &PAYSLIP, Language::French, spans(0.49)),
            found(&[("net_pay", euros(2_500_000))])
        );
        assert!(attributes(text, &PAYSLIP, Language::French, spans(0.5)).is_empty());
    }

    #[test]
    fn attributes_skip_a_span_that_doesnt_read_as_its_type_for_the_next_best() {
        let text = "Facture n° 83 du 14 mars 2024, total 180,00 €";
        let spans = vec![
            span(text, "83", 3, 0.9),
            span(text, "14 mars 2024", 3, 0.8),
            span(text, "180,00 €", 3, 0.7),
        ];

        assert_eq!(
            attributes(text, &INVOICE, Language::French, spans),
            found(&[("total_amount", euros(18_000))])
        );
    }

    #[test]
    fn attributes_skip_a_span_unparsed_without_blocking_the_text_it_covers() {
        let text = "Date de facture : 14 mars 2024";
        let spans = vec![
            // Not a total: it doesn't keep the date from being found.
            span(text, "14 mars 2024", 3, 0.9),
            span(text, "14 mars 2024", 2, 0.8),
        ];

        assert_eq!(
            attributes(text, &INVOICE, Language::French, spans),
            found(&[("issued_on", date("2024-03-14"))])
        );
    }

    #[test]
    fn attributes_read_spans_best_first_whatever_their_order() {
        let text = "Net : 150,00 € puis 180,00 €";
        let spans = vec![
            span(text, "180,00 €", 3, 0.5),
            span(text, "150,00 €", 3, 0.9),
        ];

        assert_eq!(
            attributes(text, &PAYSLIP, Language::French, spans),
            found(&[("net_pay", euros(15_000))])
        );
    }

    #[test]
    fn attributes_take_an_invoices_largest_total_above_its_threshold_still_free() {
        let text = "Total HT 150,00 € TVA 30,00 € Total TTC 180,00 € Acompte 900,00 €";
        let customer = INVOICE.targets.len() + DECOYS.len();
        let spans = vec![
            span(text, "150,00 €", 3, 0.9),
            span(text, "Acompte 900,00 €", customer, 0.8),
            span(text, "900,00 €", 3, 0.7),
            span(text, "30,00 €", 3, 0.65),
            span(text, "180,00 €", 3, 0.61),
            // Under the total's threshold in French documents (0.6).
            span(
                text,
                "Total HT 150,00 € TVA 30,00 € Total TTC 180,00 € Acompte",
                3,
                0.59,
            ),
        ];

        // When the best span comes, the deposit isn't taken yet.
        assert_eq!(
            attributes(text, &INVOICE, Language::French, spans.clone()),
            found(&[("total_amount", euros(90_000))])
        );
        let mut spans = spans;
        spans[1].score = 0.95;
        assert_eq!(
            attributes(text, &INVOICE, Language::French, spans),
            found(&[("total_amount", euros(18_000))])
        );
    }

    #[test]
    fn attributes_take_a_tax_notices_smallest_income_year() {
        let text = "Avis d'impôt 2025 sur les revenus 2024";
        let spans = vec![
            span(text, "2025", 0, 0.9),
            span(text, "revenus 2024", 0, 0.5),
            span(text, "Avis", 0, 0.4),
        ];

        assert_eq!(
            attributes(text, &TAX_NOTICE, Language::French, spans),
            found(&[("tax_year", Attribute::Integer(2024))])
        );
    }

    #[test]
    fn attributes_skip_a_text_span_only_captioning_its_value() {
        let text = "EMPLOYER COMPANY NAME: Atelier Exemple";
        let spans = vec![
            span(text, "EMPLOYER COMPANY NAME", 0, 0.95),
            span(text, "EMPLOYER", 0, 0.9),
            span(text, "Atelier Exemple", 0, 0.8),
        ];

        assert_eq!(
            attributes(text, &PAYSLIP, Language::French, spans),
            found(&[("employer", Attribute::String("Atelier Exemple".to_string()))])
        );
    }

    #[test]
    fn attributes_never_extract_a_label_tuned_out_in_the_documents_language() {
        let text = "Courrier du 14 mars 2024 : 12,00 €";
        let spans = vec![
            // The generic amount is never extracted, the document date
            // only in French documents.
            span(text, "12,00 €", 2, 1.0),
            span(text, "14 mars 2024", 1, 0.99),
            span(text, "Courrier du 14 mars 2024", 0, 0.98),
        ];

        assert_eq!(
            attributes(text, &GENERIC, Language::French, spans.clone()),
            found(&[("document_date", date("2024-03-14"))])
        );
        assert_eq!(
            attributes(text, &GENERIC, Language::English, spans),
            found(&[(
                "issuer",
                Attribute::String("Courrier du 14 mars 2024".to_string())
            )])
        );
    }

    #[test]
    fn attributes_ignore_spans_outside_the_text_or_its_characters_and_unknown_labels() {
        let text = "Montant : 12,00 €";
        let euro = text.find('€').unwrap();
        let spans = vec![
            Span {
                label: 3,
                bytes: 0..text.len() + 1,
                score: 0.9,
            },
            Span {
                label: 3,
                bytes: euro + 1..euro + 2,
                score: 0.8,
            },
            Span {
                label: 99,
                bytes: 0..text.len(),
                score: 0.7,
            },
            span(text, "12,00 €", 3, 0.65),
        ];

        assert_eq!(
            attributes(text, &INVOICE, Language::French, spans),
            found(&[("total_amount", euros(1_200))])
        );
    }

    #[test]
    fn every_class_stores_valid_attributes_each_under_its_own_name() {
        for class in DocumentType::ALL
            .iter()
            .map(|r#type| class(Some(*r#type)))
            .chain([class(None)])
        {
            let stored: Vec<(String, Attribute)> = class
                .targets
                .iter()
                .flat_map(|target| {
                    let value = match target.kind {
                        Amount => Value::Amount {
                            minor_units: 1,
                            currency: "EUR",
                        },
                        Date => Value::Date("2024-01-01".to_string()),
                        Period => Value::Period {
                            start: "2024-01-01".to_string(),
                            end: "2024-01-31".to_string(),
                        },
                        Year => Value::Year(2024),
                        Text => Value::Text("x".to_string()),
                    };
                    value.into_attributes(target.name)
                })
                .collect();
            let attributes: BTreeMap<String, Attribute> = stored.iter().cloned().collect();

            check_values(&attributes).unwrap();
            assert_eq!(attributes.len(), stored.len(), "{:?}", attributes.keys());
        }
    }

    /// `s` parsed as an amount in euros, `None` if it's no amount or in
    /// another currency.
    fn euro_amount(s: &str) -> Option<i64> {
        parse_amount(s, "EUR")
            .filter(|(_, currency)| *currency == "EUR")
            .map(|(minor_units, _)| minor_units)
    }

    #[test]
    fn amounts() {
        assert_eq!(euro_amount("1 234,56 €"), Some(123_456));
        assert_eq!(euro_amount("1.234,5"), Some(123_450));
        assert_eq!(euro_amount("1234.56"), Some(123_456));
        assert_eq!(euro_amount("12 €"), Some(1_200));
        assert_eq!(euro_amount("12 000"), Some(1_200_000));
        assert_eq!(euro_amount("-9,58"), Some(-958));
        assert_eq!(euro_amount("9,77 euro(s)"), Some(977));
        assert_eq!(euro_amount("21.00 EUR"), Some(2_100));
        assert_eq!(euro_amount("néant"), None);
        assert_eq!(euro_amount("1 94 03 53 062 239 10"), None);
        assert_eq!(euro_amount("Page 1/1"), None);
        assert_eq!(euro_amount("10 jours"), None);
        assert_eq!(euro_amount("203,49 hrs"), None);
        assert_eq!(euro_amount("25,00 25,00 70 %"), None);
        assert_eq!(euro_amount("2114531502934"), None);
        assert_eq!(euro_amount("83"), None);
        assert_eq!(euro_amount("8 184"), Some(818_400));
        assert_eq!(euro_amount("0 €"), Some(0));
        assert_eq!(euro_amount("€ 12"), Some(1_200));
        assert_eq!(euro_amount("12 eur"), Some(1_200));
    }

    #[test]
    fn amounts_in_the_currency_written() {
        let amount = |s| parse_amount(s, "EUR");
        assert_eq!(amount("$1,234.56"), Some((123_456, "USD")));
        assert_eq!(amount("-$12.50"), Some((-1_250, "USD")));
        assert_eq!(amount("$-12.50"), Some((-1_250, "USD")));
        assert_eq!(amount("US$ 12"), Some((1_200, "USD")));
        assert_eq!(amount("12.50 $ US"), Some((1_250, "USD")));
        assert_eq!(amount("USD 1,234,567.00"), Some((123_456_700, "USD")));
        assert_eq!(amount("12 dollars"), Some((1_200, "USD")));
        assert_eq!(amount("£1,250"), Some((125_000, "GBP")));
        assert_eq!(amount("12.50 pounds"), Some((1_250, "GBP")));
        assert_eq!(amount("€1,234.56"), Some((123_456, "EUR")));
        assert_eq!(amount("CHF 1'234.50"), Some((123_450, "CHF")));
        assert_eq!(amount("1’234.50 Fr."), Some((123_450, "CHF")));
        assert_eq!(amount("12 francs suisses"), Some((1_200, "CHF")));
        assert_eq!(amount("C$ 12.50"), Some((1_250, "CAD")));
        assert_eq!(amount("12,50 $CA"), Some((1_250, "CAD")));
        assert_eq!(amount("A$ 12"), Some((1_200, "AUD")));
        assert_eq!(amount("NZ$12.00"), Some((1_200, "NZD")));
        assert_eq!(amount("₹1,23,456.50"), Some((12_345_650, "INR")));
        assert_eq!(amount("Rs. 500"), Some((50_000, "INR")));
        assert_eq!(amount("12 345,67 ZAR"), Some((1_234_567, "ZAR")));
        assert_eq!(amount("₦5,000"), Some((500_000, "NGN")));
        assert_eq!(amount("120,00 DH"), Some((12_000, "MAD")));
        assert_eq!(amount("1 200 DA"), Some((120_000, "DZD")));
        assert_eq!(amount("2 500 gourdes"), Some((250_000, "HTG")));
    }

    #[test]
    fn a_bare_dollar_written_the_french_way_is_canadian() {
        let amount = |s| parse_amount(s, "EUR");
        assert_eq!(amount("12,50 $"), Some((1_250, "CAD")));
        assert_eq!(amount("1 234,56 dollars"), Some((123_456, "CAD")));
        assert_eq!(amount("12.50 $"), Some((1_250, "USD")));
        assert_eq!(amount("$12"), Some((1_200, "USD")));
    }

    #[test]
    fn amounts_in_minor_units_of_their_currency() {
        let amount = |s| parse_amount(s, "EUR");
        // No decimals: CFA francs, the yen.
        assert_eq!(amount("10 000 FCFA"), Some((10_000, "XOF")));
        assert_eq!(amount("10.000 F CFA"), Some((10_000, "XOF")));
        assert_eq!(amount("5 000 XAF"), Some((5_000, "XAF")));
        assert_eq!(amount("1 500 F CFP"), Some((1_500, "XPF")));
        assert_eq!(amount("¥1,200"), Some((1_200, "JPY")));
        assert_eq!(amount("¥1,200.00"), Some((1_200, "JPY")));
        assert_eq!(amount("12,50 FCFA"), None);
        // Three: the Tunisian dinar's millimes.
        assert_eq!(amount("12,500 DT"), Some((12_500, "TND")));
        assert_eq!(amount("1 234,5 TND"), Some((1_234_500, "TND")));
        assert_eq!(amount("KWD 1.250"), Some((1_250, "KWD")));
        // More decimals than the euro has are only zeros.
        assert_eq!(amount("1 234,500 €"), Some((123_450, "EUR")));
        assert_eq!(amount("1 234,567 €"), None);
    }

    #[test]
    fn amounts_without_a_currency_are_in_the_one_given() {
        assert_eq!(parse_amount("1 234,56", "CHF"), Some((123_456, "CHF")));
        assert_eq!(parse_amount("10 000", "XOF"), Some((10_000, "XOF")));
        assert_eq!(parse_amount("83", "USD"), None);
    }

    #[test]
    fn ambiguous_or_inconsistent_amounts_are_no_amount() {
        let amount = |s| parse_amount(s, "EUR");
        // 1.859 € the French way, 1 859 € the English way.
        assert_eq!(amount("1,859 €"), None);
        assert_eq!(amount("1,859"), None);
        assert_eq!(amount("12,345,678 €"), Some((1_234_567_800, "EUR")));
        assert_eq!(amount("1,234,56 €"), None);
        assert_eq!(amount("1.234 567 €"), None);
        assert_eq!(amount("$12 €"), None);
        assert_eq!(amount("--12 €"), None);
        // An unknown code, or one in the wrong case.
        assert_eq!(amount("12 ABC"), None);
        assert_eq!(amount("12 usd"), None);
        assert_eq!(amount("12 all"), None);
    }

    #[test]
    fn a_document_s_currency_is_the_one_it_writes_the_most() {
        assert_eq!(document_currency("Facture"), "EUR");
        assert_eq!(
            document_currency("Gross pay 2,450.00\nTax $120.00\nNet pay $2,330.00"),
            "USD"
        );
        assert_eq!(
            document_currency("Total 10 000 FCFA, soit 15,24 € ; reste 5 000 FCFA"),
            "XOF"
        );
        assert_eq!(document_currency("Montant : 12,50 $"), "CAD");
        // The first written among equals.
        assert_eq!(document_currency("CHF 12, puis 13 €"), "CHF");
        // Not inside words, nor letters next to numbers.
        assert_eq!(document_currency("SARL 12, DAB 3, 12 alleys"), "EUR");
    }

    #[test]
    fn attributes_read_amounts_without_a_currency_in_the_documents() {
        let text = "Gross pay 2,450.00\nNet pay $1,912.35";
        let spans = vec![
            span(text, "2,450.00", 2, 0.9),
            span(text, "$1,912.35", 3, 0.8),
        ];
        let usd = |minor_units| Attribute::Amount {
            minor_units,
            currency: "USD".to_string(),
        };

        assert_eq!(
            attributes(text, &PAYSLIP, Language::English, spans),
            found(&[("gross_pay", usd(245_000)), ("net_pay", usd(191_235))])
        );
    }

    #[test]
    fn amounts_with_non_ascii_digits_are_no_amount() {
        // Full-width digits, as OCR can read them, or other scripts'.
        assert_eq!(euro_amount("1\u{ff12}3,45 €"), None);
        assert_eq!(euro_amount("\u{ff11}\u{ff12} €"), None);
        assert_eq!(euro_amount("12,\u{ff15}0 €"), None);
        assert_eq!(euro_amount("\u{663}\u{662} €"), None);
    }

    #[test]
    fn accounting_format_amounts() {
        assert_eq!(euro_amount("- 1 138,93 €-"), Some(113_893));
        assert_eq!(euro_amount("-1 015,30 €-"), Some(101_530));
        assert_eq!(euro_amount("3,83 €-"), Some(383));
        assert_eq!(euro_amount("-  €-"), None);
        assert_eq!(euro_amount("1 138,93-"), None);
        assert_eq!(euro_amount("83 -"), None);
    }

    #[test]
    fn dates() {
        assert_eq!(parse_date("05/03/2024").as_deref(), Some("2024-03-05"));
        assert_eq!(parse_date("2024-03-05").as_deref(), Some("2024-03-05"));
        assert_eq!(
            parse_date("le 1er janvier 2016").as_deref(),
            Some("2016-01-01")
        );
        assert_eq!(parse_date("15 déc. 13").as_deref(), Some("2013-12-15"));
        assert_eq!(parse_date("mars 2016"), None);
        assert_eq!(parse_date("29/02/2024").as_deref(), Some("2024-02-29"));
        assert_eq!(parse_date("29/02/2023"), None);
        assert_eq!(parse_date("31/04/2024"), None);
        assert_eq!(parse_date("31/12/2024").as_deref(), Some("2024-12-31"));
    }

    #[test]
    fn periods_and_years() {
        let period = |s| parse_period(s).map(|(a, b)| format!("{a}/{b}"));
        assert_eq!(
            period("DU 1/01/2026 au 31/01/2026").as_deref(),
            Some("2026-01-01/2026-01-31")
        );
        assert_eq!(
            period("1/08/2022 au 31 AOUT 2022").as_deref(),
            Some("2022-08-01/2022-08-31")
        );
        assert_eq!(
            period("Mars 2016").as_deref(),
            Some("2016-03-01/2016-03-31")
        );
        assert_eq!(
            period("février 2024").as_deref(),
            Some("2024-02-01/2024-02-29")
        );
        assert_eq!(
            period("1/02/2026 au 31/02/2026").as_deref(),
            Some("2026-02-01/2026-02-28")
        );
        assert_eq!(period("31/02/2026 au 31/03/2026"), None);
        assert_eq!(period("01/02/2026 au 01/01/2026"), None);
        assert_eq!(period("Du 01/05/2022 au 44712"), None);
        assert_eq!(period("0,00 hrs"), None);
        assert_eq!(parse_year("revenus 2014"), Some(2014));
        assert_eq!(parse_year("50065"), None);
    }

    /// The real model's store: `FYDE_TEST_MODELS_DIR` when set, to reuse a
    /// download across runs, else the returned temporary directory.
    fn real_models() -> (tempfile::TempDir, Arc<ModelStore>) {
        let temp = tempfile::tempdir().unwrap();
        let dir = std::env::var_os("FYDE_TEST_MODELS_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(|| temp.path().to_path_buf());
        (temp, Arc::new(ModelStore::new(dir)))
    }

    /// A synthetic payslip, every name and number made up.
    const PAYSLIP_TEXT: &str = "BULLETIN DE PAIE\n\
        Employeur : Atelier Exemple SARL, 12 rue des Lilas, 69000 Lyon\n\
        SIRET : 123 456 789 00012\n\
        Salarié : Camille Martin\n\
        Période du 01/03/2024 au 31/03/2024\n\
        Salaire de base 2 300,00\n\
        Salaire brut total 2 450,00\n\
        Net à payer avant impôt sur le revenu 1 912,35 €";

    /// Downloads GLiNER2.5 multi and extracts the attributes of a synthetic
    /// French payslip, printing what it found for tuning.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "downloads a 1.1 GB model from Hugging Face"]
    async fn gliner2_5_extracts_the_attributes_of_a_payslip() {
        let (_temp, models) = real_models();
        let extractor = Extractor::new(Arc::new(OnnxGliner::new(
            models,
            std::time::Duration::from_secs(60),
        )));

        let found = extractor
            .extract(
                PAYSLIP_TEXT,
                Some(DocumentType::Payslip),
                Some("fr".to_string()),
            )
            .await
            .unwrap();

        eprintln!("{found:?}");
        assert_eq!(found.get("net_pay"), Some(&euros(191_235)));
        assert_eq!(found.get("period_start"), Some(&date("2024-03-01")));
        assert_eq!(found.get("period_end"), Some(&date("2024-03-31")));
    }
}
