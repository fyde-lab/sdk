use std::collections::HashMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

use crate::Error;
use crate::domains::folders::FolderAppearance;

/// What [`super::Service::export`] writes: which installations go in the
/// file, whether their secret parameters (passwords) go with them, and the
/// password the file is locked with. Its `Debug` output never shows the
/// password.
#[derive(Clone)]
pub struct ExportSourcesRequest {
    pub installation_ids: Vec<Uuid>,
    /// `false` leaves out every parameter its script marks `secret`: the
    /// import then asks for them again.
    pub include_secrets: bool,
    /// The file's own password, never the account's. Refused if
    /// [`crate::UsersService::analyze_password`] rates it weak.
    pub password: Zeroizing<String>,
}

impl std::fmt::Debug for ExportSourcesRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExportSourcesRequest")
            .field("installation_ids", &self.installation_ids)
            .field("include_secrets", &self.include_secrets)
            .field("password", &"[redacted]")
            .finish()
    }
}

/// A sources file once opened (see [`super::Service::open`]): its accounts
/// in the file's order, each checked against this vault.
#[derive(Debug, Clone, PartialEq)]
pub struct SourcesImport {
    pub accounts: Vec<ImportAccount>,
}

/// One account of a sources file, as [`super::Service::open`] found it
/// against this vault, and as [`super::Service::import`] takes it back. Its
/// `Debug` output never shows the label, identifier or parameter values.
#[derive(Clone, PartialEq)]
pub struct ImportAccount {
    pub script_id: Uuid,
    /// The script's name as Fyde offers it now, else as the file recorded
    /// it.
    pub script_name: String,
    /// The script's icon, `None` if it has none or isn't offered any more.
    pub icon_id: Option<Uuid>,
    /// The account's label in the vault it was exported from.
    pub label: String,
    /// What the account signs in with (its first non-blank non-secret text
    /// parameter, `username` first), what tells two accounts of the same
    /// source apart. `None` if it has none.
    pub identifier: Option<String>,
    /// The values it was exported with, keyed by parameter name: without
    /// the secret ones if the file was exported without them.
    pub parameters: HashMap<String, Value>,
    /// Where its documents are filed; `None` files them automatically.
    pub folder: Option<ImportFolder>,
    pub status: ImportAccountStatus,
}

impl std::fmt::Debug for ImportAccount {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut names: Vec<&String> = self.parameters.keys().collect();
        names.sort();
        f.debug_struct("ImportAccount")
            .field("script_id", &self.script_id)
            .field("script_name", &self.script_name)
            .field("icon_id", &self.icon_id)
            .field("label", &"[redacted]")
            .field(
                "identifier",
                &self.identifier.as_ref().map(|_| "[redacted]"),
            )
            .field("parameters", &names)
            .field("folder", &self.folder)
            .field("status", &self.status)
            .finish()
    }
}

/// The folder an [`ImportAccount`] files into: its path of names from the
/// top of the vault, and how much of it this vault already has.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportFolder {
    /// The folder's name and its parents', top-level first. Never empty.
    pub path: Vec<String>,
    /// The top-level folder's colour and icon, given to it if it's created.
    pub appearance: FolderAppearance,
    /// How many of [`Self::path`]'s leading levels this vault already has (a
    /// folder of the same name, case-insensitively, under the level above):
    /// `path.len()` when the whole folder exists, so nothing is created;
    /// below it, every further level is created by
    /// [`super::Service::import`].
    pub existing_levels: usize,
}

impl ImportFolder {
    /// Whether this vault already has the whole folder.
    pub fn exists(&self) -> bool {
        self.existing_levels >= self.path.len()
    }
}

/// Whether an [`ImportAccount`] can be imported, and how.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportAccountStatus {
    /// Everything its script needs is in the file: importing installs it.
    Ready,
    /// A parameter its script requires has no value in the file (passwords
    /// exported without, or one the script asks for since): importing
    /// only creates its folder, for the caller to install it once the user
    /// has filled them in.
    MissingParameters,
    /// Fyde no longer offers its script.
    NoLongerOffered,
    /// This vault already has an installation of the same script signing
    /// in with the same identifier.
    AlreadyInstalled,
}

/// What [`super::Service::import`] did with one [`ImportAccount`].
#[derive(Debug)]
pub enum ImportOutcome {
    /// Installed (and its script enabled) as installation `installation_id`.
    /// Like any install, it shows up in
    /// [`crate::ScriptsService::list_installed_scripts`] once synced.
    Installed { installation_id: Uuid },
    /// Not installed, since it lacks parameters: install it with
    /// [`crate::ScriptsService::install_script`] once they're filled in,
    /// filing into `folder_id` (created if needed, synced here).
    MissingParameters { folder_id: Option<Uuid> },
    /// Not imported: it was [`ImportAccountStatus::NoLongerOffered`] or
    /// [`ImportAccountStatus::AlreadyInstalled`].
    Skipped,
    /// Creating its folder, enabling its script or installing it failed.
    Failed(Error),
}

/// What a sources file holds once decrypted: positional-free JSON, so a
/// later version may add fields (each `#[serde(default)]`) older readers
/// ignore. A breaking change bumps the file's version instead (see
/// `crypto.rs`).
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct FilePayload {
    pub(super) accounts: Vec<FileAccount>,
}

/// One installation as a sources file holds it.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct FileAccount {
    pub(super) script_id: Uuid,
    pub(super) script_name: String,
    pub(super) label: String,
    pub(super) parameters: HashMap<String, Value>,
    #[serde(default)]
    pub(super) folder: Option<FileFolder>,
}

/// A folder as a sources file holds it: by path of names, since ids mean
/// nothing in another vault.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct FileFolder {
    pub(super) path: Vec<String>,
    pub(super) appearance: FolderAppearance,
}

/// Builds an [`ImportAccount`] with random-but-plausible data, overridable
/// field by field, for use in tests: [`ImportAccountStatus::Ready`], filing
/// automatically.
#[cfg(test)]
pub(crate) struct FakeImportAccount {
    account: ImportAccount,
}

#[cfg(test)]
impl FakeImportAccount {
    pub(crate) fn new() -> Self {
        let username = crate::tools::testing::random_word().to_string();
        Self {
            account: ImportAccount {
                script_id: Uuid::now_v7(),
                script_name: crate::tools::testing::random_word().to_string(),
                icon_id: None,
                label: username.clone(),
                identifier: Some(username.clone()),
                parameters: HashMap::from([("username".to_string(), Value::String(username))]),
                folder: None,
                status: ImportAccountStatus::Ready,
            },
        }
    }

    pub(crate) fn with_script_id(mut self, script_id: Uuid) -> Self {
        self.account.script_id = script_id;
        self
    }

    pub(crate) fn with_folder(mut self, path: &[&str], appearance: FolderAppearance) -> Self {
        self.account.folder = Some(ImportFolder {
            path: path.iter().map(|name| name.to_string()).collect(),
            appearance,
            existing_levels: 0,
        });
        self
    }

    pub(crate) fn with_status(mut self, status: ImportAccountStatus) -> Self {
        self.account.status = status;
        self
    }

    pub(crate) fn build(self) -> ImportAccount {
        self.account
    }
}
