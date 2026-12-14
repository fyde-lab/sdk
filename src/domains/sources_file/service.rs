use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde_json::Value;
use uuid::Uuid;
use zeroize::Zeroizing;

use super::Service;
use super::crypto::Cipher;
use super::models::{
    ExportSourcesRequest, FileAccount, FileFolder, FilePayload, ImportAccount, ImportAccountStatus,
    ImportFolder, ImportOutcome, SourcesImport,
};
use crate::domains::folders::{
    CreateFolderRequest, Folder, FolderAppearance, FolderColor, FolderIcon,
    Service as FoldersService,
};
use crate::domains::scripts::{
    InstallScriptRequest, InstalledScript, ScriptMetadata, ScriptParameter, ScriptParameterType,
    Service as ScriptsService,
};
use crate::domains::users::ensure_strong_enough;
use crate::{Error, ErrorContext as _, ErrorKind, Result};

/// The parameter an account's identifier is read from first (see
/// [`identifier`]), as `scripts`' default labels do.
const USERNAME_PARAMETER: &str = "username";

/// What a top-level folder gets if the file has no appearance for it.
const DEFAULT_APPEARANCE: FolderAppearance = FolderAppearance {
    color: FolderColor::Sand,
    icon: FolderIcon::Folder,
};

/// How long [`SourcesFileClient::import`] waits for a folder it created to
/// sync back before installing into it (or creating a subfolder under it):
/// `attempts` reads of the folders, `interval` apart.
#[derive(Debug, Clone, Copy)]
pub(super) struct FolderSyncWait {
    attempts: u32,
    interval: Duration,
}

const DEFAULT_FOLDER_SYNC_WAIT: FolderSyncWait = FolderSyncWait {
    attempts: 120,
    interval: Duration::from_millis(250),
};

pub(crate) struct SourcesFileClient<C: Cipher> {
    cipher: C,
    scripts: Arc<dyn ScriptsService>,
    folders: Arc<dyn FoldersService>,
    folder_sync: FolderSyncWait,
}

impl<C: Cipher> SourcesFileClient<C> {
    pub(super) fn new(
        cipher: C,
        scripts: Arc<dyn ScriptsService>,
        folders: Arc<dyn FoldersService>,
    ) -> Self {
        Self {
            cipher,
            scripts,
            folders,
            folder_sync: DEFAULT_FOLDER_SYNC_WAIT,
        }
    }

    /// The folder `folder` names in this vault: each level found among
    /// `known` (by name, case-insensitively, under the level above), else
    /// created, after waiting for the level above it to sync if it was just
    /// created too (the folders service only takes a parent synced here).
    /// What it creates goes in `known` and `created`. `None` for an empty
    /// path.
    async fn resolve_folder(
        &self,
        folder: &ImportFolder,
        known: &mut Vec<Folder>,
        created: &mut Vec<Uuid>,
    ) -> Result<Option<Uuid>> {
        let mut parent_id = None;
        for (depth, name) in folder.path.iter().enumerate() {
            if let Some(existing) = known
                .iter()
                .find(|known| known.parent_id == parent_id && same_name(&known.name, name))
            {
                parent_id = Some(existing.id);
                continue;
            }
            if let Some(parent) = parent_id.filter(|id| created.contains(id)) {
                let unsynced = self
                    .wait_for_folders(&[parent])
                    .await
                    .context("failed to wait for a new folder to sync")?;
                if !unsynced.is_empty() {
                    return Err(ErrorKind::FolderNotFound(parent).into());
                }
            }
            let new = self
                .folders
                .create(CreateFolderRequest {
                    parent_id,
                    name: name.clone(),
                    appearance: (depth == 0).then_some(folder.appearance),
                })
                .await
                .context("failed to create an imported account's folder")?;
            parent_id = Some(new.id);
            created.push(new.id);
            known.push(new);
        }
        Ok(parent_id)
    }

