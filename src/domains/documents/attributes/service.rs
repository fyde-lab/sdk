use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use uuid::Uuid;

use crate::domains::changelog::{Change, Service as ChangelogService};
use crate::{ErrorContext as _, ErrorKind, Result};

use super::defaults::{DEFAULT_ATTRIBUTES, find_default};
use super::storage::Storage;
use super::{Attribute, AttributeDefinition, Service, SetAttributeRequest};

/// The longest an attribute definition's description can be, in bytes.
pub(super) const MAX_DESCRIPTION_LEN: usize = 1024;

/// The most attributes a user can define on top of the defaults: every
/// definition is cached on each of their devices. Its wording, in
/// `ErrorCode::TooManyCustomAttributes`'s messages, says this number.
pub(super) const MAX_CUSTOM_ATTRIBUTES: usize = 100;

/// What every attribute's changelog `subject_id` derives from (see
/// [`subject_id`]). Never change it.
const SUBJECT_NAMESPACE: Uuid = Uuid::from_u128(0x6f1d_2c8e_5a4b_4e0f_9b7d_3a2e_1c5f_8d90);

/// The `subject_id` of the changelog events about the attribute `name`:
/// derived from its name, which identifies it, so two devices defining the
/// same name publish events about the same subject.
fn subject_id(name: &str) -> Uuid {
    Uuid::new_v5(&SUBJECT_NAMESPACE, name.as_bytes())
}

/// The default [`Service`] implementation: the defaults are compiled in
/// (see `defaults.rs`), the user's own definitions are read from the
/// injected [`Storage`], which the changelog's consume job fills, and
/// changed by publishing events on `changelog`. Never reaches the server
/// but to publish.
pub(super) struct AttributesClient<S: Storage> {
    storage: S,
    changelog: Arc<dyn ChangelogService>,
}

impl<S: Storage> AttributesClient<S> {
    pub(super) fn new(storage: S, changelog: Arc<dyn ChangelogService>) -> Self {
        Self { storage, changelog }
    }

    /// The user's own definitions, by name, but those a default has taken
    /// the name of since they were defined.
    async fn list_custom(&self) -> Result<Vec<AttributeDefinition>> {
        let mut custom = self
            .storage
            .list_custom()
            .await
            .context("failed to list the user's own attribute definitions")?;
        custom.retain(|definition| find_default(&definition.name).is_none());
        Ok(custom)
    }
}

#[async_trait]
impl<S: Storage> Service for AttributesClient<S> {
    async fn list(&self) -> Result<Vec<AttributeDefinition>> {
        let custom = self.list_custom().await?;

        Ok(DEFAULT_ATTRIBUTES
            .iter()
            .map(|default| default.definition())
            .chain(custom)
            .collect())
    }

    async fn set(&self, request: SetAttributeRequest) -> Result<AttributeDefinition> {
        check_attribute_name(&request.name).context("failed to check the attribute's name")?;
        if request.description.len() > MAX_DESCRIPTION_LEN {
            return Err(ErrorKind::InvalidAttribute(format!(
                "the description of attribute {:?} is longer than {MAX_DESCRIPTION_LEN} bytes",
                request.name
            ))
            .into());
        }
        if find_default(&request.name).is_some() {
            return Err(ErrorKind::DefaultAttribute(request.name).into());
        }

        let custom = self
            .list_custom()
            .await
            .with_context(|| format!("failed to look up attribute {:?}", request.name))?;
        let definition = AttributeDefinition {
            name: request.name,
            r#type: request.r#type,
            description: request.description,
            is_default: false,
        };
        match custom.iter().find(|saved| saved.name == definition.name) {
            // Nothing would change: nothing to publish.
            Some(saved) if *saved == definition => return Ok(definition),
            Some(_) => {}
            None if custom.len() >= MAX_CUSTOM_ATTRIBUTES => {
                return Err(ErrorKind::TooManyCustomAttributes(MAX_CUSTOM_ATTRIBUTES).into());
            }
            None => {}
        }

        self.changelog
            .send(
                subject_id(&definition.name),
                &Change::AttributeDefined {
                    name: definition.name.clone(),
                    r#type: definition.r#type,
                    description: definition.description.clone(),
                },
            )
            .await
            .with_context(|| format!("failed to publish attribute {:?}", definition.name))?;
        Ok(definition)
    }

