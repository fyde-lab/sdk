//! The default attribute definitions, shared by every user. Compiled into
//! the SDK: the one source every client lists, checks documents' values
//! against and scripts set values for (the server keeps none).
//!
//! Documents' encrypted metadata, and the user's own definitions, refer to
//! these by name, so never remove one nor change its type. The one
//! exception, `issued_on`, became a field of its own
//! (`Metadata::issued_on`), which older events' attribute is moved into as
//! they're read (`documents::lift_issued_on`), and a name no attribute can
//! take since (see `service::check_attribute_name`). A new default
//! whose name a user already defined takes over that name: the user's own
//! definition stops being listed (see [`super::Service::list`]).

use super::{AttributeDefinition, AttributeType};

/// A default definition, as compiled in.
pub(super) struct DefaultAttribute {
    pub(super) name: &'static str,
    pub(super) r#type: AttributeType,
    pub(super) description: &'static str,
}

const fn default(
    name: &'static str,
    r#type: AttributeType,
    description: &'static str,
) -> DefaultAttribute {
    DefaultAttribute {
        name,
        r#type,
        description,
    }
}

use AttributeType::{Amount, Date, Float, Integer, Select, String};

/// Every default definition, in the order clients list them.
///
/// `select` attributes carry their options in each value, so their
/// definition only fixes the type: `frequency` is monthly, quarterly,
/// half_yearly or yearly; `employment_contract_type` permanent, fixed_term,
/// temp_work, apprenticeship or internship.
pub(super) const DEFAULT_ATTRIBUTES: &[DefaultAttribute] = &[
    default(
        "issuer",
        String,
        "The name of the organization or person who issued the document.",
    ),
    default(
        "reference",
        String,
        "The issuer's own identifier for the document (invoice, contract or notice number...).",
    ),
    default(
        "period_start",
        Date,
        "The first day of the period the document covers (a payslip's month, a statement's...).",
    ),
    default(
        "period_end",
        Date,
        "The last day of the period the document covers.",
    ),
    default(
        "total_amount",
        Amount,
        "The total amount charged, taxes included.",
    ),
    default("due_on", Date, "The date payment is due by."),
    default("gross_pay", Amount, "The pay before deductions."),
    default(
        "net_pay",
        Amount,
        "The pay actually paid out, after deductions.",
    ),
    default(
        "tax_year",
        Integer,
        "The year of income the document is about (not the year it was issued in).",
    ),
    default(
        "tax_amount",
        Amount,
        "The amount of tax due, or refunded if negative.",
    ),
    default(
        "reimbursed_amount",
        Amount,
        "The amount paid back to the holder (by a health insurer, for an expense claim...).",
    ),
    default(
        "care_date",
        Date,
        "The date the care a reimbursement is about was given, not the date the statement was issued on.",
    ),
    default(
        "reference_tax_income",
        Amount,
        "The reference tax income (revenu fiscal de référence) a tax notice states, which many benefits and exemptions are means-tested on.",
    ),
    default(
        "balance",
        Amount,
        "The balance of the account the document is about at the end of its period (a bank statement's closing balance...), negative if overdrawn.",
    ),
    default(
        "rent_amount",
        Amount,
        "The rent alone, service charges excluded.",
    ),
    default(
        "benefit_amount",
        Amount,
        "The amount of a social benefit paid out (housing or family allowance, unemployment benefit...).",
    ),
    default(
        "donation_amount",
        Amount,
        "The amount donated, as a donation receipt states it.",
    ),
    default(
        "holder",
        String,
        "The person the document is about or addressed to (for a household employer's payslip, the employee).",
    ),
    default(
        "employer",
        String,
        "The employer a payslip or employment document is from (for a household employee, the household).",
    ),
    default(
        "account",
        String,
        "Which account a statement is about, by its kind or name (never its number).",
    ),
    default(
        "valid_until",
        Date,
        "The last day the document is valid on (an ID document's or a certificate's expiry, a quote's validity, a warranty's end).",
    ),
    default(
        "paid_on",
        Date,
        "The date the payment was made or will be debited on.",
    ),
    default("amount_excl_tax", Amount, "The total before VAT."),
    default("vat_amount", Amount, "The total VAT charged."),
    default(
        "instalment_amount",
        Amount,
        "The recurring amount of a payment schedule, subscription or monthly fee.",
    ),
    default("frequency", Select, "How often the instalment is paid."),
    default(
        "contract_reference",
        String,
        "The customer, contract or policy number every document of one contract shares (unlike reference, this document's own number).",
    ),
    default(
        "property",
        String,
        "Which home the document is about, by its address.",
    ),
    default(
        "vehicle",
        String,
        "Which vehicle the document is about, by its make and model.",
    ),
    default(
        "pet",
        String,
        "Which animal the document is about, by its name.",
    ),
    default(
        "taxable_net_pay",
        Amount,
        "A payslip's taxable net pay (net imposable) for its period.",
    ),
    default(
        "withholding_tax",
        Amount,
        "The income tax withheld at source from a payslip for its period.",
    ),
    default(
        "worked_days",
        Float,
        "The days worked over the period the document covers.",
    ),
    default(
        "worked_hours",
        Float,
        "The hours worked or paid over the period the document covers.",
    ),
    default(
        "tax_shares",
        Float,
        "The household's number of tax shares (parts fiscales) an income-tax document states.",
    ),
    default(
        "practitioner",
        String,
        "Who gave the care (doctor, clinic, veterinarian...).",
    ),
    default(
        "employment_contract_type",
        Select,
        "The kind of employment contract.",
    ),
    default("principal_amount", Amount, "The amount borrowed."),
    default(
        "interest_rate",
        Float,
        "The nominal interest rate of a loan or savings product, in percent.",
    ),
    default("departure_on", Date, "The first day of a trip or booking."),
    default("return_on", Date, "The last day of a trip or booking."),
    default("destination", String, "Where a trip or booking is to."),
    default(
        "consumption_kwh",
        Float,
        "The energy consumption billed, in kWh.",
    ),
    default(
        "consumption_m3",
        Float,
        "The water consumption billed, in cubic metres.",
    ),
];

