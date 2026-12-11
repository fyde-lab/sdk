mod domains;
mod error;
mod tools;

pub use error::{Error, ErrorCode, ErrorContext, Result};

pub(crate) use error::ErrorKind;

use std::sync::Arc;

pub use domains::documents::{
    Attribute, AttributeDefinition, AttributeType, AttributesService, ChangelogEvent,
    DEFAULT_SIMILAR_MIN_CONFIDENCE, Document, DocumentType, EventType, FacetCount, FolderFilter,
    Metadata, SearchFacets, SearchFilters, SearchOrder, SearchQuery, Service as DocumentsService,
    SetAttributeRequest, SimilarDocument, SyncProgress, THUMBNAIL_SIDE, Thumbnail, UploadRequest,
    default_attributes, is_supported_document,
};
pub use domains::folders::{
    CreateFolderRequest, Folder, FolderAppearance, FolderColor, FolderContents, FolderIcon,
    MAX_FOLDER_NAME_CHARS, Service as FoldersService, UpdateFolderRequest,
};
pub use domains::icons::{Icon, Service as IconsService};
pub use domains::mcp::{DEFAULT_MCP_SERVER_PORT, McpServer, Service as McpService};
pub use domains::scrapers::{
    HELPERS_LUA as SCRAPER_HELPERS_LUA, OnScraperProgress, OnScraperQuestion, ProgressEvent,
    ProgressStep, ScraperRun, ScraperRunOutcome, ScraperRunUpdate, Service as ScrapersService,
};
pub use domains::scripts::{
    InstallScriptRequest, InstalledScript, MAX_INSTALLATION_LABEL_CHARS, Script, ScriptMetadata,
    ScriptParameter, ScriptParameterChoice, ScriptParameterType, ScriptType,
    Service as ScriptsService,
};
pub use domains::server_state::Service as ServerStateService;
pub use domains::settings::Service as SettingsService;
pub use domains::sources_file::{
    ExportSourcesRequest, ImportAccount, ImportAccountStatus, ImportFolder, ImportOutcome,
    Service as SourcesFileService, SourcesImport,
};
pub use domains::usage::{Service as UsageService, Usage};
pub use domains::users::{
    LoginOutcome, OpenSession, PasswordAnalysis, PasswordStrength, Service as UsersService,
    system_language,
};
pub use tools::log::LogLevel;

/// What a platform provides for `fyde.browser` to run on (see
/// [`ClientConfig::browser_engine`]): the desktop one is the
/// `fyde-browser-wry` crate. [`WebviewEngine`](browser::WebviewEngine)'s
/// docs are the contract an engine must follow.
pub mod browser {
    pub use crate::domains::scrapers::browser::engine::{
        WebviewConfig, WebviewCookie, WebviewEngine, WebviewHandler, WebviewSameSite,
        WebviewSession,
    };
}

use domains::secrets::SecretLocation;
use domains::sessions::{Service as SessionsService, SessionsClient};
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};
use tools::client_dir::ClientDirectory;
use tools::log::CallbackLayer;
use tools::sql::{self, SqliteClient};

/// Selects which SQLite backend a [`Client`] persists local state to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Storage {
    /// An on-disk database under the given data directory, in a
    /// subdirectory named after [`ClientConfig::client_name`] (both created
    /// if missing): `<dir>/<client_name>/fyde.db`. Two clients sharing a
    /// data directory therefore never share a database, nor the secrets
    /// namespaced by its path.
    Disk(std::path::PathBuf),
    /// A private in-memory database that only lives for the process's
    /// lifetime (see [`sql::SqliteClient::connect_with`]).
    Memory,
}

/// How long [`ClientConfig::attribute_model_idle_timeout`] keeps the model
/// reading documents' attributes loaded unused, when not set.
pub const DEFAULT_ATTRIBUTE_MODEL_IDLE_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(60);

/// Which of the SDK's background jobs a [`Client`] runs, in
/// [`ClientConfig::background_jobs`]. Every one is on by default
/// ([`Self::default`]); turning one off only moves its work to when it's
/// needed (or to the caller), it never disables a feature.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackgroundJobs {
    /// Whether the changelog sync job (see `DocumentsService::start_sync`)
    /// starts by itself: in `Client::init` when a session is already open,
    /// and in `UsersService::create`/`login`. Off, nothing is synced until
    /// the caller calls `DocumentsService::start_sync` (`logout` still stops
    /// it).
    pub sync: bool,
    /// Whether `Client::init` starts downloading and loading the embedding
    /// and OCR models (see [`ClientConfig::models_dir`]) in the background.
    /// Off, each one is downloaded and loaded the first time it's needed (an
    /// upload or sync for the embedding model, a scanned upload for OCR),
    /// which then waits for it.
    pub model_preloading: bool,
    /// Whether `Client::init` starts drawing every cached document's
    /// thumbnail in the background, the only thing that draws them. Off,
    /// none is drawn and `DocumentsService::thumbnail` (which only reads
    /// the stored ones) returns `None`: for devices that show no previews,
    /// where battery and CPU matter more (mobile).
    pub thumbnails: bool,
}

impl Default for BackgroundJobs {
    /// Every background job on.
    fn default() -> Self {
        Self {
            sync: true,
            model_preloading: true,
            thumbnails: true,
        }
    }
}

