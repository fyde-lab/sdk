//! A sub-domain of `documents` owning everything about document attributes:
//! their typed values ([`Attribute`]), the definitions those values are
//! checked against ([`AttributeDefinition`]), and the checks themselves.
//!
//! The server keeps no definition at all. The defaults, shared by every
//! user, are compiled in (`defaults.rs`, [`default_attributes`]): the one
//! source clients list, and extraction finds values for. The user's own
//! definitions are published as encrypted changelog events
//! (`AttributeDefined`/`AttributeRemoved`, about a `subject_id` derived
//! from the attribute's name), which the changelog's consume job applies to
//! the local `custom_attributes` table on every device of the account. So
//! listing and checking never reach the server, and a definition set here
//! is listed once its event is consumed back, like every other write.

mod defaults;
mod models;
mod service;
mod storage;
mod storage_sqlite;

pub use defaults::default_attributes;
#[cfg(test)]
pub(crate) use models::FakeAttributeDefinition;
pub use models::{Attribute, AttributeDefinition, AttributeType, SetAttributeRequest};
#[cfg(test)]
pub(crate) use service::check_values;
#[cfg(test)]
pub(crate) use storage::MockStorage;
pub(crate) use storage::Storage;
pub(crate) use storage_sqlite::SqliteStorage;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use sqlx::SqlitePool;

use crate::Result;
use crate::domains::changelog::Service as ChangelogService;

/// Manages the definitions of the attributes documents can carry, and
/// checks attribute values against them.
#[cfg_attr(test, automock)]
#[async_trait]
pub trait Service: Send + Sync {
    /// Lists every attribute definition the signed-in user can use: the
    /// default ones, shared by every user, in the order clients list them
    /// (see [`default_attributes`]), then the user's own, by name. One of
    /// the user's own whose name a default has taken since (a newer SDK's)
    /// isn't listed: the default wins. Reads only local storage.
    async fn list(&self) -> Result<Vec<AttributeDefinition>>;

    /// Defines an attribute of the user's own, or redefines (type and
    /// description) the one they already have under `request.name`, by
    /// publishing it to the changelog: it's listed, here and on the user's
    /// other devices, once that event is consumed. Publishes nothing if the
    /// definition wouldn't change. Fails with
    /// [`crate::ErrorCode::InvalidAttribute`] for a name that isn't
    /// `snake_case` or is longer than 64 bytes, or a description longer
    /// than 1024 bytes, [`crate::ErrorCode::DefaultAttribute`] for a
    /// default's name, and [`crate::ErrorCode::TooManyCustomAttributes`]
    /// for a new attribute when the user already has 100 of their own.
    async fn set(&self, request: SetAttributeRequest) -> Result<AttributeDefinition>;

    /// Removes the attribute of the user's own named `name`, by publishing
    /// its removal to the changelog. Documents keep the values they carry
    /// for it, which nothing defines anymore (so any value is accepted).
    /// Fails with [`crate::ErrorCode::DefaultAttribute`] for a default, and
    /// [`crate::ErrorCode::AttributeNotFound`] if no attribute of the
    /// user's own has that name here (it may not have synced yet).
    async fn remove(&self, name: &str) -> Result<()>;

    /// Checks `attributes` can be stored on a document, failing with
    /// [`crate::ErrorCode::InvalidAttribute`] for one that isn't valid on its
    /// own (see `service::check_values`: names, sizes, dates, currencies,
    /// selects...) or whose type isn't the one its definition — among
    /// [`Self::list`]'s — expects. An attribute nothing defines is accepted
    /// as is. Only lists definitions when there's an attribute to check.
    async fn check(&self, attributes: &BTreeMap<String, Attribute>) -> Result<()>;

    /// The attributes among `attributes` that [`Self::check`] would accept
    /// one by one, the others dropped (past the 64 a document can carry,
    /// the last by name): for values read off a document rather than set by
    /// its user, where one bad value shouldn't cost the others. Fails only
    /// if the definitions can't be listed, which it only does when an
    /// attribute is valid on its own.
    async fn retain_valid(
        &self,
        attributes: BTreeMap<String, Attribute>,
    ) -> Result<BTreeMap<String, Attribute>>;
}

/// Initializes the attributes [`Service`] over the local database `pool`
/// (the user's own definitions, as the changelog's consume job saves them)
/// and `changelog`, which it publishes the user's changes to.
pub(crate) fn init(pool: SqlitePool, changelog: Arc<dyn ChangelogService>) -> Arc<dyn Service> {
    Arc::new(service::AttributesClient::new(
        SqliteStorage::new(pool),
        changelog,
    ))
}
