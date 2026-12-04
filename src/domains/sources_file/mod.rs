//! Sources files: some or all of a vault's source accounts (installations)
//! in one encrypted file, to set them up again in another vault. Each
//! account goes with its script, label, parameters (its passwords
//! optional) and the folder it files into, by path of names with the
//! top-level folder's appearance. No documents, no run history.
//!
//! No transport: the file is encrypted on the device under its own
//! password (`crypto.rs`: Argon2id, AES-256-GCM) and never goes through the
//! server. [`Service::export`] writes one, [`Service::open`] reads one back
//! and checks each account against this vault, and [`Service::import`]
//! creates the folders this vault lacks, then installs the accounts through
//! `scripts`.

mod crypto;
mod models;
mod service;

use std::sync::Arc;

use async_trait::async_trait;
use zeroize::Zeroizing;

pub use models::{
    ExportSourcesRequest, ImportAccount, ImportAccountStatus, ImportFolder, ImportOutcome,
    SourcesImport,
};

use crate::Result;
use crate::domains::folders::Service as FoldersService;
use crate::domains::scripts::Service as ScriptsService;

/// Exports a vault's source accounts to an encrypted sources file, and
/// imports one into this vault. Trait methods take `&self` so
/// implementations can be shared behind `Arc<dyn Service>`.
#[async_trait]
pub trait Service: Send + Sync {
    /// Writes the installations `request.installation_ids` (synced to this
    /// device, in that order) into a sources file locked with
    /// `request.password`, and returns its bytes, for the caller to save.
    /// Each goes with its script id and name, label, parameters (without
    /// the ones its script marks secret unless `request.include_secrets`),
    /// and its folder as a path of names with its top-level folder's colour
    /// and icon (none if it files automatically, or its folder is gone).
    ///
    /// Fails with [`crate::ErrorCode::WeakPassword`] for a password
    /// [`crate::UsersService::analyze_password`] rates weak, and with
    /// [`crate::ErrorCode::ScriptNotInstalled`] for an installation not
    /// synced here. Slow on purpose: deriving the file's key takes about as
    /// long as signing in.
    async fn export(&self, request: ExportSourcesRequest) -> Result<Vec<u8>>;

    /// Decrypts sources file `file` with `password` and checks each of its
    /// accounts against this vault (see [`ImportAccountStatus`]): whether
    /// Fyde still offers its script, whether an installation of the same
    /// script already signs in with the same identifier, whether every
    /// parameter the script requires has a value, and how much of its
    /// folder's path this vault has (by name, case-insensitively, level by
    /// level from the top). Changes nothing.
    ///
    /// Fails with [`crate::ErrorCode::SourcesFileWrongPassword`] for a
    /// wrong password (or a damaged file: the two can't be told apart),
    /// [`crate::ErrorCode::InvalidSourcesFile`] for a file that isn't a
    /// sources file, and [`crate::ErrorCode::SourcesFileTooNew`] for one
    /// written by a newer SDK. Slow on purpose, as [`Self::export`].
    async fn open(&self, file: Vec<u8>, password: Zeroizing<String>) -> Result<SourcesImport>;

    /// Imports `accounts` (from [`Self::open`], those the user kept), in
    /// turn: first the folders they file into that this vault lacks, each
    /// level matched again by name against the folders synced here and
    /// created at most once (a top-level one with the colour and icon from
    /// the file), waiting for each to sync; then each
    /// [`ImportAccountStatus::Ready`] account's script is enabled and the
    /// account installed as a new installation. Returns one outcome per
    /// account, in order, going on past a failure: an account whose folder
    /// couldn't be created, whose script couldn't be enabled (the plan's
    /// limit reached) or whose install was refused is
    /// [`ImportOutcome::Failed`], the others are kept. Accounts
    /// [`ImportAccountStatus::MissingParameters`] get their folder only, for
    /// the caller to install once their parameters are filled in.
    ///
    /// Fails as a whole only if this vault's folders can't be read.
    async fn import(&self, accounts: Vec<ImportAccount>) -> Result<Vec<ImportOutcome>>;
}

/// The sources file service, reading installations from `scripts` and
/// folders from `folders`, and importing through both.
pub(crate) fn init(
    scripts: Arc<dyn ScriptsService>,
    folders: Arc<dyn FoldersService>,
) -> Arc<dyn Service> {
    Arc::new(service::SourcesFileClient::new(
        crypto::FileCipher::new(crypto::DEFAULT_COST),
        scripts,
        folders,
    ))
}