/// Configuration for [`Client::init`].
pub struct ClientConfig {
    /// The `http://` or `https://` base URL of the fyde server to connect
    /// to (e.g. `http://127.0.0.1:40051`).
    pub url: String,
    /// Identifies this client (e.g. `desktop`, `android`) among those
    /// sharing a [`Storage::Disk`] data directory: names the subdirectory
    /// its database lives in. 1 to 64 ASCII letters, digits, `-`, `_` or
    /// `.`, not starting with `.`; checked even for [`Storage::Memory`].
    pub client_name: String,
    /// Which SQLite backend to persist local state to.
    pub storage: Storage,
    /// Where the on-device models' files are downloaded to, created if
    /// missing. `Client::init` starts downloading every model there and
    /// loading it in memory (unless [`BackgroundJobs::model_preloading`] is
    /// off), in the background and in parallel (stopped
    /// when the `Client` is dropped; a failure is only logged, and retried
    /// when the model is first needed), but the one reading documents'
    /// attributes (see [`Self::attribute_model_idle_timeout`]). Never inside
    /// the client's own directory (`<dir>/<client_name>` of a
    /// [`Storage::Disk`]): logout deletes every file there, and models
    /// aren't user data, so `init` fails with
    /// [`ErrorCode::InvalidModelsDirectory`] there. Fit for a cache
    /// directory, and shareable by several clients.
    pub models_dir: std::path::PathBuf,
    /// How long the on-device model reading documents' attributes
    /// (GLiNER2.5, about 1.1 GB in memory) stays loaded unused before it's unloaded:
    /// with no scraper run going on and no upload reading attributes. Each
    /// scraper run loads it while setting up (see
    /// [`ProgressStep::SettingUp`]) and keeps it until it ends, and an
    /// upload loads it if it isn't. `None` for
    /// [`DEFAULT_ATTRIBUTE_MODEL_IDLE_TIMEOUT`].
    pub attribute_model_idle_timeout: Option<std::time::Duration>,
    /// Which background jobs the `Client` runs: see [`BackgroundJobs`]
    /// (`BackgroundJobs::default()` for all of them).
    pub background_jobs: BackgroundJobs,
    /// The verbosity of the SDK's internal logs.
    pub log_level: LogLevel,
    /// Called once for every log line emitted by the SDK, in addition to the
    /// usual terminal output, when set. Useful for callers with no
    /// terminal/stderr to inspect (in particular the Kotlin Multiplatform
    /// app).
    pub on_log: Option<Arc<dyn Fn(LogLevel, String) + Send + Sync>>,
    /// Called once for every changelog event consumed by the background
    /// sync job that `UsersService::create`/`login` start automatically
    /// (replaying persisted history, then continuing with the live tail —
    /// see `DocumentsService::start_sync`). Each changelog
    /// event is already reflected in local storage (readable via
    /// `DocumentsService::get`/`list`) by the time this is called; use it
    /// to react to changes rather than to populate the cache. `None` if the
    /// caller doesn't need to observe individual events.
    pub on_document_change: Option<Arc<dyn Fn(ChangelogEvent) + Send + Sync>>,
    /// Called once for every `fyde.progress.step`/`fyde.progress.update`
    /// call made by a scraper script running via `ScrapersService::run`, so
    /// the caller can render its own progress bar. Steps are a fixed set of
    /// [`ProgressStep`]s, never free text: word one for the user with
    /// [`ProgressStep::user_message`]. Scrapers can run in parallel, so it
    /// also gets the name the run was started under (`ScrapersService::run`'s
    /// `name`, or the installation id for `run_installed`), which tells concurrent
    /// runs' events apart. `None` if the caller doesn't need to observe
    /// scraper progress.
    pub on_scraper_progress: Option<OnScraperProgress>,
    /// Called once for every `fyde.input.ask(question)` call made by a
    /// running scraper script, and must return the answer to show for it —
    /// the call blocks until it does, so the caller should ask directly on
    /// screen rather than return immediately with a placeholder. Like
    /// `on_scraper_progress`, it gets the asking run's name first, so a
    /// caller running several scrapers at once can say which one is asking;
    /// the answer always goes back to that run alone. `None`
    /// means a scraper script calling `fyde.input.ask` fails immediately
    /// instead of blocking forever waiting for an answer that can never
    /// come.
    pub on_scraper_question: Option<OnScraperQuestion>,
    /// What scraper scripts' `fyde.browser` webviews run on: the
    /// `fyde-browser-wry` crate's engine on desktop, the app's native
    /// webview on mobile. `None` where there's none: `fyde.browser` calls
    /// then fail with [`ErrorCode::BrowserFailed`], as on a desktop with no
    /// display.
    pub browser_engine: Option<Arc<dyn browser::WebviewEngine>>,
}

/// A connection to a fyde server.
pub struct Client {
    attributes: Arc<dyn AttributesService>,
    documents: Arc<dyn DocumentsService>,
    folders: Arc<dyn FoldersService>,
    icons: Arc<dyn IconsService>,
    mcp: Arc<dyn McpService>,
    scrapers: Arc<dyn ScrapersService>,
    scripts: Arc<dyn ScriptsService>,
    server_state: Arc<dyn ServerStateService>,
    sessions: Arc<SessionsClient>,
    settings: Arc<dyn SettingsService>,
    sources_file: Arc<dyn SourcesFileService>,
    usage: Arc<dyn UsageService>,
    users: Arc<dyn UsersService>,
    /// The on-device models' background loading started by `init` (unless
    /// [`BackgroundJobs::model_preloading`] is off). Never read: it only
    /// exists so dropping the `Client` stops it.
    _model_loading: Option<domains::documents::ModelLoading>,
    /// The documents' thumbnails' background drawing started by `init`
    /// (unless [`BackgroundJobs::thumbnails`] is off). Never read: it only
    /// exists so dropping the `Client` stops it.
    _thumbnail_job: Option<domains::documents::ThumbnailJob>,
    /// The bin's background purge started by `init`, deleting for good the
    /// documents past their time there. Never read: it only exists so
    /// dropping the `Client` stops it.
    _bin_purge_job: domains::documents::BinPurgeJob,
    /// The scraper reports' background upload started by `init`. Never
    /// read: it only exists so dropping the `Client` stops it.
    _report_upload_job: domains::scrapers::ReportUploadJob,
    /// The locked handle to [`instance_lock_path`] (see [`lock_instance`]),
    /// held for as long as this `Client` lives. Never read: it only exists
    /// so dropping the `Client` releases the lock.
    _instance_lock: Option<std::fs::File>,
}