    /// Waits until every folder in `ids` has synced here, for at most
    /// [`Self::folder_sync`]; returns those that still haven't.
    async fn wait_for_folders(&self, ids: &[Uuid]) -> Result<HashSet<Uuid>> {
        let mut waiting: HashSet<Uuid> = ids.iter().copied().collect();
        for attempt in 0..self.folder_sync.attempts {
            if waiting.is_empty() {
                break;
            }
            if attempt > 0 {
                tokio::time::sleep(self.folder_sync.interval).await;
            }
            let synced = self
                .folders
                .list()
                .await
                .context("failed to list folders while waiting for new ones to sync")?;
            for folder in synced {
                waiting.remove(&folder.id);
            }
        }
        Ok(waiting)
    }

    /// Enables `account`'s script (unless an earlier account in this import
    /// already did, as listed in `enabled`), then installs it filing into
    /// `folder_id`.
    async fn install(
        &self,
        account: ImportAccount,
        folder_id: Option<Uuid>,
        enabled: &mut HashSet<Uuid>,
    ) -> Result<Uuid> {
        if !enabled.contains(&account.script_id) {
            self.scripts
                .enable_script(account.script_id)
                .await
                .context("failed to enable an imported account's script")?;
            enabled.insert(account.script_id);
        }
        self.scripts
            .install_script(InstallScriptRequest {
                installation_id: None,
                script_id: account.script_id,
                label: account.label,
                parameters: account.parameters,
                folder_id,
            })
            .await
            .context("failed to install an imported account")
    }
}

#[async_trait]
impl<C: Cipher> Service for SourcesFileClient<C> {
    async fn export(&self, request: ExportSourcesRequest) -> Result<Vec<u8>> {
        ensure_strong_enough(&request.password).context("refused the sources file's password")?;
        let installed = self
            .scripts
            .list_installed_scripts()
            .await
            .context("failed to list the installations to export")?;
        let folders = self
            .folders
            .list()
            .await
            .context("failed to list the folders of the installations to export")?;

        let mut accounts = Vec::with_capacity(request.installation_ids.len());
        for id in &request.installation_ids {
            let installation = installed
                .iter()
                .find(|installation| installation.installation_id() == *id)
                .ok_or(ErrorKind::ScriptNotInstalled(*id))?;
            accounts.push(file_account(
                installation,
                request.include_secrets,
                &folders,
            ));
        }

        let payload = Zeroizing::new(
            serde_json::to_vec(&FilePayload { accounts })
                .context("failed to serialize the sources file")?,
        );
        self.cipher
            .seal(payload, request.password)
            .await
            .context("failed to encrypt the sources file")
    }

    async fn open(&self, file: Vec<u8>, password: Zeroizing<String>) -> Result<SourcesImport> {
        let payload = self
            .cipher
            .open(file, password)
            .await
            .context("failed to decrypt the sources file")?;
        let payload: FilePayload = serde_json::from_slice(&payload).map_err(|err| {
            ErrorKind::InvalidSourcesFile(format!("unreadable decrypted payload: {err}"))
        })?;

        let offered = self
            .scripts
            .list_public_scripts()
            .await
            .context("failed to list the scripts Fyde offers")?;
        let installed = self
            .scripts
            .list_installed_scripts()
            .await
            .context("failed to list the installations already in this vault")?;
        let folders = self
            .folders
            .list()
            .await
            .context("failed to list the folders already in this vault")?;

        Ok(SourcesImport {
            accounts: payload
                .accounts
                .into_iter()
                .map(|account| import_account(account, &offered, &installed, &folders))
                .collect(),
        })
    }