    async fn remove(&self, name: &str) -> Result<()> {
        if find_default(name).is_some() {
            return Err(ErrorKind::DefaultAttribute(name.to_string()).into());
        }
        let custom = self
            .list_custom()
            .await
            .with_context(|| format!("failed to look up attribute {name:?}"))?;
        if !custom.iter().any(|saved| saved.name == name) {
            return Err(ErrorKind::AttributeNotFound(name.to_string()).into());
        }

        self.changelog
            .send(
                subject_id(name),
                &Change::AttributeRemoved {
                    name: name.to_string(),
                },
            )
            .await
            .with_context(|| format!("failed to publish the removal of attribute {name:?}"))
    }

    async fn check(&self, attributes: &BTreeMap<String, Attribute>) -> Result<()> {
        check_values(attributes).context("failed to check the attributes' values")?;
        // Nothing to look up: spares a database read for the many documents
        // carrying no attribute at all.
        if attributes.is_empty() {
            return Ok(());
        }

        let definitions = self
            .list()
            .await
            .context("failed to list the attribute definitions to check attributes against")?;
        check_against_definitions(attributes, &definitions)
    }

    async fn retain_valid(
        &self,
        mut attributes: BTreeMap<String, Attribute>,
    ) -> Result<BTreeMap<String, Attribute>> {
        attributes.retain(|name, attribute| {
            check_attribute_name(name).is_ok() && check_attribute_value(name, attribute).is_ok()
        });
        if attributes.is_empty() {
            return Ok(attributes);
        }

        let definitions = self
            .list()
            .await
            .context("failed to list the attribute definitions to check attributes against")?;
        attributes.retain(|name, attribute| {
            check_against_definition(name, attribute, &definitions).is_ok()
        });
        // Only once every invalid one is gone, so one dropped for its
        // definition leaves room for a valid one after it.
        while attributes.len() > MAX_ATTRIBUTES {
            attributes.pop_last();
        }
        Ok(attributes)
    }
}

/// Rejects an attribute whose type isn't the one its definition, if any,
/// expects. An attribute nothing defines is accepted as is.
fn check_against_definitions(
    attributes: &BTreeMap<String, Attribute>,
    definitions: &[AttributeDefinition],
) -> Result<()> {
    for (name, attribute) in attributes {
        check_against_definition(name, attribute, definitions).with_context(|| {
            format!("failed to check attribute {name:?} against its definition")
        })?;
    }

    Ok(())
}

/// Rejects the attribute `name` if its type isn't the one its definition,
/// if any, expects.
fn check_against_definition(
    name: &str,
    attribute: &Attribute,
    definitions: &[AttributeDefinition],
) -> Result<()> {
    if let Some(definition) = definitions
        .iter()
        .find(|definition| definition.name() == name)
        && definition.r#type() != attribute.r#type()
    {
        return Err(ErrorKind::InvalidAttribute(format!(
            "attribute {name:?} is a {}, but is defined as a {}",
            attribute.r#type(),
            definition.r#type()
        ))
        .into());
    }

    Ok(())
}

/// The most attributes a single document can carry: every one of them is
/// re-encrypted into each of the document's changelog events, and cached on
/// every device of the account.
const MAX_ATTRIBUTES: usize = 64;
/// The longest an attribute name can be, in bytes.
const MAX_ATTRIBUTE_NAME_LEN: usize = 64;
/// The longest a string, or select option, attribute value can be, in bytes.
const MAX_ATTRIBUTE_TEXT_LEN: usize = 1024;
/// The most options a select attribute can offer.
const MAX_SELECT_OPTIONS: usize = 64;