impl Client {
    /// Connects to a fyde server per `config`.
    ///
    /// Only one `Client` at a time may use a given [`Storage::Disk`] data
    /// directory and client name: this fails with
    /// [`ErrorCode::ClientAlreadyRunning`] while another one, in this
    /// process or any other, is still alive on them.
    pub async fn init(config: ClientConfig) -> Result<Self> {
        install_tracing(config.log_level, config.on_log.clone());
        let location = DatabaseLocation::resolve(&config.storage, &config.client_name)
            .context("failed to locate the local database")?;
        check_models_dir(&config.models_dir, &location).context("refused the models directory")?;
        // Before touching the database at all, so a second instance never
        // migrates, reads or syncs into the one the first is using.
        let instance_lock =
            lock_instance(&location).context("failed to lock the local database")?;
        let sqlite = open_database(&location)
            .await
            .context("failed to open the local database")?;
        let secrets =
            open_secrets(&location, &sqlite).context("failed to open the secrets storage")?;
        let channel = lazy_channel(config.url).context("failed to set up the server channel")?;
        let models = Arc::new(tools::models::ModelStore::new(config.models_dir));
        let embedder = domains::documents::init_embedder(models.clone());
        let ocr = domains::documents::init_ocr(models.clone());
        // Not preloaded: loaded when a scraper run sets up, or by the first
        // upload needing it, then unloaded once unused for a while.
        let span_finder = domains::documents::init_span_finder(
            models,
            config
                .attribute_model_idle_timeout
                .unwrap_or(DEFAULT_ATTRIBUTE_MODEL_IDLE_TIMEOUT),
        );
        // Downloaded and loaded as soon as the app starts (unless turned
        // off), so their first use (an upload or sync for the embedding
        // model, a scanned upload for OCR) doesn't wait for them.
        let jobs = config.background_jobs;
        let model_loading = jobs
            .model_preloading
            .then(|| domains::documents::start_model_loading(embedder.clone(), ocr.clone()));
        // Shared by uploads (which fill it), the sync job (which empties
        // it) and logout (which clears it).
        let embedding_cache = domains::documents::init_embedding_cache();
        // Woken by the indexer each time the sync job caches a document.
        // Started right away (unless turned off), so documents cached before
        // thumbnails were stored (or while the job was stopped) get theirs
        // too.
        let thumbnail_wake = Arc::new(domains::documents::ThumbnailWake::new());
        let thumbnail_job = jobs.thumbnails.then(|| {
            domains::documents::start_thumbnail_job(sqlite.pool().clone(), thumbnail_wake.clone())
        });
        let indexer = domains::documents::init_indexer(
            sqlite.pool().clone(),
            embedder.clone(),
            embedding_cache.clone(),
            thumbnail_wake,
        );

        let settings = domains::settings::init(sqlite.pool().clone());
        let sessions = domains::sessions::init(secrets.clone());
        let server_state = domains::server_state::init(channel.clone());
        // Shared by `scripts` (to publish script installations) and
        // `documents` (to publish documents and drive the sync job that
        // consumes every event, scripts' included).
        let changelog = domains::changelog::init(
            channel.clone(),
            sqlite.pool().clone(),
            settings.clone(),
            secrets.clone(),
            sessions.clone(),
            server_state.clone(),
            indexer.clone(),
            domains::folders::init_applier(sqlite.pool().clone()),
        )
        .await
        .context("failed to initialize changelog service")?;
        let folders = domains::folders::init(sqlite.pool().clone(), changelog.clone());
        let icons = domains::icons::init(channel.clone(), sessions.clone(), sqlite.pool().clone());
        let scripts = domains::scripts::init(
            channel.clone(),
            sessions.clone(),
            sqlite.pool().clone(),
            changelog.clone(),
            folders.clone(),
        );
        let sources_file = domains::sources_file::init(scripts.clone(), folders.clone());
        let usage = domains::usage::init(channel.clone(), sessions.clone());
        let attributes =
            domains::documents::attributes::init(sqlite.pool().clone(), changelog.clone());
        // Not a `BackgroundJobs` switch: off, documents would never leave
        // the bin on this device. Only publishes while sync is caught up.
        let bin_purge_job =
            domains::documents::start_bin_purge_job(sqlite.pool().clone(), changelog.clone());
        let documents = domains::documents::init(
            sqlite.pool().clone(),
            changelog,
            attributes.clone(),
            indexer,
            embedder,
            embedding_cache.clone(),
            folders.clone(),
            ocr,
            span_finder.clone(),
            config.on_document_change,
        );
        let mcp = domains::mcp::init(
            settings.clone(),
            secrets.clone(),
            documents.clone(),
            folders.clone(),
        );
        let users = domains::users::init(
            channel.clone(),
            settings.clone(),
            secrets,
            sessions.clone(),
            sqlite.clone(),
            Arc::new(client_directory(&location).context("failed to set up the client directory")?),
            documents.clone(),
            embedding_cache,
            mcp.lifecycle.clone(),
            jobs.sync,
        )
        .await
        .context("failed to initialize users service")?;
        // Woken each time a scraper run's report is completed. Started
        // right away, so reports left from before (or that failed to
        // upload) go too.
        let report_upload_wake = Arc::new(domains::scrapers::ReportUploadWake::new());
        let report_upload_job = domains::scrapers::start_report_upload_job(
            sqlite.pool().clone(),
            channel.clone(),
            sessions.clone(),
            &config.client_name,
            report_upload_wake.clone(),
        );
        let scrapers = domains::scrapers::init(
            domains::scrapers::StorageConfig::Sqlite(sqlite.pool().clone()),
            documents.clone(),
            Some(span_finder),
            config.on_scraper_progress,
            config.on_scraper_question,
            config.browser_engine,
            Some(report_upload_wake),
        );

        // A session may already be open from a previous run (the token is
        // persisted in `secrets`, not just held in memory — see
        // `users::mod`'s doc comment) — in that case `create`/`login` won't
        // run again to start it, so start it here instead.
        if jobs.sync
            && sessions
                .is_connected()
                .await
                .context("failed to check for a session to sync")?
        {
            documents
                .start_sync()
                .await
                .context("failed to start changelog sync")?;
        }
        // Enabled on a previous run: listening again. Never fails `init`.
        mcp.lifecycle.resume().await;

        Ok(Self {
            attributes,
            documents,
            folders,
            icons,
            mcp: mcp.service,
            scrapers,
            scripts,
            server_state,
            sessions,
            settings: domains::settings::public(settings),
            sources_file,
            usage,
            users,
            _model_loading: model_loading,
            _thumbnail_job: thumbnail_job,
            _bin_purge_job: bin_purge_job,
            _report_upload_job: report_upload_job,
            _instance_lock: instance_lock,
        })
    }