    async fn import(&self, accounts: Vec<ImportAccount>) -> Result<Vec<ImportOutcome>> {
        let mut known = self
            .folders
            .list()
            .await
            .context("failed to list the folders to import into")?;
        let mut created = Vec::new();
        let mut folder_ids: Vec<Result<Option<Uuid>>> = Vec::with_capacity(accounts.len());
        for account in &accounts {
            folder_ids.push(match (&account.folder, importable(account.status)) {
                (Some(folder), true) => self.resolve_folder(folder, &mut known, &mut created).await,
                _ => Ok(None),
            });
        }
        let unsynced = self
            .wait_for_folders(&created)
            .await
            .context("failed to wait for the new folders to sync")?;

        let mut enabled = HashSet::new();
        let mut outcomes = Vec::with_capacity(accounts.len());
        for (account, folder_id) in accounts.into_iter().zip(folder_ids) {
            let folder_id = folder_id.and_then(|folder_id| match folder_id {
                Some(id) if unsynced.contains(&id) => {
                    Err(Error::from(ErrorKind::FolderNotFound(id)))
                        .context("an imported account's new folder never synced")
                }
                folder_id => Ok(folder_id),
            });
            outcomes.push(match (account.status, folder_id) {
                (
                    ImportAccountStatus::NoLongerOffered | ImportAccountStatus::AlreadyInstalled,
                    _,
                ) => ImportOutcome::Skipped,
                (_, Err(err)) => ImportOutcome::Failed(err),
                (ImportAccountStatus::MissingParameters, Ok(folder_id)) => {
                    ImportOutcome::MissingParameters { folder_id }
                }
                (ImportAccountStatus::Ready, Ok(folder_id)) => {
                    match self.install(account, folder_id, &mut enabled).await {
                        Ok(installation_id) => ImportOutcome::Installed { installation_id },
                        Err(err) => ImportOutcome::Failed(err),
                    }
                }
            });
        }
        Ok(outcomes)
    }
}

/// Whether [`super::Service::import`] does anything for an account.
fn importable(status: ImportAccountStatus) -> bool {
    matches!(
        status,
        ImportAccountStatus::Ready | ImportAccountStatus::MissingParameters
    )
}