/// Rejects attributes that are too many, or one that isn't valid on its
/// own, whatever it's defined as: see [`check_attribute_name`] and
/// [`check_attribute_value`]. Needs no definition, unlike
/// [`Service::check`](super::Service::check), which also checks them
/// against the user's definitions — so the dev documents service, which has
/// none, still rejects what can't ever be valid.
pub(crate) fn check_values(attributes: &BTreeMap<String, Attribute>) -> Result<()> {
    if attributes.len() > MAX_ATTRIBUTES {
        return Err(ErrorKind::InvalidAttribute(format!(
            "a document can't have more than {MAX_ATTRIBUTES} attributes, got {}",
            attributes.len()
        ))
        .into());
    }
    for (name, attribute) in attributes {
        check_attribute_name(name).context("failed to check an attribute's name")?;
        check_attribute_value(name, attribute)
            .with_context(|| format!("failed to check the value of attribute {name:?}"))?;
    }

    Ok(())
}

/// Rejects a name that isn't `snake_case` ASCII (a lowercase letter, then
/// lowercase letters, digits or underscores), or is longer than
/// [`MAX_ATTRIBUTE_NAME_LEN`].
pub(super) fn check_attribute_name(name: &str) -> Result<()> {
    let mut chars = name.chars();
    let is_snake_case = chars.next().is_some_and(|c| c.is_ascii_lowercase())
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_');
    if !is_snake_case {
        return Err(ErrorKind::InvalidAttribute(format!(
            "attribute name {name:?} isn't snake_case (a lowercase letter, then lowercase letters, digits or underscores)"
        ))
        .into());
    }
    if name.len() > MAX_ATTRIBUTE_NAME_LEN {
        return Err(ErrorKind::InvalidAttribute(format!(
            "attribute name {name:?} is longer than {MAX_ATTRIBUTE_NAME_LEN} bytes"
        ))
        .into());
    }

    Ok(())
}

/// Rejects an attribute whose value doesn't fit its type:
/// - a float that isn't finite (`NaN`/infinity have no JSON representation,
///   so couldn't be cached),
/// - a string, or select option, longer than [`MAX_ATTRIBUTE_TEXT_LEN`],
/// - a date that isn't a real `YYYY-MM-DD` calendar date,
/// - an amount whose currency isn't an ISO 4217 code (three uppercase
///   letters),
/// - a select with no options, more than [`MAX_SELECT_OPTIONS`], a blank or
///   duplicate one, or a `selected` value that isn't one of them.
fn check_attribute_value(name: &str, attribute: &Attribute) -> Result<()> {
    let invalid = |reason: String| -> Result<()> {
        Err(ErrorKind::InvalidAttribute(format!("attribute {name:?} {reason}")).into())
    };

    match attribute {
        Attribute::Integer(_) | Attribute::Boolean(_) => {}
        Attribute::Float(value) => {
            if !value.is_finite() {
                return invalid(format!("has a non-finite value {value}"));
            }
        }
        Attribute::String(value) => {
            if value.len() > MAX_ATTRIBUTE_TEXT_LEN {
                return invalid(format!("is longer than {MAX_ATTRIBUTE_TEXT_LEN} bytes"));
            }
        }
        Attribute::Date(value) => {
            if !is_calendar_date(value) {
                return invalid(format!("has {value:?}, not a YYYY-MM-DD calendar date"));
            }
        }
        Attribute::Amount { currency, .. } => {
            if currency.len() != 3 || !currency.chars().all(|c| c.is_ascii_uppercase()) {
                return invalid(format!(
                    "has currency {currency:?}, not an ISO 4217 code like \"EUR\""
                ));
            }
        }
        Attribute::Select { selected, options } => {
            if options.is_empty() {
                return invalid("is a select without any option".to_string());
            }
            if options.len() > MAX_SELECT_OPTIONS {
                return invalid(format!(
                    "has more than {MAX_SELECT_OPTIONS} options, got {}",
                    options.len()
                ));
            }
            for (i, option) in options.iter().enumerate() {
                if option.trim().is_empty() {
                    return invalid("has a blank option".to_string());
                }
                if option.len() > MAX_ATTRIBUTE_TEXT_LEN {
                    return invalid(format!(
                        "has an option longer than {MAX_ATTRIBUTE_TEXT_LEN} bytes"
                    ));
                }
                if options[..i].contains(option) {
                    return invalid(format!("has option {option:?} more than once"));
                }
            }
            if !options.contains(selected) {
                return invalid(format!(
                    "has {selected:?} selected, which isn't one of its options"
                ));
            }
        }
    }

    Ok(())
}