    /// Returns a reference to the client's documents service.
    pub fn documents(&self) -> &dyn DocumentsService {
        self.documents.as_ref()
    }

    /// Returns a reference to the client's folders service.
    pub fn folders(&self) -> &dyn FoldersService {
        self.folders.as_ref()
    }

    /// Returns a reference to the client's attributes service: the
    /// definitions document attributes are checked against.
    pub fn attributes(&self) -> &dyn AttributesService {
        self.attributes.as_ref()
    }

    /// Returns a reference to the client's users service.
    pub fn users(&self) -> &dyn UsersService {
        self.users.as_ref()
    }

    /// Returns a reference to the client's settings service, for the
    /// caller's own key/value settings. Its keys are kept apart from the
    /// ones the SDK stores in the same table, so none can read or change
    /// SDK state.
    pub fn settings(&self) -> &dyn SettingsService {
        self.settings.as_ref()
    }

    /// Returns a reference to the client's server_state service.
    pub fn server_state(&self) -> &dyn ServerStateService {
        self.server_state.as_ref()
    }

    /// Returns a reference to the client's scripts service.
    pub fn scripts(&self) -> &dyn ScriptsService {
        self.scripts.as_ref()
    }

    /// Returns a reference to the client's sources file service: exporting
    /// installations to an encrypted file, and importing one.
    pub fn sources_file(&self) -> &dyn SourcesFileService {
        self.sources_file.as_ref()
    }

    /// Returns a reference to the client's icons service: the images shown
    /// for other entities (e.g. [`ScriptMetadata::icon_id`]), cached
    /// locally.
    pub fn icons(&self) -> &dyn IconsService {
        self.icons.as_ref()
    }

    /// Returns a reference to the client's local MCP server service: lets
    /// AI assistants on this device read and organize the vault (see
    /// [`McpService::enable`]). Stopped when the `Client` is dropped.
    pub fn mcp(&self) -> &dyn McpService {
        self.mcp.as_ref()
    }

    /// Returns a reference to the client's usage service.
    pub fn usage(&self) -> &dyn UsageService {
        self.usage.as_ref()
    }

    /// Returns a reference to the client's scrapers service.
    pub fn scrapers(&self) -> &dyn ScrapersService {
        self.scrapers.as_ref()
    }

    /// Returns `err`'s user-facing wording (see [`Error::user_message`]) in
    /// the language the user picked via [`UsersService::set_language`],
    /// falling back to the device's system language if they never picked
    /// one — or if reading their preference fails, since this is meant to
    /// be called while already reporting a failure.
    pub async fn user_message(&self, err: &Error) -> &'static str {
        err.user_message(&self.language().await)
    }

    /// The language user-facing wording should be in: the one the user
    /// picked via [`UsersService::set_language`], falling back to the
    /// device's system language if they never picked one or reading their
    /// preference fails.
    pub async fn language(&self) -> String {
        match self.users.get_language().await {
            Ok(Some(language)) => language,
            Ok(None) | Err(_) => domains::users::system_language(),
        }
    }

    /// Persists `token` in the OS credential store as the session token
    /// attached to every subsequent authenticated request, overwriting any
    /// token already stored. `UsersService::create`/`login` already do this
    /// as part of opening a session; this is for restoring a
    /// previously-issued token (e.g. one a caller kept across app restarts)
    /// without a network round trip.
    pub async fn save_new_session(&self, token: &str) -> Result<()> {
        self.sessions()
            .save_new_session(token, SecretLocation::SecureStorage)
            .await
    }

    /// Returns whether a session token is currently persisted, i.e. a
    /// `UsersService::create`/`login` or [`Self::save_new_session`] call
    /// succeeded and `UsersService::logout` hasn't been called since (nor
    /// has the server rejected the session).
    pub async fn is_connected(&self) -> Result<bool> {
        self.sessions().is_connected().await
    }

    /// Returns a reference to the client's sessions service. Returns the
    /// concrete `SessionsClient` rather than a trait object, like
    /// [`domains::sessions::init`], since `sessions::Service` is not
    /// object-safe. `pub(crate)` rather than `pub` since `sessions::Service`
    /// itself is internal plumbing, not part of the SDK's public API.
    pub(crate) fn sessions(&self) -> &SessionsClient {
        self.sessions.as_ref()
    }
}

