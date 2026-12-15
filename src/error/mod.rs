//! The SDK's single error type, [`Error`], returned by every public method.
//!
//! An [`Error`] carries three things:
//!
//! - a stable [`ErrorCode`], unique per kind of failure, for callers to
//!   branch on (and for users to quote to support) — see [`Error::code`];
//! - the original, technical error it was raised from, with every context
//!   message attached on its way up — see [`Error::original`] and its
//!   `Display`, meant for logs, never for end users;
//! - a user-friendly wording of the failure, in the user's selected
//!   language — see [`Error::user_message`].
//!
//! Inside the crate, failures are raised as an [`ErrorKind`] (converted
//! into an [`Error`] by `?`/`.into()`) and annotated on their way up with
//! [`ErrorContext`].

mod messages;

pub(crate) use messages::Language;

use std::fmt;

/// Expands `$callback!` with every [`ErrorCode`] variant, its doc comment
/// and its numeric value, so [`ErrorCode`] itself, and any type a caller
/// mirrors it with (e.g. the error type of the application's native
/// bindings), are generated from this one list instead of duplicating it.
#[macro_export]
macro_rules! for_each_error_code {
    ($callback:ident) => {
        $callback! {
            /// A local file couldn't be read or written.
            Io = 1001,
            /// The local database couldn't be read or written.
            Database = 1002,
            /// The local database couldn't be migrated to the current schema.
            DatabaseMigration = 1003,
            /// The local data directory couldn't be located.
            DataDirectory = 1004,
            /// Some locally stored or exchanged JSON was malformed.
            Json = 1005,
            /// A value couldn't be serialized to MessagePack.
            MessagePackEncode = 1006,
            /// Some locally stored or exchanged MessagePack was malformed.
            MessagePackDecode = 1007,
            /// An identifier wasn't a valid UUID.
            InvalidUuid = 1008,
            /// A value wasn't a valid integer.
            InvalidInteger = 1009,
            /// A background task crashed or was cancelled.
            TaskFailed = 1010,
            /// The client name a `Client` was configured with isn't usable
            /// as the name of its local data directory.
            InvalidClientName = 1011,
            /// Another instance of this client is already running on the
            /// same local data directory: only one may use it at a time.
            ClientAlreadyRunning = 1012,
            /// The models directory a `Client` was configured with is
            /// inside its own client directory, which logout empties.
            InvalidModelsDirectory = 1013,
            /// Encrypting or decrypting data failed.
            Encryption = 1101,
            /// The OS credential store (Keychain, Secret Service, ...) failed.
            CredentialStore = 1102,
            /// No OS credential store is usable on this device, and the
            /// account's secrets weren't allowed to fall back to the local
            /// database (see `UsersService::create`'s `allow_insecure_storage`).
            SecureStorageUnavailable = 1103,
            /// An on-device model's files couldn't be downloaded, for a
            /// reason worth retrying later (network, timeout, server error).
            ModelDownloadFailed = 1201,
            /// A downloaded model file didn't match its pinned size or
            /// SHA-256 checksum, so it was discarded.
            ModelCorrupted = 1202,
            /// An on-device model couldn't be loaded: its file or its
            /// tokenizer is unusable.
            ModelLoadFailed = 1203,
            /// An on-device model's files are no longer served where this
            /// version of the SDK expects them: retrying won't help, only
            /// an update will.
            ModelUnavailable = 1204,
            /// The local MCP server couldn't listen on its port, which
            /// another program is probably using already.
            McpServerPortUnavailable = 1301,
            /// A call to one of the local MCP server's tools had arguments
            /// it can't act on (e.g. both or neither of a file's path and
            /// content).
            InvalidMcpToolArguments = 1302,
            /// The configured server URL is malformed.
            InvalidServerUrl = 2001,
            /// No connection could be established with the server.
            ServerUnreachable = 2002,
            /// The server answered with something the SDK can't make sense of.
            InvalidServerResponse = 2003,
            /// The server is temporarily unavailable (gRPC `UNAVAILABLE`).
            ServerUnavailable = 2004,
            /// The server didn't answer in time (gRPC `DEADLINE_EXCEEDED`).
            ServerTimeout = 2005,
            /// The request was cancelled before completing (gRPC `CANCELLED`).
            RequestCancelled = 2006,
            /// The server refused a call made without a session (gRPC
            /// `UNAUTHENTICATED`). A call made *with* a session the server
            /// no longer accepts fails with [`ErrorCode::SessionExpired`]
            /// instead.
            Unauthenticated = 2007,
            /// The account isn't allowed to do this (gRPC `PERMISSION_DENIED`).
            PermissionDenied = 2008,
            /// The server has no such resource (gRPC `NOT_FOUND`).
            NotFoundOnServer = 2009,
            /// The resource already exists on the server, e.g. a taken
            /// username (gRPC `ALREADY_EXISTS`).
            AlreadyExists = 2010,
            /// The server rejected the request as invalid (gRPC
            /// `INVALID_ARGUMENT`/`OUT_OF_RANGE`).
            InvalidRequest = 2011,
            /// The server refused the request in its current state (gRPC
            /// `FAILED_PRECONDITION`/`ABORTED`).
            FailedPrecondition = 2012,
            // 2013 (RateLimited) is retired: never reuse it. The server only
            // answers `RESOURCE_EXHAUSTED` for a quota: see QuotaExceeded.
            /// The server doesn't support this operation (gRPC `UNIMPLEMENTED`).
            NotSupportedByServer = 2014,
            /// The server failed internally (gRPC `INTERNAL`/`UNKNOWN`/`DATA_LOSS`).
            ServerError = 2015,
            /// The user's quotas don't allow this: too many sources
            /// enabled, storage full, ... (gRPC `RESOURCE_EXHAUSTED`).
            QuotaExceeded = 2016,
            /// Wrong username or password.
            InvalidCredentials = 3001,
            /// A session is already open on this device.
            AlreadyLoggedIn = 3002,
            /// The server rejected this device's session token (expired,
            /// revoked or otherwise invalid), so the SDK logged the user out
            /// locally: they must log in again.
            SessionExpired = 3003,
            /// A new password (at `UsersService::create` or
            /// `change_password`) is too easy to guess: its
            /// `UsersService::analyze_password` strength is `Weak`.
            WeakPassword = 3004,
            /// A recovery key (at `UsersService::recover_account`) isn't a
            /// valid one, or isn't the account's current one.
            InvalidRecoveryKey = 3005,
            /// This device has no username cached for the open session
            /// (opened before the SDK cached it), so `change_password` can't
            /// verify the current password: the user must sign in again.
            UsernameUnknown = 3006,
            /// The operation needs an open session on this device, and
            /// there is none: the user must sign in first.
            NotSignedIn = 3007,
            /// This user can't be deleted from the app (an administrator):
            /// another administrator has to.
            UserDeletionRefused = 3008,
            /// The document's file type isn't supported.
            UnsupportedDocumentExtension = 4001,
            /// A PDF document couldn't be read.
            UnreadablePdf = 4003,
            /// A changelog event was malformed.
            InvalidChangelogEvent = 4004,
            // 4005 (InvalidCategory) is retired: never reuse it.
            // 4006 (InvalidSubcategory) is retired: never reuse it.
            // 4007 (InvalidPurpose) is retired: never reuse it.
            /// A document search's parameters were invalid.
            InvalidSearchQuery = 4008,
            /// A document with the same content is already saved locally.
            DuplicateDocument = 4009,
            /// A document's type is unknown.
            InvalidDocumentType = 4010,
            // 4011 (MismatchedSubcategory) is retired: never reuse it.
            // 4012 (InvalidSubject) is retired: never reuse it.
            /// A document's attribute has an unknown type, a value that
            /// doesn't match its type, or an invalid name; or a document
            /// has too many of them.
            InvalidAttribute = 4013,
            /// A document is too large to be saved: its encrypted event
            /// wouldn't fit in the largest message the server accepts.
            DocumentTooLarge = 4014,
            /// A folder's name is empty, too long or has control characters.
            InvalidFolderName = 4015,
            /// Another folder in the same place already has this name.
            FolderNameTaken = 4016,
            /// No such folder (it may not have synced to this device yet).
            FolderNotFound = 4017,
            /// A folder can't move into itself or one of its subfolders.
            InvalidFolderMove = 4018,
            // 4019 (InvalidFolderDescription) is retired: never reuse it.
            /// A top-level folder lacks its colour and icon, or a subfolder
            /// was given one (it shows its top-level folder's).
            InvalidFolderAppearance = 4020,
            /// No such document (it may not have synced to this device yet).
            DocumentNotFound = 4021,
            /// How long documents stay in the bin was set outside 1 to 365
            /// days.
            InvalidBinRetention = 4022,
            /// No attribute of the user's own has this name (it may not have
            /// synced to this device yet).
            AttributeNotFound = 4023,
            /// A default attribute can't be defined again nor removed: an
            /// attribute of the user's own can't take its name.
            DefaultAttribute = 4024,
            /// The user already defined as many attributes of their own as
            /// they can.
            TooManyCustomAttributes = 4025,
            /// No such script.
            ScriptNotFound = 5001,
            /// A script was run without one of its required parameters.
            MissingScriptParameter = 5002,
            /// A script's type is unknown.
            InvalidScriptType = 5003,
            /// A script failed while running.
            ScriptFailed = 5004,
            /// The embedded browser a scraper script drives failed.
            BrowserFailed = 5005,
            /// This installation of a script hasn't synced to this device.
            ScriptNotInstalled = 5006,
            /// The site a scraper logs into refused its username or
            /// password (the script failed with `INVALID_CREDENTIALS`).
            ScraperCredentialsRejected = 5007,
            /// A scraper's one-time code or other verification step was
            /// refused, expired or left unanswered (the script failed with
            /// `MFA_FAILED`).
            ScraperVerificationFailed = 5008,
            /// A script went over its sandbox's limits: memory, instruction
            /// budget or the size of a response it read.
            ScriptLimitExceeded = 5009,
            /// The site a scraper fetches from couldn't be reached or
            /// didn't answer in time.
            ScraperSiteUnreachable = 5010,
            /// A scraper run was stopped on request (`scrapers::Service::
            /// stop`) before it finished. Not a failure of the source:
            /// what it saved stays, and the next run starts as usual.
            ScraperRunStopped = 5011,
            /// An installation's label is too long or has control
            /// characters.
            InvalidInstallationLabel = 5012,
            /// A script was installed with a value outside the choices one
            /// of its parameters is restricted to.
            InvalidScriptParameterChoice = 5013,
            /// A file opened as a sources file isn't one, or is damaged.
            InvalidSourcesFile = 5014,
            /// A sources file's password doesn't open it.
            SourcesFileWrongPassword = 5015,
            /// A sources file was written by a newer version of Fyde than
            /// this one can read.
            SourcesFileTooNew = 5016,
        }
    };
}

