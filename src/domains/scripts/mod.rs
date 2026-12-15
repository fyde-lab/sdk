mod models;
mod service;
mod storage;
mod storage_sqlite;
mod store_client;

#[cfg(test)]
pub(crate) use storage::MockStorage;
pub(crate) use storage::Storage;
pub(crate) use storage_sqlite::SqliteStorage;

use std::sync::Arc;

use async_trait::async_trait;
#[cfg(test)]
use mockall::automock;
use sqlx::SqlitePool;
use uuid::Uuid;

#[cfg(any(test, feature = "testing"))]
pub use models::FakeScript;
#[cfg(test)]
pub(crate) use models::{FakeInstalledScript, FakeScriptMetadata};
pub use models::{
    InstallScriptRequest, InstalledScript, MAX_INSTALLATION_LABEL_CHARS, Script, ScriptMetadata,
    ScriptParameter, ScriptParameterChoice, ScriptParameterType, ScriptType,
};

use crate::Result;
use crate::domains::changelog::Service as ChangelogService;
use crate::domains::folders::Service as FoldersService;
use crate::tools::store::Store;

/// Lists and fetches scripts from the script store (fyde-lab/store,
/// [`crate::ClientConfig::store_url`]; see `store_client.rs`), which serves
/// each script's latest approved version to everyone, and installs them.
/// The fyde server knows nothing of scripts: an installation is only
/// changelog events, carrying the script with the store's URL of its exact
/// version ([`Script::url`]). Publishing and reviewing scripts happen in
/// the store, not in this SDK. Trait methods take `&self` (not `&mut self`)
/// so implementations can be shared behind `Arc<dyn Service>`.
#[cfg_attr(test, automock)]
#[async_trait]
pub trait Service: Send + Sync {
    /// Fetches script `id` from the store, at its latest approved version.
    /// Fails with [`crate::ErrorCode::ScriptNotFound`] if the store has
    /// none.
    async fn fetch_script(&self, id: Uuid) -> Result<Script>;

    /// Lists the metadata of every script the store offers, at its latest
    /// approved version, most recently updated first. Fetch a script with
    /// [`Self::fetch_script`] for its content, and its icon (by
    /// [`ScriptMetadata::icon_id`]) with [`crate::IconsService::fetch_icon`].
    async fn list_public_scripts(&self) -> Result<Vec<ScriptMetadata>>;

    /// Installs the script `request.script_id` for the authenticated user,
    /// to be run with `request.parameters`, filing the documents it
    /// downloads within `request.folder_id` (see
    /// [`InstalledScript::folder_id`]): as a new installation if
    /// `request.installation_id` is `None` (a user can install the same
    /// script several times, once per account on its site), else replacing
    /// that installation, which is how its parameters, label or folder
    /// change. Fetches the script from the store (see
    /// [`Self::fetch_script`]), then
    /// publishes, encrypted, changelog events whose subject is the
    /// installation id, which it returns: a `ScriptInstalled` event
    /// carrying the script (with [`Script::url`], where the store serves
    /// that exact version) with the installation's label, parameters and
    /// folder for a new installation (or one not synced here yet); else one
    /// event per change to the installation synced here, in turn, each
    /// carrying only what it changes (`InstallationUpgraded` for another
    /// script version,
    /// `InstallationCredentialsUpdated` for new parameters,
    /// `InstallationRenamed` for a new label, `InstallationFolderChanged`
    /// for a new folder), and none if nothing changed. Fails with [`crate::ErrorCode::FolderNotFound`] for
    /// a folder not synced here (one deleted later only makes runs file
    /// automatically), with
    /// [`crate::ErrorCode::MissingScriptParameter`] if a parameter the script
    /// marks `required` has no value, with
    /// [`crate::ErrorCode::InvalidScriptParameterChoice`] if a parameter
    /// with [`ScriptParameter::choices`] is given a value none of them has,
    /// and with [`crate::ErrorCode::InvalidInstallationLabel`] if the trimmed label
    /// is over [`MAX_INSTALLATION_LABEL_CHARS`] characters or holds a control character. A blank
    /// label defaults to the first non-blank non-secret text parameter,
    /// `username` first then the others by name, else the script's name.
    ///
    /// Returns once the event is published, not once it's saved locally:
    /// like every other changelog event, it's only materialized into local
    /// storage (and so only shows up in [`Self::list_installed_scripts`])
    /// once the background sync job consumes it back — on every device
    /// logged into the same account, not just this one.
    async fn install_script(&self, request: InstallScriptRequest) -> Result<Uuid>;

    /// Uninstalls installation `installation_id`: publishes a
    /// `ScriptUninstalled` changelog event. Consuming it deletes the
    /// installation and every scraper state kept under it (session,
    /// cookies, debug reports) on each device. No local check, so an
    /// installation that hasn't synced here yet can be uninstalled.
    async fn uninstall_script(&self, installation_id: Uuid) -> Result<()>;

    /// Lists every installation for the authenticated user that's been
    /// synced to this device so far, oldest installation first. Never talks
    /// to the server: reads straight from local storage.
    async fn list_installed_scripts(&self) -> Result<Vec<InstalledScript>>;

    /// The installation `installation_id` synced to this device — the
    /// script plus the parameter values to run it with. Fails with
    /// `ErrorCode::ScriptNotInstalled` if there's none (yet).
    async fn fetch_installed_script(&self, installation_id: Uuid) -> Result<InstalledScript>;
}

/// Initializes the scripts service: reads scripts from `store`, publishes
/// script installations through `changelog` (checking the folder they file
/// documents in against `folders`), and reads installed scripts back from
/// the local SQLite database (`pool`) the changelog materializes them into.
pub(crate) fn init(
    store: Store,
    pool: SqlitePool,
    changelog: Arc<dyn ChangelogService>,
    folders: Arc<dyn FoldersService>,
) -> Arc<dyn Service> {
    Arc::new(service::ScriptsClient::new(
        store_client::HttpStoreClient::new(store),
        SqliteStorage::new(pool),
        changelog,
        folders,
    ))
}