/// Routes the SDK's `tracing` output to the terminal and, when set, to
/// `on_log`. The SDK's own targets log at `log_level`, while dependencies
/// (bridged from the `log` crate as well as native `tracing` ones) are capped
/// at WARN so their internals don't drown the SDK's logs.
/// Every span also logs its busy/idle time to the terminal when it closes, to
/// show where time goes (e.g. `upload`'s PDF parsing, at DEBUG).
/// With the `tokio-console` feature, also serves the runtime's tasks to
/// `tokio-console`; that layer stays outside the filter above, which would
/// otherwise drop the `tokio`/`runtime` events it reads.
/// Does nothing when a subscriber is already installed, by the consuming
/// binary or by a previous `Client::init` call: a library must not panic over
/// it, nor start a second console server. Once it has installed one, it also
/// logs panics through it (see [`tools::log::install_panic_hook`]), which
/// would otherwise only reach stderr.
fn install_tracing(
    log_level: LogLevel,
    on_log: Option<Arc<dyn Fn(LogLevel, String) + Send + Sync>>,
) {
    use tracing_subscriber::filter::{LevelFilter, Targets};
    use tracing_subscriber::fmt::format::FmtSpan;
    use tracing_subscriber::prelude::*;
    if tracing::dispatcher::has_been_set() {
        return;
    }
    let level = LevelFilter::from(log_level);
    let filter = Targets::new()
        .with_default(level.min(LevelFilter::WARN))
        .with_target("fyde_sdk", level)
        .with_target("fyde::scrapers", level);
    let callback_layer = on_log.map(|callback| CallbackLayer { callback });
    let logs = tracing_subscriber::fmt::layer()
        .with_span_events(FmtSpan::CLOSE)
        .and_then(callback_layer)
        .with_filter(filter);
    let subscriber = tracing_subscriber::registry().with(logs);
    #[cfg(feature = "tokio-console")]
    let subscriber = subscriber.with(console_subscriber::spawn());
    if subscriber.try_init().is_ok() {
        tools::log::install_panic_hook();
    }
}

/// Where a [`Client`]'s local database lives, once its [`Storage`] and
/// client name are resolved together.
enum DatabaseLocation {
    /// The database file itself (see [`client_database_path`]).
    Disk(std::path::PathBuf),
    Memory,
}

impl DatabaseLocation {
    fn resolve(storage: &Storage, client_name: &str) -> Result<Self> {
        validate_client_name(client_name).context("refused the client name")?;
        Ok(match storage {
            Storage::Disk(data_dir) => Self::Disk(client_database_path(data_dir, client_name)?),
            Storage::Memory => Self::Memory,
        })
    }
}

/// File name of the local database inside a client's own directory.
const DATABASE_FILE_NAME: &str = "fyde.db";

/// Rejects a client name that isn't a single, unambiguous path segment
/// (e.g. `..`, `a/b`, an empty or hidden name), so it can never point a
/// client's database outside its data directory or into another client's.
fn validate_client_name(client_name: &str) -> Result<()> {
    let valid = (1..=64).contains(&client_name.len())
        && !client_name.starts_with('.')
        && client_name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    if !valid {
        return Err(ErrorKind::InvalidClientName(client_name.to_string()).into());
    }
    Ok(())
}

/// The database path of the client named `client_name` under `data_dir`:
/// `<data_dir>/<client_name>/fyde.db`, creating that directory (owner-only
/// on Unix) if it doesn't exist yet.
fn client_database_path(
    data_dir: &std::path::Path,
    client_name: &str,
) -> Result<std::path::PathBuf> {
    let client_dir = data_dir.join(client_name);
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(&client_dir).with_context(|| {
        format!(
            "failed to create local data directory {}",
            client_dir.display()
        )
    })?;
    Ok(client_dir.join(DATABASE_FILE_NAME))
}

/// Rejects a `models_dir` inside the client directory of the database at
/// `location`, which logout empties. Compares absolute paths with `.` and
/// `..` resolved lexically, since `models_dir` may not exist yet.
fn check_models_dir(models_dir: &std::path::Path, location: &DatabaseLocation) -> Result<()> {
    let DatabaseLocation::Disk(database) = location else {
        return Ok(());
    };
    let client_dir = client_dir_of(database).context("failed to check the models directory")?;
    let normalized = |path: &std::path::Path| {
        std::path::absolute(path)
            .map(|path| lexically_normalized(&path))
            .with_context(|| format!("failed to resolve the path {}", path.display()))
    };
    let models = normalized(models_dir)?;
    let client = normalized(client_dir)?;
    if models.starts_with(&client) {
        return Err(ErrorKind::InvalidModelsDirectory { models, client }.into());
    }
    Ok(())
}

/// `path` with its `.` components dropped and each `..` removing the
/// component before it.
fn lexically_normalized(path: &std::path::Path) -> std::path::PathBuf {
    use std::path::Component;

    let mut normalized = std::path::PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other),
        }
    }
    normalized
}