macro_rules! define_error_code {
    ($($(#[$meta:meta])* $name:ident = $value:literal,)*) => {
        /// A stable identifier for each kind of failure an [`Error`] can
        /// report. Each variant has its own numeric value (see
        /// [`ErrorCode::as_u32`]) that never changes meaning once
        /// released — the compiler rejects two variants sharing one — so
        /// callers can safely persist or match on it. Values are grouped
        /// by area: `1xxx` local device, `2xxx` server/network, `3xxx`
        /// account, `4xxx` documents, `5xxx` scripts.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        #[non_exhaustive]
        #[repr(u32)]
        pub enum ErrorCode {
            $($(#[$meta])* $name = $value,)*
        }

        impl ErrorCode {
            /// Every error code, in declaration order.
            pub const ALL: &[ErrorCode] = &[$(ErrorCode::$name,)*];
        }
    };
}
for_each_error_code!(define_error_code);

impl ErrorCode {
    /// The code's stable numeric value, e.g. `3001` for
    /// [`ErrorCode::InvalidCredentials`].
    pub fn as_u32(self) -> u32 {
        self as u32
    }

    /// The code whose [`Self::as_u32`] is `value`, if there's one.
    pub fn from_u32(value: u32) -> Option<Self> {
        Self::ALL
            .iter()
            .copied()
            .find(|code| code.as_u32() == value)
    }

    /// The wording to show an end user for this code, in `language` (a
    /// short code such as `"en"` or `"fr"`, or a locale such as `"fr_FR"`),
    /// falling back to English for any language the SDK has no
    /// translation for.
    pub fn user_message(self, language: &str) -> &'static str {
        messages::user_message(self, messages::Language::parse(language))
    }
}

/// Formats as `FYDE-<value>`, e.g. `FYDE-3001`.
impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FYDE-{}", self.as_u32())
    }
}

/// The technical cause of an [`Error`] — what went wrong, as raised inside
/// the SDK. Crate-private: callers branch on [`ErrorCode`] instead, so
/// this enum (and the third-party error types it wraps) can change without
/// breaking them.
#[derive(Debug, thiserror::Error)]
pub(crate) enum ErrorKind {
    #[error("grpc transport error: {0}")]
    GrpcTransport(#[from] tonic::transport::Error),
    #[error("grpc error: {0}")]
    Grpc(#[from] tonic::Status),
    #[error("invalid grpc endpoint: {0}")]
    InvalidEndpoint(String),
    /// A request to the script store (`tools::store`) that got no answer
    /// or an unreadable one. Not `#[from]`: the scrapers' and the model
    /// downloads' `reqwest` errors mean something else.
    #[error("store request error: {0}")]
    Store(#[source] reqwest::Error),
    #[error("the store answered HTTP {0}")]
    StoreStatus(u16),
    #[error("script {0} not found in the store")]
    ScriptNotFound(uuid::Uuid),
    #[error(
        "invalid client name {0:?}: expected 1 to 64 ASCII letters, digits, '-', '_' or '.', not starting with '.'"
    )]
    InvalidClientName(String),
    #[error("another instance of this client already holds the lock {0:?}")]
    ClientAlreadyRunning(std::path::PathBuf),
    #[error("the models directory {models:?} is inside the client directory {client:?}")]
    InvalidModelsDirectory {
        models: std::path::PathBuf,
        client: std::path::PathBuf,
    },
    #[error("invalid uuid: {0}")]
    InvalidUuid(#[from] uuid::Error),
    #[error("invalid integer: {0}")]
    InvalidInteger(#[from] std::num::ParseIntError),
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
    #[error("database migration error: {0}")]
    Migrate(#[from] sqlx::migrate::MigrateError),
    #[error("xdg base directories error: {0}")]
    Xdg(#[from] xdg::BaseDirectoriesError),
    #[error("json error: {0}")]
    Json(#[from] serde_json::Error),
    /// Why a PDF couldn't be read (`documents::transcript`).
    #[error("unreadable pdf: {0}")]
    Pdf(&'static str),
    #[error("lua error: {0}")]
    Lua(#[from] mlua::Error),
    #[error("unsupported document extension {0:?}: only .pdf is supported")]
    UnsupportedDocumentExtension(String),
    #[error("a document with the same content is already saved locally as {0}")]
    DuplicateDocument(uuid::Uuid),
    #[error("installation {0} is not on this device")]
    ScriptNotInstalled(uuid::Uuid),
    #[error("invalid installation label: {0}")]
    InvalidInstallationLabel(String),
    #[error("missing value for required parameter {parameter:?} of script {script_id}")]
    MissingScriptParameter {
        script_id: uuid::Uuid,
        parameter: String,
    },
    #[error("value of parameter {parameter:?} of script {script_id} is not one of its choices")]
    InvalidScriptParameterChoice {
        script_id: uuid::Uuid,
        parameter: String,
    },
    #[error("invalid sources file: {0}")]
    InvalidSourcesFile(String),
    #[error("the password doesn't open this sources file")]
    SourcesFileWrongPassword,
    #[error("sources file version {0} is newer than this SDK reads")]
    SourcesFileTooNew(u8),
    #[error("invalid changelog event: {0}")]
    InvalidChangelogEvent(String),
    #[error("invalid document type: {0:?}")]
    InvalidDocumentType(String),
    #[error("invalid document attribute: {0}")]
    InvalidAttribute(String),
    #[error("no attribute of the user's own is named {0:?}")]
    AttributeNotFound(String),
    #[error("{0:?} is a default attribute")]
    DefaultAttribute(String),
    #[error("the user can't define more than {0} attributes of their own")]
    TooManyCustomAttributes(usize),
    #[error("{what} is {size} bytes, over the {max} byte limit")]
    DocumentTooLarge {
        what: String,
        size: usize,
        max: usize,
    },
    #[error("invalid search query: {0}")]
    InvalidSearchQuery(String),
    #[error("invalid folder name: {0}")]
    InvalidFolderName(String),
    #[error("a folder named {0:?} already exists there")]
    FolderNameTaken(String),
    #[error("folder {0} not found")]
    FolderNotFound(uuid::Uuid),
    #[error("document {0} not found")]
    DocumentNotFound(uuid::Uuid),
    #[error("invalid bin retention: {0} days")]
    InvalidBinRetention(u16),
    #[error("invalid folder move: {0}")]
    InvalidFolderMove(String),
    #[error("invalid folder appearance: {0}")]
    InvalidFolderAppearance(String),
    #[error("invalid script type: {0:?}")]
    InvalidScriptType(String),
    #[error("invalid progress step: {0:?}")]
    InvalidProgressStep(String),
    /// A scraper run kept in the local database that this SDK can't read
    /// back (an outcome or error code it doesn't know).
    #[error("invalid scraper run record: {0}")]
    InvalidScraperRun(String),
    #[error("invalid server response: {0}")]
    InvalidResponse(String),
    #[error("encryption error: {0}")]
    Encryption(String),
    #[error("invalid credentials")]
    InvalidCredentials,
    #[error("a session is already open on this device; log out first")]
    AlreadyLoggedIn,
    #[error("the new password is too weak (score {0}/100)")]
    WeakPassword(u8),
    #[error("invalid recovery key: {0}")]
    InvalidRecoveryKey(String),
    #[error("no username cached for the open session; log out and sign in again")]
    UsernameUnknown,
    /// Not `#[from]`: a plain [`tonic::Status`] converts to
    /// [`ErrorKind::Grpc`]; only `sessions::Service::check_response` decides
    /// a rejection means the session itself is gone.
    #[error("session rejected by the server, logged out: {0}")]
    SessionExpired(tonic::Status),
    #[error("credential store error: {0}")]
    Keystore(#[from] keyring_core::Error),
    #[error("no OS credential store is available on this device")]
    SecureStorageUnavailable,
    #[error("messagepack encode error: {0}")]
    MessagePackEncode(#[from] rmp_serde::encode::Error),
    #[error("messagepack decode error: {0}")]
    MessagePackDecode(#[from] rmp_serde::decode::Error),
    #[error("scraper task failed: {0}")]
    TaskJoin(#[from] tokio::task::JoinError),
    #[error("browser error: {0}")]
    Browser(String),
    #[error("script exceeded its sandbox limits: {0}")]
    ScriptLimitExceeded(String),
    #[error("scraper run stopped on request")]
    ScraperRunStopped,
    /// Not `#[from]`: only model downloads map a [`reqwest::Error`] to
    /// [`ErrorCode::ModelDownloadFailed`].
    #[error("model download error: {0}")]
    ModelDownload(#[source] reqwest::Error),
    #[error("model download answered HTTP {0}")]
    ModelDownloadStatus(u16),
    #[error("corrupted model file: {0}")]
    ModelCorrupted(String),
    /// A model needed without waiting for its download: it isn't in the
    /// models directory yet, or is being downloaded right now.
    #[error("model not downloaded yet: {0}")]
    ModelNotDownloaded(String),
    /// A model whose inputs or outputs aren't the ones its caller expects.
    #[error("unexpected model behaviour: {0}")]
    InvalidModel(String),
    /// `tract` failed to load or run a model (see `tools::tract`). Shown
    /// with its whole chain of causes: tract nests what it was doing.
    #[error("tract error: {0:#}")]
    Tract(#[source] tract_onnx::prelude::TractError),
    /// Encoding an image in memory failed (a thumbnail's PNG).
    #[error("image encoding error: {0}")]
    ImageEncoding(#[source] image::ImageError),
    #[error("tokenizer error: {0}")]
    Tokenizer(#[source] tokenizers::Error),
    #[error("the local MCP server can't listen on port {port}: {source}")]
    McpServerPortUnavailable {
        port: u16,
        #[source]
        source: std::io::Error,
    },
    #[error("invalid MCP tool arguments: {0}")]
    InvalidMcpToolArguments(String),
    #[error("not signed in on this device")]
    NotSignedIn,
    #[error("the server refused to delete this user")]
    UserDeletionRefused,
}

impl ErrorKind {
    fn code(&self) -> ErrorCode {
        match self {
            ErrorKind::GrpcTransport(_) => ErrorCode::ServerUnreachable,
            ErrorKind::Grpc(status) => grpc_code(status.code()),
            ErrorKind::InvalidEndpoint(_) => ErrorCode::InvalidServerUrl,
            ErrorKind::Store(err) if err.is_connect() => ErrorCode::ServerUnreachable,
            ErrorKind::Store(err) if err.is_timeout() => ErrorCode::ServerTimeout,
            ErrorKind::Store(err) if err.is_decode() => ErrorCode::InvalidServerResponse,
            ErrorKind::Store(_) => ErrorCode::ServerError,
            ErrorKind::StoreStatus(404) => ErrorCode::NotFoundOnServer,
            ErrorKind::StoreStatus(408 | 504) => ErrorCode::ServerTimeout,
            ErrorKind::StoreStatus(429 | 502 | 503) => ErrorCode::ServerUnavailable,
            ErrorKind::StoreStatus(500..=599) => ErrorCode::ServerError,
            ErrorKind::StoreStatus(_) => ErrorCode::InvalidServerResponse,
            ErrorKind::ScriptNotFound(_) => ErrorCode::ScriptNotFound,
            ErrorKind::InvalidClientName(_) => ErrorCode::InvalidClientName,
            ErrorKind::ClientAlreadyRunning(_) => ErrorCode::ClientAlreadyRunning,
            ErrorKind::InvalidModelsDirectory { .. } => ErrorCode::InvalidModelsDirectory,
            ErrorKind::InvalidUuid(_) => ErrorCode::InvalidUuid,
            ErrorKind::InvalidInteger(_) => ErrorCode::InvalidInteger,
            ErrorKind::Io(_) | ErrorKind::ImageEncoding(_) => ErrorCode::Io,
            ErrorKind::Database(_) => ErrorCode::Database,
            ErrorKind::Migrate(_) => ErrorCode::DatabaseMigration,
            ErrorKind::Xdg(_) => ErrorCode::DataDirectory,
            ErrorKind::Json(_) => ErrorCode::Json,
            ErrorKind::Pdf(_) => ErrorCode::UnreadablePdf,
            ErrorKind::Lua(err) => lua_code(err),
            ErrorKind::UnsupportedDocumentExtension(_) => ErrorCode::UnsupportedDocumentExtension,
            ErrorKind::DuplicateDocument(_) => ErrorCode::DuplicateDocument,
            ErrorKind::ScriptNotInstalled(_) => ErrorCode::ScriptNotInstalled,
            ErrorKind::InvalidInstallationLabel(_) => ErrorCode::InvalidInstallationLabel,
            ErrorKind::MissingScriptParameter { .. } => ErrorCode::MissingScriptParameter,
            ErrorKind::InvalidScriptParameterChoice { .. } => {
                ErrorCode::InvalidScriptParameterChoice
            }
            ErrorKind::InvalidSourcesFile(_) => ErrorCode::InvalidSourcesFile,
            ErrorKind::SourcesFileWrongPassword => ErrorCode::SourcesFileWrongPassword,
            ErrorKind::SourcesFileTooNew(_) => ErrorCode::SourcesFileTooNew,
            ErrorKind::InvalidChangelogEvent(_) => ErrorCode::InvalidChangelogEvent,
            ErrorKind::InvalidDocumentType(_) => ErrorCode::InvalidDocumentType,
            ErrorKind::DocumentNotFound(_) => ErrorCode::DocumentNotFound,
            ErrorKind::InvalidBinRetention(_) => ErrorCode::InvalidBinRetention,
            ErrorKind::InvalidFolderName(_) => ErrorCode::InvalidFolderName,
            ErrorKind::FolderNameTaken(_) => ErrorCode::FolderNameTaken,
            ErrorKind::FolderNotFound(_) => ErrorCode::FolderNotFound,
            ErrorKind::InvalidFolderMove(_) => ErrorCode::InvalidFolderMove,
            ErrorKind::InvalidFolderAppearance(_) => ErrorCode::InvalidFolderAppearance,
            ErrorKind::InvalidAttribute(_) => ErrorCode::InvalidAttribute,
            ErrorKind::AttributeNotFound(_) => ErrorCode::AttributeNotFound,
            ErrorKind::DefaultAttribute(_) => ErrorCode::DefaultAttribute,
            ErrorKind::TooManyCustomAttributes(_) => ErrorCode::TooManyCustomAttributes,
            ErrorKind::DocumentTooLarge { .. } => ErrorCode::DocumentTooLarge,
            ErrorKind::InvalidSearchQuery(_) => ErrorCode::InvalidSearchQuery,
            ErrorKind::InvalidScriptType(_) => ErrorCode::InvalidScriptType,
            ErrorKind::InvalidProgressStep(_) => ErrorCode::ScriptFailed,
            ErrorKind::InvalidScraperRun(_) => ErrorCode::Database,
            ErrorKind::InvalidResponse(_) => ErrorCode::InvalidServerResponse,
            ErrorKind::Encryption(_) => ErrorCode::Encryption,
            ErrorKind::InvalidCredentials => ErrorCode::InvalidCredentials,
            ErrorKind::AlreadyLoggedIn => ErrorCode::AlreadyLoggedIn,
            ErrorKind::WeakPassword(_) => ErrorCode::WeakPassword,
            ErrorKind::InvalidRecoveryKey(_) => ErrorCode::InvalidRecoveryKey,
            ErrorKind::UsernameUnknown => ErrorCode::UsernameUnknown,
            ErrorKind::NotSignedIn => ErrorCode::NotSignedIn,
            ErrorKind::UserDeletionRefused => ErrorCode::UserDeletionRefused,
            ErrorKind::McpServerPortUnavailable { .. } => ErrorCode::McpServerPortUnavailable,
            ErrorKind::InvalidMcpToolArguments(_) => ErrorCode::InvalidMcpToolArguments,
            ErrorKind::SessionExpired(_) => ErrorCode::SessionExpired,
            ErrorKind::Keystore(_) => ErrorCode::CredentialStore,
            ErrorKind::SecureStorageUnavailable => ErrorCode::SecureStorageUnavailable,
            ErrorKind::MessagePackEncode(_) => ErrorCode::MessagePackEncode,
            ErrorKind::MessagePackDecode(_) => ErrorCode::MessagePackDecode,
            ErrorKind::TaskJoin(_) => ErrorCode::TaskFailed,
            ErrorKind::Browser(_) => ErrorCode::BrowserFailed,
            ErrorKind::ScriptLimitExceeded(_) => ErrorCode::ScriptLimitExceeded,
            ErrorKind::ScraperRunStopped => ErrorCode::ScraperRunStopped,
            ErrorKind::ModelDownload(_) => ErrorCode::ModelDownloadFailed,
            // Timeouts, rate limiting and server errors are transient; anything else
            // (a 404 once upstream removed the pinned revision, a 403...)
            // won't change by retrying the same URL.
            ErrorKind::ModelDownloadStatus(408 | 429 | 500..=599) => ErrorCode::ModelDownloadFailed,
            ErrorKind::ModelDownloadStatus(_) => ErrorCode::ModelUnavailable,
            ErrorKind::ModelCorrupted(_) => ErrorCode::ModelCorrupted,
            ErrorKind::ModelNotDownloaded(_) => ErrorCode::ModelDownloadFailed,
            ErrorKind::Tract(_) | ErrorKind::Tokenizer(_) | ErrorKind::InvalidModel(_) => {
                ErrorCode::ModelLoadFailed
            }
        }
    }
}

/// Why a Lua script failed: the code of the SDK error a host function raised
/// inside it (an upload over the storage quota stays `QuotaExceeded`), the
/// helpers' login error contract (`helpers.lua`'s `INVALID_CREDENTIALS` and
/// `MFA_FAILED`), a sandbox limit or an unreachable site, and only otherwise
/// [`ErrorCode::ScriptFailed`].
fn lua_code(err: &mlua::Error) -> ErrorCode {
    match err {
        mlua::Error::MemoryError(_) => ErrorCode::ScriptLimitExceeded,
        mlua::Error::CallbackError { cause, .. } | mlua::Error::WithContext { cause, .. } => {
            lua_code(cause)
        }
        // mlua appends a stack traceback after the error's own message.
        mlua::Error::RuntimeError(message) => match message.lines().next().unwrap_or_default() {
            "INVALID_CREDENTIALS" => ErrorCode::ScraperCredentialsRejected,
            "MFA_FAILED" => ErrorCode::ScraperVerificationFailed,
            _ => ErrorCode::ScriptFailed,
        },
        mlua::Error::ExternalError(source) => {
            if let Some(err) = source.downcast_ref::<Error>() {
                err.code()
            } else if let Some(err) = source.downcast_ref::<mlua::Error>() {
                lua_code(err)
            } else if std::iter::successors(
                Some(&**source as &(dyn std::error::Error + 'static)),
                |err| err.source(),
            )
            .filter_map(|err| err.downcast_ref::<reqwest::Error>())
            .any(|err| err.is_connect() || err.is_timeout())
            {
                ErrorCode::ScraperSiteUnreachable
            } else {
                ErrorCode::ScriptFailed
            }
        }
        _ => ErrorCode::ScriptFailed,
    }
}

fn grpc_code(code: tonic::Code) -> ErrorCode {
    use tonic::Code;

    match code {
        Code::Unavailable => ErrorCode::ServerUnavailable,
        Code::DeadlineExceeded => ErrorCode::ServerTimeout,
        Code::Cancelled => ErrorCode::RequestCancelled,
        Code::Unauthenticated => ErrorCode::Unauthenticated,
        Code::PermissionDenied => ErrorCode::PermissionDenied,
        Code::NotFound => ErrorCode::NotFoundOnServer,
        Code::AlreadyExists => ErrorCode::AlreadyExists,
        Code::InvalidArgument | Code::OutOfRange => ErrorCode::InvalidRequest,
        Code::FailedPrecondition | Code::Aborted => ErrorCode::FailedPrecondition,
        Code::ResourceExhausted => ErrorCode::QuotaExceeded,
        Code::Unimplemented => ErrorCode::NotSupportedByServer,
        Code::Ok | Code::Unknown | Code::Internal | Code::DataLoss => ErrorCode::ServerError,
    }
}

/// The error returned by every fallible SDK method. See the module docs.
///
/// Its `Display` is the technical description — every context message
/// attached on the way up, then the original error, e.g. `failed to open
/// local database: io error: permission denied` — meant for logs and bug
/// reports. Show [`Error::user_message`] to end users instead.
pub struct Error {
    /// Boxed to keep `Result<T>` small, since it's returned everywhere.
    kind: Box<ErrorKind>,
    /// Messages attached via [`ErrorContext`], outermost first.
    context: Vec<String>,
}

impl Error {
    /// The stable code identifying this kind of failure.
    pub fn code(&self) -> ErrorCode {
        self.kind.code()
    }

    /// The original error this one was raised from, without the context
    /// messages attached on its way up. Its own `source()` chain, when
    /// any, leads to the underlying third-party error (I/O, SQLite,
    /// gRPC, ...).
    pub fn original(&self) -> &(dyn std::error::Error + Send + Sync + 'static) {
        self.kind.as_ref()
    }

    /// A short, non-technical wording of this failure, fit to show an end
    /// user, in `language` (see [`ErrorCode::user_message`]). To use the
    /// language the user picked via `UsersService::set_language`, see
    /// [`crate::Client::user_message`].
    pub fn user_message(&self, language: &str) -> &'static str {
        self.code().user_message(language)
    }

    /// A [`crate::browser::WebviewEngine`]'s failure, coded
    /// [`ErrorCode::BrowserFailed`]: how an engine outside this crate
    /// raises one.
    pub fn browser(message: impl Into<String>) -> Self {
        ErrorKind::Browser(message.into()).into()
    }

    #[cfg(test)]
    pub(crate) fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    /// Whether at least one [`ErrorContext`] message was attached — lets
    /// tests assert an error was annotated without depending on its exact
    /// wording.
    #[cfg(test)]
    pub(crate) fn has_context(&self) -> bool {
        !self.context.is_empty()
    }
}

impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Error")
            .field("code", &self.code())
            .field("context", &self.context)
            .field("kind", &self.kind)
            .finish()
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for message in &self.context {
            write!(f, "{message}: ")?;
        }
        write!(f, "{}", self.kind)
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        // With context attached, `Display` is "<context>: <original>" and
        // the original is the next link in the chain. Without, `Display`
        // already *is* the original's, so skip straight past it rather
        // than have chain printers (e.g. anyhow's `{:#}`) repeat it.
        if self.context.is_empty() {
            self.kind.source()
        } else {
            Some(self.kind.as_ref())
        }
    }
}

impl From<ErrorKind> for Error {
    fn from(kind: ErrorKind) -> Self {
        Self {
            kind: Box::new(kind),
            context: Vec::new(),
        }
    }
}

/// Lets `?` convert each third-party error [`ErrorKind`] wraps straight
/// into an [`Error`], as it did when `Error` was itself that enum.
macro_rules! impl_from_source {
    ($($source:ty),* $(,)?) => {
        $(
            impl From<$source> for Error {
                fn from(err: $source) -> Self {
                    ErrorKind::from(err).into()
                }
            }
        )*
    };
}
impl_from_source!(
    tonic::transport::Error,
    tonic::Status,
    uuid::Error,
    std::num::ParseIntError,
    std::io::Error,
    sqlx::Error,
    sqlx::migrate::MigrateError,
    xdg::BaseDirectoriesError,
    serde_json::Error,
    mlua::Error,
    keyring_core::Error,
    rmp_serde::encode::Error,
    rmp_serde::decode::Error,
    tokio::task::JoinError,
);

pub type Result<T> = std::result::Result<T, Error>;

/// Attaches a human-readable message to a fallible operation's error,
/// preserving the original error as its source. Used throughout the crate
/// so every `?` site reports what it was trying to do, not just the bare
/// underlying error. Never changes the error's [`ErrorCode`].
pub trait ErrorContext<T> {
    fn context(self, message: &str) -> Result<T>;
    fn with_context<F: FnOnce() -> String>(self, f: F) -> Result<T>;
}

impl<T, E> ErrorContext<T> for std::result::Result<T, E>
where
    E: Into<Error>,
{
    fn context(self, message: &str) -> Result<T> {
        self.with_context(|| message.to_string())
    }

    fn with_context<F: FnOnce() -> String>(self, f: F) -> Result<T> {
        self.map_err(|err| {
            let mut err = err.into();
            err.context.insert(0, f());
            err
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn io_error() -> std::io::Result<()> {
        Err(std::io::Error::new(std::io::ErrorKind::NotFound, "missing"))
    }

    #[test]
    fn context_wraps_the_error_with_a_message() {
        let err = io_error().context("failed to do the thing").unwrap_err();

        assert!(err.has_context());
        assert_eq!(err.to_string(), "failed to do the thing: io error: missing");
    }

    #[test]
    fn with_context_lazily_builds_the_message() {
        let err = io_error()
            .with_context(|| format!("failed at offset {}", 42))
            .unwrap_err();

        assert_eq!(err.to_string(), "failed at offset 42: io error: missing");
    }

    #[test]
    fn nested_context_reads_outermost_first() {
        let err = io_error().context("inner").context("outer").unwrap_err();

        assert_eq!(err.to_string(), "outer: inner: io error: missing");
    }

    #[test]
    fn context_preserves_the_original_error_as_the_source() {
        use std::error::Error as _;

        let err = io_error().context("failed to do the thing").unwrap_err();

        let source = err.source().expect("context error must carry a source");
        assert_eq!(source.to_string(), "io error: missing");
        assert_eq!(err.original().to_string(), "io error: missing");
    }

    #[test]
    fn source_skips_the_original_when_there_is_no_context() {
        use std::error::Error as _;

        let err: Error = io_error().unwrap_err().into();

        let source = err.source().expect("io error must carry a source");
        assert_eq!(source.to_string(), "missing");
    }

    #[test]
    fn context_is_a_no_op_on_success() {
        let ok: std::io::Result<u32> = Ok(42);

        assert_eq!(ok.context("unused").unwrap(), 42);
    }

    #[test]
    fn context_never_changes_the_code() {
        let err = Err::<(), _>(ErrorKind::InvalidCredentials)
            .context("failed to log in")
            .unwrap_err();

        assert_eq!(err.code(), ErrorCode::InvalidCredentials);
    }

    #[test]
    fn grpc_statuses_map_to_their_own_codes() {
        let unavailable: Error = tonic::Status::unavailable("down").into();
        let unauthenticated: Error = tonic::Status::unauthenticated("expired").into();
        let already_exists: Error = tonic::Status::already_exists("taken").into();

        assert_eq!(unavailable.code(), ErrorCode::ServerUnavailable);
        assert_eq!(unauthenticated.code(), ErrorCode::Unauthenticated);
        assert_eq!(already_exists.code(), ErrorCode::AlreadyExists);
    }

    #[test]
    fn model_download_statuses_split_transient_from_permanent() {
        let code = |status| Error::from(ErrorKind::ModelDownloadStatus(status)).code();

        for transient in [408, 429, 500, 502, 503, 504, 599] {
            assert_eq!(
                code(transient),
                ErrorCode::ModelDownloadFailed,
                "{transient}"
            );
        }
        for permanent in [400, 401, 403, 404, 410, 451, 499, 600] {
            assert_eq!(code(permanent), ErrorCode::ModelUnavailable, "{permanent}");
        }
    }

    #[test]
    fn a_model_not_downloaded_yet_is_worth_retrying() {
        let err: Error = ErrorKind::ModelNotDownloaded("e5".to_string()).into();

        assert_eq!(err.code(), ErrorCode::ModelDownloadFailed);
    }

    #[test]
    fn resource_exhausted_is_a_quota_not_a_rate_limit() {
        let err: Error = tonic::Status::resource_exhausted("quota full").into();

        assert_eq!(err.code(), ErrorCode::QuotaExceeded);
    }

    fn run_lua(script: &str) -> Error {
        use crate::tools::sandbox::{Limits, load_source, new_vm};

        let lua = new_vm(
            mlua::StdLib::STRING,
            Limits {
                memory_bytes: 16 * 1024 * 1024,
                max_instructions: 1_000_000,
            },
            || None,
        )
        .unwrap();
        let over_quota = lua
            .create_function(|_, ()| -> mlua::Result<()> {
                let err: Error = tonic::Status::resource_exhausted("storage full").into();
                Err(mlua::Error::external(err))
            })
            .unwrap();
        lua.globals().set("over_quota", over_quota).unwrap();

        load_source(&lua, script)
            .exec()
            .context("running script")
            .unwrap_err()
    }

    #[test]
    fn a_script_failing_on_a_host_error_keeps_that_errors_code() {
        assert_eq!(run_lua("over_quota()").code(), ErrorCode::QuotaExceeded);
    }

    #[test]
    fn a_script_rethrowing_a_host_error_keeps_that_errors_code() {
        let err = run_lua("local ok, err = pcall(over_quota) error(err)");

        assert_eq!(err.code(), ErrorCode::QuotaExceeded);
    }

    #[test]
    fn a_script_failing_with_the_login_contract_codes_maps_to_them() {
        assert_eq!(
            run_lua(r#"error("INVALID_CREDENTIALS", 0)"#).code(),
            ErrorCode::ScraperCredentialsRejected
        );
        assert_eq!(
            run_lua(r#"error("MFA_FAILED", 0)"#).code(),
            ErrorCode::ScraperVerificationFailed
        );
    }

    #[test]
    fn any_other_script_failure_is_script_failed() {
        assert_eq!(
            run_lua(r#"error("no form on the page")"#).code(),
            ErrorCode::ScriptFailed
        );
        assert_eq!(
            run_lua(r#"error("INVALID_CREDENTIALS")"#).code(),
            ErrorCode::ScriptFailed
        );
    }

    #[test]
    fn codes_display_with_their_numeric_value() {
        assert_eq!(ErrorCode::InvalidCredentials.to_string(), "FYDE-3001");
        assert_eq!(ErrorCode::InvalidCredentials.as_u32(), 3001);
    }

    #[test]
    fn user_message_is_localized() {
        let err: Error = ErrorKind::InvalidCredentials.into();

        assert_ne!(err.user_message("en"), err.user_message("fr"));
        assert_eq!(err.user_message("fr"), err.user_message("fr_FR.UTF-8"));
    }

    #[test]
    fn user_message_falls_back_to_english() {
        let err: Error = ErrorKind::InvalidCredentials.into();

        assert_eq!(err.user_message("xx"), err.user_message("en"));
        assert_eq!(err.user_message(""), err.user_message("en"));
    }

    #[test]
    fn user_message_never_leaks_technical_details() {
        let err: Error = std::io::Error::other("/home/alice/secret.pdf").into();

        assert!(!err.user_message("en").contains("secret"));
    }

    #[test]
    fn every_code_round_trips_through_its_value() {
        for code in ErrorCode::ALL {
            assert_eq!(ErrorCode::from_u32(code.as_u32()), Some(*code));
        }
        assert_eq!(ErrorCode::from_u32(0), None);
    }

    #[test]
    fn every_code_has_a_distinct_wording_in_every_language() {
        for language in ["en", "fr"] {
            let mut seen = std::collections::HashSet::new();
            for code in ErrorCode::ALL {
                let message = code.user_message(language);
                assert!(!message.is_empty(), "{code:?} has no {language} wording");
                assert!(
                    seen.insert(message),
                    "{code:?} shares its {language} wording with another code"
                );
            }
        }
    }
}