/// `installation` as a sources file holds it.
fn file_account(
    installation: &InstalledScript,
    include_secrets: bool,
    folders: &[Folder],
) -> FileAccount {
    let script = installation.script();
    let parameters = installation
        .parameters()
        .iter()
        .filter(|(name, _)| {
            include_secrets
                || !script
                    .parameters()
                    .get(name.as_str())
                    .is_some_and(|parameter| parameter.secret)
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    FileAccount {
        script_id: script.id(),
        script_name: script.name().to_string(),
        label: installation.label().to_string(),
        parameters,
        folder: installation
            .folder_id()
            .and_then(|id| folder_path(folders, id)),
    }
}

/// Folder `id`'s path of names from the top of the vault, with its
/// top-level folder's appearance; `None` if it isn't among `folders` (it was
/// deleted). A parent missing or a cycle (neither should be left by the
/// folders' applier) ends the path there.
fn folder_path(folders: &[Folder], id: Uuid) -> Option<FileFolder> {
    let mut folder = folders.iter().find(|folder| folder.id == id)?;
    let mut path = vec![folder.name.clone()];
    while let Some(parent) = folder
        .parent_id
        .and_then(|parent_id| folders.iter().find(|folder| folder.id == parent_id))
    {
        if path.len() > folders.len() {
            break;
        }
        path.push(parent.name.clone());
        folder = parent;
    }
    path.reverse();
    Some(FileFolder {
        path,
        appearance: folder.appearance.unwrap_or(DEFAULT_APPEARANCE),
    })
}

/// `account` checked against this vault (see
/// [`super::Service::open`]).
fn import_account(
    account: FileAccount,
    offered: &[ScriptMetadata],
    installed: &[InstalledScript],
    folders: &[Folder],
) -> ImportAccount {
    let script = offered
        .iter()
        .find(|script| script.id() == account.script_id);
    let identifier = match script {
        Some(script) => identifier(script.parameters(), &account.parameters),
        None => account
            .parameters
            .get(USERNAME_PARAMETER)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string),
    };
    let status = match script {
        None => ImportAccountStatus::NoLongerOffered,
        Some(_)
            if identifier.as_deref().is_some_and(|identifier| {
                installed.iter().any(|installation| {
                    installation.script().id() == account.script_id
                        && identifier_of(installation)
                            .is_some_and(|other| same_name(&other, identifier))
                })
            }) =>
        {
            ImportAccountStatus::AlreadyInstalled
        }
        Some(script) if lacks_required(script.parameters(), &account.parameters) => {
            ImportAccountStatus::MissingParameters
        }
        Some(_) => ImportAccountStatus::Ready,
    };
    let folder = account
        .folder
        .filter(|folder| !folder.path.is_empty())
        .map(|folder| ImportFolder {
            existing_levels: existing_levels(folders, &folder.path),
            path: folder.path,
            appearance: folder.appearance,
        });
    ImportAccount {
        script_id: account.script_id,
        script_name: script
            .map(|script| script.name().to_string())
            .unwrap_or(account.script_name),
        icon_id: script.and_then(ScriptMetadata::icon_id),
        label: account.label,
        identifier,
        parameters: account.parameters,
        folder,
        status,
    }
}

/// `installation`'s identifier (see [`identifier`]).
fn identifier_of(installation: &InstalledScript) -> Option<String> {
    identifier(
        installation.script().parameters(),
        installation.parameters(),
    )
}

/// What an account signs in with: its first non-blank non-secret text
/// parameter, `username` first then the others by name (the parameter
/// `scripts` labels installations by), trimmed.
fn identifier(
    declared: &HashMap<String, ScriptParameter>,
    values: &HashMap<String, Value>,
) -> Option<String> {
    let mut names: Vec<&String> = declared
        .iter()
        .filter(|(_, parameter)| {
            !parameter.secret && parameter.parameter_type == ScriptParameterType::String
        })
        .map(|(name, _)| name)
        .collect();
    names.sort_by_key(|name| (name.as_str() != USERNAME_PARAMETER, name.as_str()));
    names
        .into_iter()
        .filter_map(|name| values.get(name)?.as_str())
        .map(str::trim)
        .find(|value| !value.is_empty())
        .map(str::to_string)
}

/// Whether a parameter `declared` requires has no value (or a blank one)
/// in `values`.
fn lacks_required(
    declared: &HashMap<String, ScriptParameter>,
    values: &HashMap<String, Value>,
) -> bool {
    declared
        .iter()
        .filter(|(_, parameter)| parameter.required)
        .any(|(name, _)| match values.get(name) {
            None | Some(Value::Null) => true,
            Some(Value::String(value)) => value.trim().is_empty(),
            Some(_) => false,
        })
}

/// How many leading levels of `path` are among `folders`.
fn existing_levels(folders: &[Folder], path: &[String]) -> usize {
    let mut parent_id = None;
    let mut levels = 0;
    for name in path {
        match folders
            .iter()
            .find(|folder| folder.parent_id == parent_id && same_name(&folder.name, name))
        {
            Some(folder) => {
                parent_id = Some(folder.id);
                levels += 1;
            }
            None => break,
        }
    }
    levels
}

/// The folders service's name rule: names are compared case-insensitively.
fn same_name(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::crypto::MockCipher;
    use super::super::models::FakeImportAccount;
    use super::*;
    use crate::ErrorCode;
    use crate::domains::folders::{FakeFolder, MockService as MockFolders};
    use crate::domains::scripts::{
        FakeInstalledScript, FakeScript, MockService as MockScripts, Script,
    };

    const STRONG: &str = "correct horse battery staple 42!";

    const HOUSING: FolderAppearance = FolderAppearance {
        color: FolderColor::Teal,
        icon: FolderIcon::Home,
    };

    fn text_parameter(secret: bool) -> ScriptParameter {
        ScriptParameter {
            label: "Label".to_string(),
            placeholder: String::new(),
            parameter_type: ScriptParameterType::String,
            required: true,
            secret,
            choices: Vec::new(),
        }
    }

    /// A scraper signing in with a username and a password.
    fn login_script() -> Script {
        FakeScript::new()
            .with_name("EDF")
            .with_parameter("username", text_parameter(false))
            .with_parameter("password", text_parameter(true))
            .build()
    }

    fn credentials(username: &str, password: Option<&str>) -> HashMap<String, Value> {
        let mut values = HashMap::from([("username".to_string(), Value::from(username))]);
        if let Some(password) = password {
            values.insert("password".to_string(), Value::from(password));
        }
        values
    }

    fn password(text: &str) -> Zeroizing<String> {
        Zeroizing::new(text.to_string())
    }

    fn client(
        cipher: MockCipher,
        scripts: MockScripts,
        folders: MockFolders,
    ) -> SourcesFileClient<MockCipher> {
        let mut client = SourcesFileClient::new(cipher, Arc::new(scripts), Arc::new(folders));
        client.folder_sync = FolderSyncWait {
            attempts: 3,
            interval: Duration::from_millis(1),
        };
        client
    }

    /// A cipher whose `seal` keeps what it was given in `sealed`.
    fn sealing_cipher(sealed: Arc<Mutex<Option<FilePayload>>>) -> MockCipher {
        let mut cipher = MockCipher::new();
        cipher.expect_seal().times(1).returning(move |payload, _| {
            *sealed.lock().unwrap() = Some(serde_json::from_slice(&payload).unwrap());
            Ok(b"sealed".to_vec())
        });
        cipher
    }

    /// A cipher whose `open` returns `payload`.
    fn opening_cipher(payload: FilePayload) -> MockCipher {
        let mut cipher = MockCipher::new();
        cipher
            .expect_open()
            .times(1)
            .returning(move |_, _| Ok(Zeroizing::new(serde_json::to_vec(&payload).unwrap())));
        cipher
    }

    fn scripts_listing(
        installed: Vec<InstalledScript>,
        offered: Vec<ScriptMetadata>,
    ) -> MockScripts {
        let mut scripts = MockScripts::new();
        scripts
            .expect_list_installed_scripts()
            .returning(move || Ok(installed.clone()));
        scripts
            .expect_list_public_scripts()
            .returning(move || Ok(offered.clone()));
        scripts
    }

    fn folders_listing(folders: Vec<Folder>) -> MockFolders {
        let mut mock = MockFolders::new();
        mock.expect_list().returning(move || Ok(folders.clone()));
        mock
    }

    /// Folders listing `existing`, where every folder created syncs at once
    /// and is recorded in `created`.
    fn syncing_folders(existing: Vec<Folder>, created: Arc<Mutex<Vec<Folder>>>) -> MockFolders {
        let all = Arc::new(Mutex::new(existing));
        let mut mock = MockFolders::new();
        let listed = all.clone();
        mock.expect_list()
            .returning(move || Ok(listed.lock().unwrap().clone()));
        mock.expect_create().returning(move |request| {
            let folder = Folder {
                id: Uuid::now_v7(),
                parent_id: request.parent_id,
                name: request.name,
                appearance: request.appearance,
            };
            all.lock().unwrap().push(folder.clone());
            created.lock().unwrap().push(folder.clone());
            Ok(folder)
        });
        mock
    }

    fn file_account_of(script: &Script, parameters: HashMap<String, Value>) -> FileAccount {
        FileAccount {
            script_id: script.id(),
            script_name: script.name().to_string(),
            label: "Maison".to_string(),
            parameters,
            folder: None,
        }
    }

    #[tokio::test]
    async fn export_refuses_a_weak_password_before_reading_anything() {
        let client = client(MockCipher::new(), MockScripts::new(), MockFolders::new());

        let err = client
            .export(ExportSourcesRequest {
                installation_ids: vec![Uuid::now_v7()],
                include_secrets: true,
                password: password("abc"),
            })
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::WeakPassword);
    }

    #[tokio::test]
    async fn export_writes_each_installation_with_its_folder_path_and_appearance() {
        let housing = FakeFolder::new()
            .with_name("Housing")
            .with_appearance(Some(HOUSING))
            .build();
        let country = FakeFolder::new()
            .with_name("Country house")
            .with_parent(housing.id)
            .build();
        let installation = FakeInstalledScript::new()
            .with_label("Maison")
            .with_script(login_script())
            .with_parameters(credentials("marie", Some("hunter2")))
            .with_folder_id(country.id)
            .build();
        let sealed = Arc::new(Mutex::new(None));
        let client = client(
            sealing_cipher(sealed.clone()),
            scripts_listing(vec![installation.clone()], Vec::new()),
            folders_listing(vec![housing, country]),
        );

        let file = client
            .export(ExportSourcesRequest {
                installation_ids: vec![installation.installation_id()],
                include_secrets: true,
                password: password(STRONG),
            })
            .await
            .unwrap();

        assert_eq!(file, b"sealed");
        let payload = sealed.lock().unwrap().take().unwrap();
        let [account] = payload.accounts.as_slice() else {
            panic!("expected one account");
        };
        assert_eq!(account.script_id, installation.script().id());
        assert_eq!(account.script_name, "EDF");
        assert_eq!(account.label, "Maison");
        assert_eq!(account.parameters, credentials("marie", Some("hunter2")));
        let folder = account.folder.as_ref().unwrap();
        assert_eq!(folder.path, ["Housing", "Country house"]);
        assert_eq!(folder.appearance, HOUSING);
    }

    #[tokio::test]
    async fn export_without_secrets_leaves_out_the_secret_parameters() {
        let installation = FakeInstalledScript::new()
            .with_script(login_script())
            .with_parameters(credentials("marie", Some("hunter2")))
            .build();
        let sealed = Arc::new(Mutex::new(None));
        let client = client(
            sealing_cipher(sealed.clone()),
            scripts_listing(vec![installation.clone()], Vec::new()),
            folders_listing(Vec::new()),
        );

        client
            .export(ExportSourcesRequest {
                installation_ids: vec![installation.installation_id()],
                include_secrets: false,
                password: password(STRONG),
            })
            .await
            .unwrap();

        let payload = sealed.lock().unwrap().take().unwrap();
        assert_eq!(payload.accounts[0].parameters, credentials("marie", None));
    }

    #[tokio::test]
    async fn export_files_automatically_an_installation_whose_folder_is_gone() {
        let installation = FakeInstalledScript::new()
            .with_folder_id(Uuid::now_v7())
            .build();
        let sealed = Arc::new(Mutex::new(None));
        let client = client(
            sealing_cipher(sealed.clone()),
            scripts_listing(vec![installation.clone()], Vec::new()),
            folders_listing(Vec::new()),
        );

        client
            .export(ExportSourcesRequest {
                installation_ids: vec![installation.installation_id()],
                include_secrets: true,
                password: password(STRONG),
            })
            .await
            .unwrap();

        assert!(
            sealed.lock().unwrap().take().unwrap().accounts[0]
                .folder
                .is_none()
        );
    }

    #[tokio::test]
    async fn export_of_an_installation_not_synced_here_fails() {
        let client = client(
            MockCipher::new(),
            scripts_listing(Vec::new(), Vec::new()),
            folders_listing(Vec::new()),
        );

        let err = client
            .export(ExportSourcesRequest {
                installation_ids: vec![Uuid::now_v7()],
                include_secrets: true,
                password: password(STRONG),
            })
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::ScriptNotInstalled);
    }

    #[tokio::test]
    async fn open_checks_each_account_against_the_vault() {
        let script = login_script();
        let retired = FakeScript::new().build();
        let existing = FakeInstalledScript::new()
            .with_script(script.clone())
            .with_parameters(credentials("Marie", Some("pw")))
            .build();
        let housing = FakeFolder::new().with_name("Housing").build();
        let mut in_country_house = file_account_of(&script, credentials("paul", Some("pw")));
        in_country_house.folder = Some(FileFolder {
            path: vec!["housing".to_string(), "Country house".to_string()],
            appearance: HOUSING,
        });
        let payload = FilePayload {
            accounts: vec![
                in_country_house,
                file_account_of(&script, credentials("jean", None)),
                file_account_of(&script, credentials(" marie ", Some("pw"))),
                file_account_of(&retired, credentials("paul", Some("pw"))),
            ],
        };
        let client = client(
            opening_cipher(payload),
            scripts_listing(vec![existing], vec![script.clone().into()]),
            folders_listing(vec![housing]),
        );

        let import = client.open(b"file".to_vec(), password("pw")).await.unwrap();

        let statuses: Vec<ImportAccountStatus> = import
            .accounts
            .iter()
            .map(|account| account.status)
            .collect();
        assert_eq!(
            statuses,
            [
                ImportAccountStatus::Ready,
                ImportAccountStatus::MissingParameters,
                ImportAccountStatus::AlreadyInstalled,
                ImportAccountStatus::NoLongerOffered,
            ]
        );
        let ready = &import.accounts[0];
        assert_eq!(ready.identifier.as_deref(), Some("paul"));
        assert_eq!(ready.script_name, "EDF");
        assert_eq!(ready.icon_id, script.icon_id());
        let folder = ready.folder.as_ref().unwrap();
        assert_eq!(folder.existing_levels, 1);
        assert!(!folder.exists());
    }

    #[tokio::test]
    async fn open_refuses_a_payload_it_cannot_read() {
        let mut cipher = MockCipher::new();
        cipher
            .expect_open()
            .returning(|_, _| Ok(Zeroizing::new(b"not json".to_vec())));
        let client = client(cipher, MockScripts::new(), MockFolders::new());

        let err = client
            .open(b"file".to_vec(), password("pw"))
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidSourcesFile);
    }

    #[tokio::test]
    async fn open_passes_on_a_wrong_password() {
        let mut cipher = MockCipher::new();
        cipher
            .expect_open()
            .returning(|_, _| Err(ErrorKind::SourcesFileWrongPassword.into()));
        let client = client(cipher, MockScripts::new(), MockFolders::new());

        let err = client
            .open(b"file".to_vec(), password("pw"))
            .await
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::SourcesFileWrongPassword);
    }

    #[tokio::test]
    async fn import_creates_only_the_missing_levels_once_and_installs_into_them() {
        let housing = FakeFolder::new().with_name("Housing").build();
        let script_id = Uuid::now_v7();
        let accounts = vec![
            FakeImportAccount::new()
                .with_script_id(script_id)
                .with_folder(&["HOUSING", "Country house"], HOUSING)
                .build(),
            FakeImportAccount::new()
                .with_script_id(script_id)
                .with_folder(&["Housing", "country house"], HOUSING)
                .build(),
        ];
        let created = Arc::new(Mutex::new(Vec::new()));
        let installs = Arc::new(Mutex::new(Vec::new()));
        let mut scripts = MockScripts::new();
        scripts
            .expect_enable_script()
            .withf(move |id| *id == script_id)
            .times(1)
            .returning(|_| Ok(()));
        let recorded = installs.clone();
        scripts
            .expect_install_script()
            .times(2)
            .returning(move |request| {
                recorded.lock().unwrap().push(request);
                Ok(Uuid::now_v7())
            });
        let client = client(
            MockCipher::new(),
            scripts,
            syncing_folders(vec![housing.clone()], created.clone()),
        );

        let outcomes = client.import(accounts).await.unwrap();

        assert!(
            outcomes
                .iter()
                .all(|outcome| matches!(outcome, ImportOutcome::Installed { .. }))
        );
        let created = created.lock().unwrap();
        let [country] = created.as_slice() else {
            panic!("expected one folder created, got {created:?}");
        };
        assert_eq!(country.name, "Country house");
        assert_eq!(country.parent_id, Some(housing.id));
        assert_eq!(country.appearance, None);
        let installs = installs.lock().unwrap();
        assert!(
            installs
                .iter()
                .all(|request| request.folder_id == Some(country.id)
                    && request.installation_id.is_none())
        );
    }

    #[tokio::test]
    async fn import_creates_a_new_path_level_by_level_with_its_appearance_on_top() {
        let created = Arc::new(Mutex::new(Vec::new()));
        let mut scripts = MockScripts::new();
        scripts.expect_enable_script().returning(|_| Ok(()));
        scripts
            .expect_install_script()
            .returning(|_| Ok(Uuid::now_v7()));
        let client = client(
            MockCipher::new(),
            scripts,
            syncing_folders(Vec::new(), created.clone()),
        );

        client
            .import(vec![
                FakeImportAccount::new()
                    .with_folder(&["Housing", "Country house"], HOUSING)
                    .build(),
            ])
            .await
            .unwrap();

        let created = created.lock().unwrap();
        assert_eq!(created.len(), 2);
        assert_eq!(created[0].name, "Housing");
        assert_eq!(created[0].appearance, Some(HOUSING));
        assert_eq!(created[1].parent_id, Some(created[0].id));
    }

    #[tokio::test]
    async fn import_skips_what_cannot_be_imported_and_only_files_what_lacks_parameters() {
        let created = Arc::new(Mutex::new(Vec::new()));
        let client = client(
            MockCipher::new(),
            MockScripts::new(),
            syncing_folders(Vec::new(), created.clone()),
        );

        let outcomes = client
            .import(vec![
                FakeImportAccount::new()
                    .with_status(ImportAccountStatus::MissingParameters)
                    .with_folder(&["Taxes"], HOUSING)
                    .build(),
                FakeImportAccount::new()
                    .with_status(ImportAccountStatus::AlreadyInstalled)
                    .with_folder(&["Elsewhere"], HOUSING)
                    .build(),
                FakeImportAccount::new()
                    .with_status(ImportAccountStatus::NoLongerOffered)
                    .build(),
            ])
            .await
            .unwrap();

        let taxes = created.lock().unwrap()[0].id;
        assert_eq!(created.lock().unwrap().len(), 1);
        assert!(matches!(
            outcomes.as_slice(),
            [
                ImportOutcome::MissingParameters { folder_id: Some(id) },
                ImportOutcome::Skipped,
                ImportOutcome::Skipped,
            ] if *id == taxes
        ));
    }

    #[tokio::test]
    async fn import_goes_on_past_an_account_whose_script_cannot_be_enabled() {
        let refused = Uuid::now_v7();
        let mut scripts = MockScripts::new();
        scripts.expect_enable_script().returning(move |id| {
            if id == refused {
                Err(ErrorKind::Grpc(tonic::Status::resource_exhausted("quota reached")).into())
            } else {
                Ok(())
            }
        });
        scripts
            .expect_install_script()
            .withf(move |request| request.script_id != refused)
            .times(1)
            .returning(|_| Ok(Uuid::now_v7()));
        let client = client(MockCipher::new(), scripts, folders_listing(Vec::new()));

        let outcomes = client
            .import(vec![
                FakeImportAccount::new().with_script_id(refused).build(),
                FakeImportAccount::new().build(),
            ])
            .await
            .unwrap();

        assert!(matches!(
            outcomes.as_slice(),
            [ImportOutcome::Failed(_), ImportOutcome::Installed { .. }]
        ));
    }

    #[tokio::test]
    async fn import_fails_the_accounts_whose_folder_cannot_be_created() {
        let mut folders = MockFolders::new();
        folders.expect_list().returning(|| Ok(Vec::new()));
        folders
            .expect_create()
            .returning(|request| Err(ErrorKind::InvalidFolderName(request.name).into()));
        let mut scripts = MockScripts::new();
        scripts.expect_enable_script().returning(|_| Ok(()));
        scripts
            .expect_install_script()
            .times(1)
            .returning(|_| Ok(Uuid::now_v7()));
        let client = client(MockCipher::new(), scripts, folders);

        let outcomes = client
            .import(vec![
                FakeImportAccount::new()
                    .with_folder(&["\u{7}"], HOUSING)
                    .build(),
                FakeImportAccount::new().build(),
            ])
            .await
            .unwrap();

        assert!(matches!(
            outcomes.as_slice(),
            [ImportOutcome::Failed(err), ImportOutcome::Installed { .. }]
                if err.code() == ErrorCode::InvalidFolderName
        ));
    }

    #[tokio::test]
    async fn import_fails_the_accounts_whose_new_folder_never_syncs() {
        let mut folders = MockFolders::new();
        folders.expect_list().returning(|| Ok(Vec::new()));
        folders.expect_create().returning(|request| {
            Ok(Folder {
                id: Uuid::now_v7(),
                parent_id: request.parent_id,
                name: request.name,
                appearance: request.appearance,
            })
        });
        let client = client(MockCipher::new(), MockScripts::new(), folders);

        let outcomes = client
            .import(vec![
                FakeImportAccount::new()
                    .with_folder(&["Taxes"], HOUSING)
                    .build(),
            ])
            .await
            .unwrap();

        assert!(matches!(
            outcomes.as_slice(),
            [ImportOutcome::Failed(err)] if err.code() == ErrorCode::FolderNotFound
        ));
    }
}