/// Opens the local SQLite database at `location`.
async fn open_database(location: &DatabaseLocation) -> Result<Arc<SqliteClient>> {
    let sqlite = match location {
        DatabaseLocation::Disk(path) => SqliteClient::connect_at(path.clone()).await,
        DatabaseLocation::Memory => SqliteClient::connect_with(sql::IN_MEMORY_DB).await,
    }
    .context("failed to open local database")?;
    Ok(Arc::new(sqlite))
}

/// The lock file making a client the only one using the database at
/// `path`: `fyde.db.lock`, beside the database itself.
fn instance_lock_path(path: &std::path::Path) -> std::path::PathBuf {
    let mut lock = path.as_os_str().to_os_string();
    lock.push(".lock");
    lock.into()
}

/// Takes an exclusive, `flock`-backed lock on [`instance_lock_path`] for the
/// database at `location`, failing with [`ErrorKind::ClientAlreadyRunning`]
/// if another `Client` — in another process, or this one — already holds
/// it. Returns the locked handle, which keeps the lock until it's dropped;
/// the OS releases it as well if the process exits without dropping it
/// (e.g. a crash), so it can never outlive the client holding it. Nothing
/// for an in-memory database, which no other client can open.
fn lock_instance(location: &DatabaseLocation) -> Result<Option<std::fs::File>> {
    let DatabaseLocation::Disk(path) = location else {
        return Ok(None);
    };
    let lock_path = instance_lock_path(path);
    let file = std::fs::File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("failed to open instance lock file {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(std::fs::TryLockError::WouldBlock) => {
            Err(ErrorKind::ClientAlreadyRunning(lock_path).into())
        }
        Err(std::fs::TryLockError::Error(err)) => Err(err)
            .with_context(|| format!("failed to lock instance lock file {}", lock_path.display())),
    }
}

/// The directory holding the database at `location`, which `logout` empties
/// of everything but the database itself (wiped in place instead, since the
/// `Client` keeps it open) and its instance lock (see
/// [`instance_lock_path`]), which the `Client` holds. Nothing for an
/// in-memory database, which keeps no files.
fn client_directory(location: &DatabaseLocation) -> Result<ClientDirectory> {
    match location {
        DatabaseLocation::Disk(path) => {
            let mut keep = sql::database_files(path);
            keep.push(instance_lock_path(path));
            Ok(ClientDirectory::Disk {
                dir: client_dir_of(path)
                    .context("failed to find the client directory")?
                    .to_path_buf(),
                keep,
            })
        }
        DatabaseLocation::Memory => Ok(ClientDirectory::Memory),
    }
}

/// The client directory holding the database at `database` (its parent: a
/// disk database is always `<dir>/<client_name>/fyde.db`).
fn client_dir_of(database: &std::path::Path) -> Result<&std::path::Path> {
    database.parent().ok_or_else(|| {
        ErrorKind::Io(std::io::Error::other(format!(
            "the database path {} has no parent directory",
            database.display()
        )))
        .into()
    })
}

/// Opens the secrets store matching `location`. Secrets (master key, session
/// token) live in the OS credential store next to an on-disk database, and
/// only in `sqlite` itself on a device without one whose user explicitly
/// accepted it (see `UsersService::create`'s `allow_insecure_storage`); an
/// in-memory client keeps them in memory, like everything else.
fn open_secrets(
    location: &DatabaseLocation,
    sqlite: &SqliteClient,
) -> Result<Arc<dyn domains::secrets::Service>> {
    domains::secrets::init(
        match location {
            DatabaseLocation::Disk(path) => domains::secrets::StorageConfig::Keystore {
                database_path: path,
            },
            DatabaseLocation::Memory => domains::secrets::StorageConfig::Memory,
        },
        sqlite.pool().clone(),
    )
    .context("failed to initialize secrets store")
}

/// Builds the gRPC channel to `url`. Opened lazily: `connect_lazy` doesn't
/// dial the server here, only once some call actually needs it (see each
/// domain's `grpc_client.rs`). The resulting `Channel` is cheap to clone and
/// shared by every domain's gRPC client, so they all reuse the same
/// underlying HTTP/2 connection instead of opening one each.
fn lazy_channel(url: String) -> Result<Channel> {
    let mut endpoint =
        Endpoint::from_shared(url).map_err(|err| ErrorKind::InvalidEndpoint(err.to_string()))?;
    // `from_shared` leaves TLS off even for `https://` URLs (only tonic's
    // hidden `Endpoint::new` turns it on by itself), which would otherwise
    // fail every call with "HttpsUriWithoutTlsSupport".
    if endpoint.uri().scheme_str() == Some("https") {
        endpoint = endpoint
            .tls_config(ClientTlsConfig::new().with_webpki_roots())
            .map_err(|err| ErrorKind::InvalidEndpoint(format!("failed to configure TLS: {err}")))?;
    }
    Ok(endpoint.connect_lazy())
}

/// Testing hook, not part of the supported API: makes every [`Client`]
/// created afterwards in this process with [`Storage::Disk`] keep its
/// secrets (master key, session token) in an in-process store instead of
/// the OS credential store — they survive dropping and re-`init`ing a
/// `Client`, but not the process, and the machine's real keychain is never
/// touched. For end-to-end tests that must not depend on (or leave entries
/// behind in) a desktop keychain, which a headless runner may not even have.
#[doc(hidden)]
pub fn use_in_process_keystore_for_tests() -> Result<()> {
    domains::secrets::use_in_process_store()
}