/// Whether `value` is an ISO 8601 calendar date, `YYYY-MM-DD`, of a year
/// from 1 to 9999 — a day that actually exists, leap years included.
fn is_calendar_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    let digits_at = |range: std::ops::Range<usize>| bytes[range].iter().all(u8::is_ascii_digit);
    if bytes.len() != 10
        || bytes[4] != b'-'
        || bytes[7] != b'-'
        || !digits_at(0..4)
        || !digits_at(5..7)
        || !digits_at(8..10)
    {
        return false;
    }
    // Only ASCII digits from here on, so these can't fail.
    let year: u32 = value[0..4].parse().unwrap_or_default();
    let month: u32 = value[5..7].parse().unwrap_or_default();
    let day: u32 = value[8..10].parse().unwrap_or_default();

    let is_leap_year =
        (year.is_multiple_of(4) && !year.is_multiple_of(100)) || year.is_multiple_of(400);
    let days_in_month = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap_year => 29,
        2 => 28,
        _ => return false,
    };

    year >= 1 && (1..=days_in_month).contains(&day)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;
    use crate::domains::changelog::{ChangelogEvent, SyncProgress};
    use crate::domains::documents::attributes::storage::MockStorage;
    use crate::domains::documents::attributes::{AttributeType, FakeAttributeDefinition};

    fn check_one(name: &str, attribute: Attribute) -> Result<()> {
        check_values(&BTreeMap::from([(name.to_string(), attribute)]))
    }

    fn select(selected: &str, options: &[&str]) -> Attribute {
        Attribute::Select {
            selected: selected.to_string(),
            options: options.iter().map(|option| option.to_string()).collect(),
        }
    }

    fn assert_invalid(result: Result<()>) {
        assert_eq!(
            result.unwrap_err().code(),
            crate::ErrorCode::InvalidAttribute
        );
    }

    #[test]
    fn check_values_accepts_one_valid_attribute_of_every_type() {
        let attributes = BTreeMap::from([
            (
                "reference".to_string(),
                Attribute::String("F-42".to_string()),
            ),
            ("tax_year".to_string(), Attribute::Integer(2025)),
            ("ratio_2".to_string(), Attribute::Float(0.5)),
            ("paid".to_string(), Attribute::Boolean(true)),
            (
                "issued_on".to_string(),
                Attribute::Date("2024-02-29".to_string()),
            ),
            (
                "net_pay".to_string(),
                Attribute::Amount {
                    minor_units: 215050,
                    currency: "EUR".to_string(),
                },
            ),
            ("status".to_string(), select("paid", &["paid", "unpaid"])),
        ]);

        check_values(&attributes).unwrap();
    }

    #[test]
    fn check_values_rejects_a_name_that_isnt_snake_case() {
        for name in ["", " ", "Price", "net-pay", "2nd", "_price", "prix_été"] {
            assert_invalid(check_one(name, Attribute::Integer(1)));
        }
    }

    #[test]
    fn check_values_rejects_a_name_longer_than_the_limit() {
        assert_invalid(check_one(
            &"a".repeat(MAX_ATTRIBUTE_NAME_LEN + 1),
            Attribute::Integer(1),
        ));
    }

    #[test]
    fn check_values_rejects_more_attributes_than_the_limit() {
        let attributes = (0..=MAX_ATTRIBUTES)
            .map(|i| (format!("attribute_{i}"), Attribute::Integer(1)))
            .collect();

        assert_invalid(check_values(&attributes));
    }

    #[test]
    fn check_values_rejects_a_string_longer_than_the_limit() {
        assert_invalid(check_one(
            "note",
            Attribute::String("a".repeat(MAX_ATTRIBUTE_TEXT_LEN + 1)),
        ));
    }

    #[test]
    fn check_values_rejects_a_date_that_isnt_a_calendar_day() {
        for date in [
            "2026-02-29",
            "2026-13-01",
            "2026-04-31",
            "2026-00-10",
            "0000-01-01",
            "2026-1-15",
            "15/10/2026",
            "2026-10-15T00:00:00Z",
        ] {
            assert_invalid(check_one("on", Attribute::Date(date.to_string())));
        }
    }

    #[test]
    fn check_values_rejects_an_amount_whose_currency_isnt_an_iso_4217_code() {
        for currency in ["", "eur", "EURO", "€", "E1R"] {
            assert_invalid(check_one(
                "price",
                Attribute::Amount {
                    minor_units: 100,
                    currency: currency.to_string(),
                },
            ));
        }
    }

    #[test]
    fn check_values_rejects_an_invalid_select() {
        assert_invalid(check_one("status", select("paid", &[])));
        assert_invalid(check_one("status", select("paid", &["unpaid"])));
        assert_invalid(check_one("status", select("paid", &["paid", "paid"])));
        assert_invalid(check_one("status", select("paid", &["paid", " "])));
        let options: Vec<String> = (0..=MAX_SELECT_OPTIONS).map(|i| format!("o{i}")).collect();
        let options: Vec<&str> = options.iter().map(String::as_str).collect();
        assert_invalid(check_one("status", select("o0", &options)));
    }

    /// A changelog fake recording every sent event.
    #[derive(Default)]
    struct RecordingChangelog {
        sent: Mutex<Vec<(Uuid, Change)>>,
    }

    #[async_trait]
    impl ChangelogService for RecordingChangelog {
        async fn ensure_master_key(&self) -> Result<()> {
            Ok(())
        }

        async fn send(&self, subject_id: Uuid, change: &Change) -> Result<()> {
            self.sent.lock().unwrap().push((subject_id, change.clone()));
            Ok(())
        }

        async fn start_consume_job(
            self: Arc<Self>,
            _callback: Box<dyn FnMut(ChangelogEvent) + Send>,
        ) -> Result<()> {
            Ok(())
        }

        fn stop_consume_job(&self) {}

        fn sync_progress(&self) -> SyncProgress {
            SyncProgress::default()
        }
    }

    /// A storage listing `custom` exactly once.
    fn storing(custom: Vec<AttributeDefinition>) -> MockStorage {
        let mut storage = MockStorage::new();
        storage
            .expect_list_custom()
            .times(1)
            .return_once(move || Ok(custom));
        storage
    }

    fn client(storage: MockStorage) -> (AttributesClient<MockStorage>, Arc<RecordingChangelog>) {
        let changelog = Arc::new(RecordingChangelog::default());
        (AttributesClient::new(storage, changelog.clone()), changelog)
    }

    fn sent(changelog: &RecordingChangelog) -> Vec<(Uuid, Change)> {
        changelog.sent.lock().unwrap().clone()
    }

    fn warranty_end() -> AttributeDefinition {
        FakeAttributeDefinition::new()
            .with_name("warranty_end")
            .with_type(AttributeType::Date)
            .with_description("When the warranty ends")
            .build()
    }

    fn warranty_end_request() -> SetAttributeRequest {
        SetAttributeRequest {
            name: "warranty_end".to_string(),
            r#type: AttributeType::Date,
            description: "When the warranty ends".to_string(),
        }
    }

    fn amount() -> Attribute {
        Attribute::Amount {
            minor_units: 215050,
            currency: "EUR".to_string(),
        }
    }

    fn assert_code(result: Result<impl std::fmt::Debug>, code: crate::ErrorCode) {
        assert_eq!(result.unwrap_err().code(), code);
    }

    #[tokio::test]
    async fn list_returns_the_defaults_in_order_then_the_users_own() {
        let mileage = FakeAttributeDefinition::new().with_name("mileage").build();
        let (client, _) = client(storing(vec![mileage.clone(), warranty_end()]));

        let listed = client.list().await.unwrap();

        let defaults = super::super::default_attributes();
        assert_eq!(listed[..defaults.len()], defaults[..]);
        assert_eq!(listed[defaults.len()..], [mileage, warranty_end()]);
    }

    #[tokio::test]
    async fn list_hides_an_own_definition_a_default_has_taken_the_name_of() {
        let shadowed = FakeAttributeDefinition::new()
            .with_name("net_pay")
            .with_type(AttributeType::Integer)
            .build();
        let (client, _) = client(storing(vec![shadowed]));

        let listed = client.list().await.unwrap();

        let net_pay: Vec<_> = listed.iter().filter(|d| d.name() == "net_pay").collect();
        assert_eq!(net_pay.len(), 1);
        assert!(net_pay[0].is_default());
        assert_eq!(net_pay[0].r#type(), AttributeType::Amount);
    }

    #[tokio::test]
    async fn list_fails_with_context_when_storage_does() {
        let mut storage = MockStorage::new();
        storage
            .expect_list_custom()
            .times(1)
            .return_once(|| Err(ErrorKind::InvalidAttribute("unreadable".into()).into()));

        let err = client(storage).0.list().await.unwrap_err();

        assert!(err.has_context());
    }

    #[tokio::test]
    async fn check_accepts_attributes_matching_their_definition_or_undefined() {
        let (client, _) = client(storing(vec![warranty_end()]));
        let attributes = BTreeMap::from([
            ("net_pay".to_string(), amount()),
            (
                "warranty_end".to_string(),
                Attribute::Date("2028-01-31".to_string()),
            ),
            (
                "free_text".to_string(),
                Attribute::String("anything".to_string()),
            ),
        ]);

        client.check(&attributes).await.unwrap();
    }

    #[tokio::test]
    async fn check_rejects_an_attribute_of_another_type_than_a_default_definition() {
        let (client, _) = client(storing(Vec::new()));
        let attributes = BTreeMap::from([("net_pay".to_string(), Attribute::Float(2150.5))]);

        assert_code(
            client.check(&attributes).await,
            crate::ErrorCode::InvalidAttribute,
        );
    }

    #[tokio::test]
    async fn check_rejects_an_attribute_of_another_type_than_the_users_definition() {
        let (client, _) = client(storing(vec![warranty_end()]));
        let attributes = BTreeMap::from([(
            "warranty_end".to_string(),
            Attribute::String("soon".to_string()),
        )]);

        assert_code(
            client.check(&attributes).await,
            crate::ErrorCode::InvalidAttribute,
        );
    }

    #[tokio::test]
    async fn check_rejects_an_invalid_value_without_reading_definitions() {
        // No `expect_list_custom()`: storage must never be read.
        let (client, _) = client(MockStorage::new());
        let attributes = BTreeMap::from([("Net Pay".to_string(), amount())]);

        assert_code(
            client.check(&attributes).await,
            crate::ErrorCode::InvalidAttribute,
        );
    }

    #[tokio::test]
    async fn check_never_reads_definitions_for_no_attributes() {
        // No `expect_list_custom()`: storage must never be read.
        client(MockStorage::new())
            .0
            .check(&BTreeMap::new())
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn retain_valid_drops_each_invalid_attribute_and_keeps_the_others() {
        let (client, _) = client(storing(vec![warranty_end()]));
        let attributes = BTreeMap::from([
            // Not the type its default definition expects.
            ("net_pay".to_string(), Attribute::Float(2150.5)),
            // Not the type the user's definition expects.
            ("warranty_end".to_string(), Attribute::Integer(2028)),
            // Invalid on its own.
            ("Net Pay".to_string(), amount()),
            (
                "issued_on".to_string(),
                Attribute::Date("2026-02-30".into()),
            ),
            ("gross_pay".to_string(), amount()),
            ("issuer".to_string(), Attribute::String("Exemple".into())),
        ]);

        let valid = client.retain_valid(attributes).await.unwrap();

        assert_eq!(
            valid,
            BTreeMap::from([
                ("gross_pay".to_string(), amount()),
                ("issuer".to_string(), Attribute::String("Exemple".into())),
            ])
        );
    }

    #[tokio::test]
    async fn retain_valid_keeps_no_more_attributes_than_a_document_can_carry() {
        let (client, _) = client(storing(Vec::new()));
        let attributes: BTreeMap<String, Attribute> = (0..=MAX_ATTRIBUTES)
            .map(|i| (format!("attribute_{i:03}"), Attribute::Integer(1)))
            .collect();

        let valid = client.retain_valid(attributes).await.unwrap();

        assert_eq!(valid.len(), MAX_ATTRIBUTES);
        check_values(&valid).unwrap();
    }

    #[tokio::test]
    async fn retain_valid_caps_the_attributes_only_after_dropping_the_invalid_ones() {
        // `attribute_000` is defined as an amount, so its integer is
        // dropped, which leaves room for `attribute_064`.
        let (client, _) = client(storing(vec![
            FakeAttributeDefinition::new()
                .with_name("attribute_000")
                .with_type(AttributeType::Amount)
                .build(),
        ]));
        let attributes: BTreeMap<String, Attribute> = (0..=MAX_ATTRIBUTES)
            .map(|i| (format!("attribute_{i:03}"), Attribute::Integer(1)))
            .collect();

        let valid = client.retain_valid(attributes).await.unwrap();

        assert_eq!(valid.len(), MAX_ATTRIBUTES);
        assert!(!valid.contains_key("attribute_000"));
        assert!(valid.contains_key(&format!("attribute_{MAX_ATTRIBUTES:03}")));
    }

    #[tokio::test]
    async fn retain_valid_never_reads_definitions_without_a_valid_attribute() {
        // No `expect_list_custom()`: storage must never be read.
        let (client, _) = client(MockStorage::new());

        assert!(
            client
                .retain_valid(BTreeMap::new())
                .await
                .unwrap()
                .is_empty()
        );
        let invalid = BTreeMap::from([("Net Pay".to_string(), amount())]);
        assert!(client.retain_valid(invalid).await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn retain_valid_fails_with_context_when_definitions_cant_be_listed() {
        let mut storage = MockStorage::new();
        storage
            .expect_list_custom()
            .times(1)
            .return_once(|| Err(ErrorKind::InvalidAttribute("unreadable".into()).into()));

        let err = client(storage)
            .0
            .retain_valid(BTreeMap::from([("gross_pay".to_string(), amount())]))
            .await
            .unwrap_err();

        assert!(err.has_context());
    }

    #[tokio::test]
    async fn set_publishes_a_new_definition_about_its_name() {
        let (client, changelog) = client(storing(Vec::new()));

        let set = client.set(warranty_end_request()).await.unwrap();

        assert_eq!(set, warranty_end());
        assert_eq!(
            sent(&changelog),
            vec![(
                subject_id("warranty_end"),
                Change::AttributeDefined {
                    name: "warranty_end".to_string(),
                    r#type: AttributeType::Date,
                    description: "When the warranty ends".to_string(),
                }
            )]
        );
    }

    #[tokio::test]
    async fn set_redefines_an_own_attribute_even_at_the_limit() {
        let mut custom: Vec<_> = (0..MAX_CUSTOM_ATTRIBUTES - 1)
            .map(|i| {
                FakeAttributeDefinition::new()
                    .with_name(&format!("own_{i:03}"))
                    .build()
            })
            .collect();
        custom.push(
            FakeAttributeDefinition::new()
                .with_name("warranty_end")
                .with_type(AttributeType::String)
                .build(),
        );
        let (client, changelog) = client(storing(custom));

        client.set(warranty_end_request()).await.unwrap();

        assert_eq!(sent(&changelog).len(), 1);
    }

    #[tokio::test]
    async fn set_publishes_nothing_when_the_definition_wouldnt_change() {
        let (client, changelog) = client(storing(vec![warranty_end()]));

        let set = client.set(warranty_end_request()).await.unwrap();

        assert_eq!(set, warranty_end());
        assert!(sent(&changelog).is_empty());
    }

    #[tokio::test]
    async fn set_refuses_a_new_attribute_past_the_limit() {
        let custom = (0..MAX_CUSTOM_ATTRIBUTES)
            .map(|i| {
                FakeAttributeDefinition::new()
                    .with_name(&format!("own_{i:03}"))
                    .build()
            })
            .collect();
        let (client, changelog) = client(storing(custom));

        assert_code(
            client.set(warranty_end_request()).await,
            crate::ErrorCode::TooManyCustomAttributes,
        );
        assert!(sent(&changelog).is_empty());
    }

    #[tokio::test]
    async fn set_refuses_a_default_attributes_name() {
        // No `expect_list_custom()`: refused before reading storage.
        let (client, changelog) = client(MockStorage::new());

        assert_code(
            client
                .set(SetAttributeRequest {
                    name: "net_pay".to_string(),
                    r#type: AttributeType::Amount,
                    description: String::new(),
                })
                .await,
            crate::ErrorCode::DefaultAttribute,
        );
        assert!(sent(&changelog).is_empty());
    }

    #[tokio::test]
    async fn set_refuses_an_invalid_name_or_description_without_publishing() {
        let (client, changelog) = client(MockStorage::new());

        assert_code(
            client
                .set(SetAttributeRequest {
                    name: "Warranty End".to_string(),
                    ..warranty_end_request()
                })
                .await,
            crate::ErrorCode::InvalidAttribute,
        );
        assert_code(
            client
                .set(SetAttributeRequest {
                    description: "a".repeat(MAX_DESCRIPTION_LEN + 1),
                    ..warranty_end_request()
                })
                .await,
            crate::ErrorCode::InvalidAttribute,
        );
        assert!(sent(&changelog).is_empty());
    }

    #[tokio::test]
    async fn remove_publishes_the_removal_of_an_own_attribute() {
        let (client, changelog) = client(storing(vec![warranty_end()]));

        client.remove("warranty_end").await.unwrap();

        assert_eq!(
            sent(&changelog),
            vec![(
                subject_id("warranty_end"),
                Change::AttributeRemoved {
                    name: "warranty_end".to_string(),
                }
            )]
        );
    }

    #[tokio::test]
    async fn remove_refuses_a_default_attribute() {
        // No `expect_list_custom()`: refused before reading storage.
        let (client, changelog) = client(MockStorage::new());

        assert_code(
            client.remove("net_pay").await,
            crate::ErrorCode::DefaultAttribute,
        );
        assert!(sent(&changelog).is_empty());
    }

    #[tokio::test]
    async fn remove_refuses_an_attribute_the_user_never_defined() {
        let (client, changelog) = client(storing(Vec::new()));

        assert_code(
            client.remove("warranty_end").await,
            crate::ErrorCode::AttributeNotFound,
        );
        assert!(sent(&changelog).is_empty());
    }

    #[test]
    fn subject_id_is_the_same_for_a_name_and_differs_between_names() {
        assert_eq!(subject_id("warranty_end"), subject_id("warranty_end"));
        assert_ne!(subject_id("warranty_end"), subject_id("mileage"));
    }

    #[test]
    fn the_limits_wording_says_the_limit() {
        for language in ["en", "fr"] {
            let message = crate::ErrorCode::TooManyCustomAttributes.user_message(language);

            assert!(
                message.contains(&MAX_CUSTOM_ATTRIBUTES.to_string()),
                "{message}"
            );
        }
    }
}