impl DefaultAttribute {
    pub(super) fn definition(&self) -> AttributeDefinition {
        AttributeDefinition {
            name: self.name.to_string(),
            r#type: self.r#type,
            description: self.description.to_string(),
            is_default: true,
        }
    }
}

/// Every default attribute definition, in the order clients list them.
/// Needs no `Client`: the defaults are the same for every user.
pub fn default_attributes() -> Vec<AttributeDefinition> {
    DEFAULT_ATTRIBUTES
        .iter()
        .map(DefaultAttribute::definition)
        .collect()
}

/// The default definition named `name`, if any.
pub(crate) fn find_default(name: &str) -> Option<&'static DefaultAttribute> {
    DEFAULT_ATTRIBUTES
        .iter()
        .find(|definition| definition.name == name)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use super::super::service::{MAX_DESCRIPTION_LEN, check_attribute_name};
    use super::*;

    #[test]
    fn every_default_has_a_valid_unique_name_and_description() {
        let mut names = HashSet::new();
        for definition in DEFAULT_ATTRIBUTES {
            check_attribute_name(definition.name).unwrap();
            assert!(
                names.insert(definition.name),
                "{:?} is defined twice",
                definition.name
            );
            assert!(!definition.description.is_empty(), "{:?}", definition.name);
            assert!(
                definition.description.len() <= MAX_DESCRIPTION_LEN,
                "{:?}",
                definition.name
            );
        }
    }

    #[test]
    fn default_attributes_lists_every_default_in_order() {
        let defaults = default_attributes();

        assert_eq!(defaults.len(), DEFAULT_ATTRIBUTES.len());
        assert_eq!(defaults[0].name(), "issuer");
        assert!(defaults.iter().all(AttributeDefinition::is_default));
    }

    #[test]
    fn find_default_finds_a_default_by_name_only() {
        assert_eq!(find_default("net_pay").unwrap().r#type, Amount);
        assert!(find_default("warranty_end").is_none());
    }
}