/// Fixture builders for the SDK's own types, filled with
/// random-but-plausible data and overridable field by field, for other
/// crates' tests (e.g. the application's native bindings, which mirror these
/// types). Only built with the `testing` feature, never meant for
/// production code.
#[cfg(feature = "testing")]
pub mod testing {
    pub use crate::domains::documents::{
        FakeChangelogEvent, FakeDocument, FakeMetadata, FakeTrashedDocument,
    };
    pub use crate::domains::folders::FakeFolder;
    pub use crate::domains::mcp::FakeMcpServer;
    pub use crate::domains::scripts::FakeScript;
    pub use crate::domains::users::FakeOpenSession;
}

/// Builds a standalone [`ScrapersService`] for local/dev use — no
/// [`Client`], no fyde server connection, no OPAQUE login, no changelog
/// sync. Meant for a CLI runner (ported from `demo-rust-fyde`) that just
/// runs Lua scraper scripts and keeps their output on disk.
///
/// Cookies, session data and per-run debug reports persist as JSON files
/// under `storage_dir` (one subdirectory per sub-domain, created if missing
/// — see [`domains::scrapers::StorageConfig::File`]) rather than in a SQLite
/// database: a standalone CLI runner has no reason to pull in a local
/// database just for this, unlike [`Client`], which already has one for
/// everything else it persists. Documents a script saves via
/// `fyde.save_document` are written as plain files under
/// `documents_dir/scraper_name` instead of being encrypted and uploaded —
/// see [`domains::documents::init_dev`] — so documents from different
/// scrapers never collide or mix together under the same `documents_dir`.
/// `on_progress`/`on_question`/`browser_engine` are the same as
/// [`ClientConfig::on_scraper_progress`]/[`ClientConfig::on_scraper_question`]/
/// [`ClientConfig::browser_engine`].
pub async fn init_dev_scrapers(
    storage_dir: std::path::PathBuf,
    documents_dir: std::path::PathBuf,
    scraper_name: impl Into<String>,
    on_progress: Option<OnScraperProgress>,
    on_question: Option<OnScraperQuestion>,
    browser_engine: Option<Arc<dyn browser::WebviewEngine>>,
) -> Result<Arc<dyn ScrapersService>> {
    let documents = domains::documents::init_dev(documents_dir, scraper_name);

    Ok(domains::scrapers::init(
        domains::scrapers::StorageConfig::File(storage_dir),
        documents,
        // The dev documents service reads no attributes.
        None,
        on_progress,
        on_question,
        browser_engine,
        // Reports kept as files are never uploaded.
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A file to pass as a `models_dir`: the background model loading
    /// `Client::init` starts can't create the directory there, so fails
    /// without touching the network.
    fn unusable_models_dir() -> tempfile::NamedTempFile {
        tempfile::NamedTempFile::new().unwrap()
    }

    #[tokio::test]
    async fn init_rejects_a_malformed_url() {
        let config = ClientConfig {
            url: "not a valid uri".to_string(),
            client_name: "test".to_string(),
            storage: Storage::Memory,
            models_dir: std::env::temp_dir().join("fyde-sdk-test-models"),
            attribute_model_idle_timeout: None,
            background_jobs: BackgroundJobs::default(),
            log_level: LogLevel::Off,
            on_log: None,
            on_document_change: None,
            on_scraper_progress: None,
            on_scraper_question: None,
            browser_engine: None,
        };

        let err = match Client::init(config).await {
            Ok(_) => panic!("a malformed url must be rejected"),
            Err(err) => err,
        };

        assert_eq!(err.code(), ErrorCode::InvalidServerUrl);
    }

    #[test]
    fn validate_client_name_accepts_a_single_safe_path_segment() {
        for name in ["desktop", "android", "fyde-scripts", "a_b.c", "X1"] {
            assert!(
                validate_client_name(name).is_ok(),
                "{name:?} must be accepted"
            );
        }
    }

    #[test]
    fn validate_client_name_rejects_anything_else() {
        let too_long = "a".repeat(65);
        for name in [
            "",
            ".",
            "..",
            ".hidden",
            "a/b",
            "a\\b",
            "../x",
            "with space",
            "é",
            &too_long,
        ] {
            let err = validate_client_name(name).expect_err(name);
            assert_eq!(err.code(), ErrorCode::InvalidClientName, "{name:?}");
        }
    }

    #[test]
    fn resolve_puts_each_client_in_its_own_subdirectory() {
        let data_dir = std::env::temp_dir().join(format!("fyde-sdk-test-{}", uuid::Uuid::now_v7()));
        let storage = Storage::Disk(data_dir.clone());

        let paths: Vec<_> = ["desktop", "android"]
            .into_iter()
            .map(
                |name| match DatabaseLocation::resolve(&storage, name).unwrap() {
                    DatabaseLocation::Disk(path) => path,
                    DatabaseLocation::Memory => panic!("a disk storage must resolve to a file"),
                },
            )
            .collect();

        assert_eq!(paths[0], data_dir.join("desktop").join(DATABASE_FILE_NAME));
        assert_eq!(paths[1], data_dir.join("android").join(DATABASE_FILE_NAME));
        assert!(data_dir.join("desktop").is_dir());
        assert!(data_dir.join("android").is_dir());
        std::fs::remove_dir_all(&data_dir).unwrap();
    }

    #[test]
    fn client_directory_keeps_only_the_open_database_and_changelog_lock() {
        let client_dir = std::path::PathBuf::from("/data/desktop");
        let database = client_dir.join(DATABASE_FILE_NAME);

        let ClientDirectory::Disk { dir, mut keep } =
            client_directory(&DatabaseLocation::Disk(database)).unwrap()
        else {
            panic!("a disk database must have a client directory");
        };
        keep.sort();

        assert_eq!(dir, client_dir);
        assert_eq!(
            keep,
            [
                "fyde.db",
                "fyde.db-journal",
                "fyde.db-shm",
                "fyde.db-wal",
                "fyde.db.lock",
            ]
            .map(|name| client_dir.join(name))
        );
    }

    #[test]
    fn resolve_rejects_an_invalid_client_name_even_in_memory() {
        let err = match DatabaseLocation::resolve(&Storage::Memory, "..") {
            Ok(_) => panic!("an invalid client name must be rejected"),
            Err(err) => err,
        };

        assert_eq!(err.code(), ErrorCode::InvalidClientName);
    }

    #[test]
    fn lock_instance_admits_a_single_holder_at_a_time() {
        let data_dir = std::env::temp_dir().join(format!("fyde-sdk-test-{}", uuid::Uuid::now_v7()));
        let location = DatabaseLocation::resolve(&Storage::Disk(data_dir.clone()), "desktop")
            .expect("a valid client name must resolve");

        let first = lock_instance(&location).expect("the first lock must succeed");
        assert!(data_dir.join("desktop").join("fyde.db.lock").is_file());
        let err = lock_instance(&location).expect_err("a second lock must fail");
        assert_eq!(err.code(), ErrorCode::ClientAlreadyRunning);

        drop(first);
        lock_instance(&location).expect("the lock must be free once released");
        std::fs::remove_dir_all(&data_dir).unwrap();
    }

    #[test]
    fn lock_instance_never_locks_an_in_memory_database() {
        assert!(lock_instance(&DatabaseLocation::Memory).unwrap().is_none());
        assert!(lock_instance(&DatabaseLocation::Memory).unwrap().is_none());
    }

    #[tokio::test]
    async fn init_fails_while_another_client_uses_the_same_data_directory() {
        use_in_process_keystore_for_tests().unwrap();
        let data_dir = std::env::temp_dir().join(format!("fyde-sdk-test-{}", uuid::Uuid::now_v7()));
        let models_dir = unusable_models_dir();
        let config = || ClientConfig {
            url: "http://127.0.0.1:1".to_string(),
            client_name: "desktop".to_string(),
            storage: Storage::Disk(data_dir.clone()),
            models_dir: models_dir.path().to_path_buf(),
            attribute_model_idle_timeout: None,
            background_jobs: BackgroundJobs::default(),
            log_level: LogLevel::Off,
            on_log: None,
            on_document_change: None,
            on_scraper_progress: None,
            on_scraper_question: None,
            browser_engine: None,
        };

        let first = Client::init(config()).await.unwrap();
        let err = match Client::init(config()).await {
            Ok(_) => panic!("a second client on the same data directory must be rejected"),
            Err(err) => err,
        };
        assert_eq!(err.code(), ErrorCode::ClientAlreadyRunning);

        drop(first);
        Client::init(config()).await.unwrap();
        std::fs::remove_dir_all(&data_dir).unwrap();
    }

    #[test]
    fn check_models_dir_rejects_a_dir_inside_the_client_directory() {
        let data_dir = std::path::PathBuf::from("/data");
        let location = DatabaseLocation::Disk(data_dir.join("desktop").join(DATABASE_FILE_NAME));

        for models_dir in [
            data_dir.join("desktop"),
            data_dir.join("desktop").join("models"),
            data_dir.join("desktop").join(".").join("models"),
            data_dir
                .join("other")
                .join("..")
                .join("desktop")
                .join("models"),
        ] {
            let err = check_models_dir(&models_dir, &location).expect_err("must be rejected");
            assert_eq!(
                err.code(),
                ErrorCode::InvalidModelsDirectory,
                "{models_dir:?}"
            );
        }
    }

    #[test]
    fn check_models_dir_accepts_a_dir_outside_the_client_directory() {
        let data_dir = std::path::PathBuf::from("/data");
        let location = DatabaseLocation::Disk(data_dir.join("desktop").join(DATABASE_FILE_NAME));

        for models_dir in [
            data_dir.clone(),
            data_dir.join("models"),
            data_dir.join("desktop-models"),
            data_dir.join("desktop").join("..").join("models"),
            std::path::PathBuf::from("/cache/models"),
        ] {
            check_models_dir(&models_dir, &location)
                .unwrap_or_else(|err| panic!("{models_dir:?} must be accepted: {err}"));
        }
    }

    #[test]
    fn check_models_dir_accepts_anything_for_an_in_memory_database() {
        check_models_dir(std::path::Path::new("/anywhere"), &DatabaseLocation::Memory).unwrap();
    }

    #[test]
    fn lexically_normalized_resolves_dot_components() {
        assert_eq!(
            lexically_normalized(std::path::Path::new("/a/./b/../c/./d/..")),
            std::path::Path::new("/a/c")
        );
    }

    #[tokio::test]
    async fn init_rejects_a_models_dir_inside_the_client_directory() {
        let root = tempfile::tempdir().unwrap();

        let err = match Client::init(ClientConfig {
            url: "http://127.0.0.1:1".to_string(),
            client_name: "desktop".to_string(),
            storage: Storage::Disk(root.path().to_path_buf()),
            models_dir: root.path().join("desktop").join("models"),
            attribute_model_idle_timeout: None,
            background_jobs: BackgroundJobs::default(),
            log_level: LogLevel::Off,
            on_log: None,
            on_document_change: None,
            on_scraper_progress: None,
            on_scraper_question: None,
            browser_engine: None,
        })
        .await
        {
            Ok(_) => panic!("a models dir inside the client directory must be rejected"),
            Err(err) => err,
        };

        assert_eq!(err.code(), ErrorCode::InvalidModelsDirectory);
    }
}
