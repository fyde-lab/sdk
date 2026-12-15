use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use async_trait::async_trait;
use futures::StreamExt;
use tokio::sync::watch;
use uuid::Uuid;

use crate::domains::documents::attributes::Storage as AttributeStorage;
use crate::domains::documents::{
    AttributeDefinition, Document, Indexer, Storage as DocumentStorage, lift_issued_on,
};
use crate::domains::folders::{Applier as FolderApplier, Folder, FolderPatch};
use crate::domains::scrapers::StateStorage as ScraperStateStorage;
use crate::domains::scripts::{InstalledScript, Storage as ScriptStorage};
use crate::domains::secrets::Service as SecretsService;
use crate::domains::server_state::Service as ServerStateService;
use crate::{Error, ErrorContext as _, ErrorKind, Result};

use super::Service;
use super::crypto;
use super::grpc_client::{ChangelogEvent as ProtoChangelogEvent, FydeClient};
use super::models::{Change, ChangelogEvent, EventType, LoggedEntry, Stamp, SyncProgress};
use super::storage::CursorStorage;

impl ChangelogEvent {
    /// Decrypts a proto event received from the server into its domain
    /// representation. Not a `TryFrom` impl since decryption needs an
    /// async round trip to `secrets` to derive the KEK (see
    /// [`crypto::decrypt_event`]).
    async fn from_proto(proto: ProtoChangelogEvent, secrets: &dyn SecretsService) -> Result<Self> {
        let id = Uuid::parse_str(&proto.id).with_context(|| {
            format!(
                "invalid changelog event id {:?} returned by server",
                proto.id
            )
        })?;

        let (stamp, subject_id, change) = crypto::decrypt_event(secrets, &proto.encrypted_content)
            .await
            .with_context(|| format!("failed to decrypt changelog event {id}"))?;
        check_recorded_by(&proto.session_id, stamp.session_id).with_context(|| {
            format!("failed to check the session the server says recorded changelog event {id}")
        })?;

        Ok(Self {
            id,
            stamp,
            subject_id,
            change,
        })
    }
}

/// Checks the session the server says recorded an entry (`recorded_by`, in
/// the clear) against `encrypted_by`, the one encrypted with the event,
/// which is what orders and dedupes it (see [`Stamp`]): the server can't
/// alter that one, so any other session means it misattributed the entry.
/// The server names one for every entry: none is an invalid entry too.
fn check_recorded_by(recorded_by: &str, encrypted_by: Uuid) -> Result<()> {
    if recorded_by.is_empty() {
        return Err(ErrorKind::InvalidChangelogEvent(format!(
            "the server names no session that recorded it, but session {encrypted_by} \
             encrypted it"
        ))
        .into());
    }
    let recorded_by = Uuid::parse_str(recorded_by)
        .with_context(|| format!("invalid session id {recorded_by:?} returned by server"))?;
    if recorded_by != encrypted_by {
        return Err(ErrorKind::InvalidChangelogEvent(format!(
            "the server says session {recorded_by} recorded it, but session {encrypted_by} \
             encrypted it"
        ))
        .into());
    }
    Ok(())
}

/// Delay between reachability checks in [`ChangelogClient::consume_once`]
/// while waiting for the server to come back up.
const SERVER_REACHABILITY_POLL_INTERVAL: std::time::Duration =
    std::time::Duration::from_millis(200);

/// How long [`ChangelogClient::run_consume_loop`] waits before retrying
/// after a failed pass, doubled after each further failure up to
/// [`CONSUME_RETRY_MAX_DELAY`]. An error that won't go away by itself (an
/// event this device can't decrypt, say) would otherwise be retried, and
/// logged, as fast as the server answers.
const CONSUME_RETRY_INITIAL_DELAY: std::time::Duration = std::time::Duration::from_millis(500);

/// The longest [`ChangelogClient::run_consume_loop`] waits between retries.
const CONSUME_RETRY_MAX_DELAY: std::time::Duration = std::time::Duration::from_secs(30);

/// How long [`ChangelogClient::run_consume_loop`] waits before reopening a
/// stream that ended cleanly. The server keeps it open while the session
/// lasts, so a clean end is rare (a restart, a proxy's idle timeout); without
/// a pause, a server or proxy that ends every stream at once would have this
/// device reconnect as fast as it answers.
const CONSUME_RECONNECT_DELAY: std::time::Duration = std::time::Duration::from_secs(1);

/// After failing this many passes in a row, an event is reported as
/// blocking sync. It's still retried, never skipped: the cursor never moves
/// past an event that wasn't applied.
const POISON_PILL_PASSES: u32 = 5;

/// How long after the consume job starts [`ChangelogClient::compact`] first
/// runs, then how long it waits between runs: compaction only saves space,
/// so it's never urgent.
const COMPACTION_FIRST_DELAY: std::time::Duration = std::time::Duration::from_secs(10 * 60);
const COMPACTION_INTERVAL: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// The most entries one `PruneEntries` call deletes: the server's limit.
const PRUNE_BATCH: usize = 1000;

/// What a [`ChangelogClient::compact`] run did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) struct Compaction {
    /// `DocumentDeleted` events published for documents gone from this
    /// device without one (see [`plan_compaction`]).
    pub(super) deletions_published: usize,
    /// Entries deleted on the server.
    pub(super) pruned: u64,
    /// The size they released from the user's stored size.
    pub(super) released_bytes: u64,
}

/// Which consumed entries are dead, and which deletions must be published
/// first: see [`plan_compaction`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct CompactionPlan {
    /// Documents to publish a `DocumentDeleted` for.
    pub(super) deletions: Vec<Uuid>,
    /// Entries to delete on the server, oldest first.
    pub(super) prunable: Vec<Uuid>,
}

/// Plans a compaction from `entries`, the consumed entries in server order
/// (see [`CursorStorage::list_entries`]), and `cached`, the ids of the
/// documents among their subjects this device holds, read *after*
/// `entries`.
///
/// Pruning must never change what any device ends up with, however far
/// behind it is: applying what's left of the log from any cursor has to
/// reach the same state as applying all of it. Only these entries are dead:
///
/// - A replay (an entry skipped as one): applying it changes nothing.
/// - Every entry about a document whose last entry is a `DocumentDeleted`,
///   but that one: a device that applied the upload still needs it.
/// - A `DocumentRenamed` or `DocumentAttributesUpdated` followed by another
///   of the same type for the same document (each carries the field's
///   whole value), for a document still held here.
/// - A `DocumentMoved` followed by another for the same document with no
///   `FolderDeleted` in between, for a document still held here: a folder
///   deleted with its contents deletes what's in it *then*, so skipping a
///   move before one could delete a document on a device behind.
///
/// A document this device doesn't hold, but whose last entry isn't a
/// `DocumentDeleted`, went away without one: a duplicate upload skipped,
/// or one deleted with its folder. Pruned, its entries could bring it back
/// on a device behind (or a new one), so nothing about it is pruned yet: a
/// `DocumentDeleted` is published for it first, and a later run prunes the
/// rest. Folders' and installations' entries are left alone (but replays).
///
/// Reading `cached` after `entries` matters: a document cached in between
/// is just held, but one deleted in between would otherwise look gone
/// without a deletion, and only get a needless one.
pub(super) fn plan_compaction(entries: &[LoggedEntry], cached: &HashSet<Uuid>) -> CompactionPlan {
    let mut plan = CompactionPlan::default();
    let mut dead = HashSet::new();

    // Each document's entries, in order, by their position in `entries`.
    let mut by_document: HashMap<Uuid, Vec<usize>> = HashMap::new();
    // Positions of every `FolderDeleted`.
    let mut folder_deletions = Vec::new();
    for (position, entry) in entries.iter().enumerate() {
        if entry.replay {
            dead.insert(entry.id);
        } else if entry.event_type.is_about_document() {
            by_document
                .entry(entry.subject_id)
                .or_default()
                .push(position);
        } else if entry.event_type == EventType::FolderDeleted {
            folder_deletions.push(position);
        }
    }

    let mut documents: Vec<_> = by_document.into_iter().collect();
    // Deterministic order for the deletions published.
    documents.sort_by_key(|(_, positions)| positions[0]);
    for (document, positions) in documents {
        // Never empty: a document is listed for its first entry.
        let Some((&last, earlier)) = positions.split_last() else {
            continue;
        };
        if entries[last].event_type == EventType::DocumentDeleted {
            dead.extend(earlier.iter().map(|&position| entries[position].id));
            continue;
        }
        if !cached.contains(&document) {
            plan.deletions.push(document);
            continue;
        }
        for (index, &position) in positions.iter().enumerate() {
            let event_type = entries[position].event_type;
            let next_same = positions[index + 1..]
                .iter()
                .copied()
                .find(|&later| entries[later].event_type == event_type);
            let Some(next_same) = next_same else {
                continue;
            };
            let superseded = match event_type {
                EventType::DocumentRenamed | EventType::DocumentAttributesUpdated => true,
                EventType::DocumentMoved => !folder_deletions
                    .iter()
                    .any(|&deletion| position < deletion && deletion < next_same),
                _ => false,
            };
            if superseded {
                dead.insert(entries[position].id);
            }
        }
    }

    plan.prunable = entries
        .iter()
        .map(|entry| entry.id)
        .filter(|id| dead.contains(id))
        .collect();
    plan
}

/// A client for the fyde server's changelog service. Generic over the
/// [`DocumentStorage`] implementation used by the consume job to spot
/// documents already cached, the [`ScriptStorage`]
/// implementation it saves and deletes script installations in, the
/// [`ScraperStateStorage`] it clears an installation's scraper session in
/// when a new version of its script is installed (and all its scraper
/// state when it's uninstalled), and the [`CursorStorage`]
/// implementation used to track how far the changelog has been consumed.
pub(super) struct ChangelogClient<
    D: DocumentStorage,
    S: ScriptStorage,
    P: ScraperStateStorage,
    O: CursorStorage,
> {
    grpc: Box<dyn FydeClient>,
    document_storage: D,
    indexer: Arc<dyn Indexer>,
    script_storage: S,
    scraper_state_storage: P,
    folders: Arc<dyn FolderApplier>,
    attributes: Arc<dyn AttributeStorage>,
    cursor_storage: O,
    server_state: Arc<dyn ServerStateService>,
    secrets: Arc<dyn SecretsService>,
    /// The generation of the job allowed to run: [`Service::start_consume_job`]
    /// and [`Service::stop_consume_job`] each move it on, and a task spawned
    /// by `start_consume_job` runs only while it's still the one it was
    /// started as. A generation rather than a stop flag, so a job stopped
    /// then started again before the stopped task has seen the stop can't
    /// read the new start as its own and keep consuming beside the new one.
    /// A `watch` channel (rather than [`tokio::sync::Notify`]) so the signal
    /// is level-triggered: a stop is never lost even if it lands before the
    /// task starts watching it or between two of its passes.
    job: watch::Sender<u64>,
    /// The event the last passes failed on (by its id as the server sent
    /// it), and how many passes in a row did.
    failure_streak: Mutex<Option<(String, u32)>>,
    /// See [`Service::sync_progress`].
    progress: Mutex<SyncProgress>,
    /// Held by [`Service::send`] from handing out its event's seq until the
    /// server has answered, so this session's events reach the server in
    /// seq order: a consumer skips one at or below the last it applied from
    /// this session, so one recorded out of order would be lost.
    send_lock: tokio::sync::Mutex<()>,
}

impl<
    D: DocumentStorage + 'static,
    S: ScriptStorage + 'static,
    P: ScraperStateStorage + 'static,
    O: CursorStorage + 'static,
> ChangelogClient<D, S, P, O>
{
    /// Creates a client for the changelog service over `grpc`, using
    /// `document_storage` to spot documents the consume job already
    /// cached, `indexer` to cache (and index) the ones it materializes,
    /// `script_storage` to save and delete the script installations it
    /// materializes, `scraper_state_storage` to clear the saved session
    /// of an installation whose script changes version (and everything kept
    /// under an uninstalled one), `folders` to apply folder
    /// events, `attributes` to save and delete the user's own attribute
    /// definitions, `cursor_storage` to track its progress through the
    /// changelog, `server_state` to wait for the server to be reachable
    /// before opening a changelog stream, `secrets` to read the account
    /// master key [`crypto`] derives every event's KEK from. Assumes it's
    /// the only one writing that local storage: `Client::init`'s instance
    /// lock guarantees no other client uses the same database.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        grpc: impl FydeClient + 'static,
        document_storage: D,
        indexer: Arc<dyn Indexer>,
        script_storage: S,
        scraper_state_storage: P,
        folders: Arc<dyn FolderApplier>,
        attributes: Arc<dyn AttributeStorage>,
        cursor_storage: O,
        server_state: Arc<dyn ServerStateService>,
        secrets: Arc<dyn SecretsService>,
    ) -> Self {
        Self {
            grpc: Box::new(grpc),
            document_storage,
            indexer,
            script_storage,
            scraper_state_storage,
            folders,
            attributes,
            cursor_storage,
            server_state,
            secrets,
            job: watch::Sender::new(0),
            failure_streak: Mutex::new(None),
            progress: Mutex::new(SyncProgress::default()),
            send_lock: tokio::sync::Mutex::new(()),
        }
    }

    fn progress(&self) -> std::sync::MutexGuard<'_, SyncProgress> {
        self.progress.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Asks the server how many events follow `since`, setting the job's
    /// total to those plus the ones it already consumed. A failure (an
    /// older server without `CountSince`, say) is only logged: the total is
    /// for display, and the pass goes on without it.
    async fn count_remaining(&self, since: Option<Uuid>) {
        match self.grpc.count_since(since).await {
            Ok(remaining) => {
                let mut progress = self.progress();
                progress.total = Some(progress.consumed + remaining);
            }
            Err(err) => tracing::warn!(
                "failed to count the changelog events left to consume, \
                 sync progress has no total: {err:?}"
            ),
        }
    }

    /// Counts one more event gone through by the job, raising the total if
    /// it was recorded after the server counted.
    fn event_consumed(&self) {
        let mut progress = self.progress();
        progress.consumed += 1;
        let consumed = progress.consumed;
        if let Some(total) = progress.total.as_mut() {
            *total = (*total).max(consumed);
        }
    }

    /// Counts `err` as one more pass failing on the event `event_id`,
    /// reporting the event as blocking sync once it has failed
    /// [`POISON_PILL_PASSES`] in a row, and returns `err`.
    fn event_failed(&self, event_id: &str, err: Error) -> Error {
        let mut streak = self
            .failure_streak
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let passes = match streak.as_mut() {
            Some((id, passes)) if id == event_id => {
                *passes += 1;
                *passes
            }
            _ => {
                *streak = Some((event_id.to_string(), 1));
                1
            }
        };
        if passes >= POISON_PILL_PASSES {
            tracing::error!(
                event_id,
                passes,
                "changelog event {event_id} has failed {passes} passes in a row, blocking sync \
                 behind it: {err}"
            );
        }

        err
    }

    fn event_applied(&self) {
        *self
            .failure_streak
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = None;
    }

    /// Decrypts `proto`.
    async fn decode(&self, proto: ProtoChangelogEvent) -> Result<ChangelogEvent> {
        ChangelogEvent::from_proto(proto, &*self.secrets)
            .await
            .context("failed to decode changelog event")
    }

    /// Applies `event` to local storage: caches (and indexes) the document
    /// it uploads, patches the document, folder or installation it changes
    /// (ignoring one that isn't saved here: a skipped duplicate, or one
    /// deleted meanwhile), puts in the bin (or back) the document it
    /// trashes (or restores), as of the event's time, removes the one it
    /// deletes.
    async fn apply(&self, event: &ChangelogEvent) -> Result<()> {
        let id = event.subject_id;
        let applied = || format!("failed to apply changelog event {}", event.id);
        match &event.change {
            Change::DocumentUploaded { content, metadata } => {
                // `upload` only rejects a duplicate already cached
                // here, so two uploads of the same content that
                // haven't synced yet (or from two devices) both get
                // published: keep the first one cached, skip the
                // rest.
                let duplicate_of = if metadata.checksum.is_empty() {
                    None
                } else {
                    self.document_storage
                        .find_document_by_checksum(&metadata.checksum)
                        .await
                        .with_context(|| {
                            format!(
                                "failed to look up local documents with the same content as document {id}"
                            )
                        })?
                };

                if let Some(existing) = duplicate_of {
                    tracing::warn!(
                        event_id = %event.id,
                        document_id = %id,
                        existing_document_id = %existing,
                        "skipping caching document {id}: a document with the same content is already cached locally as {existing}",
                    );
                    self.indexer.skip_document(id);
                    return Ok(());
                }

                let document = Document::new(id, content.clone(), metadata.clone());
                self.indexer
                    .save_document(&document)
                    .await
                    .with_context(applied)
            }
            Change::DocumentRenamed { .. }
            | Change::DocumentAttributesUpdated { .. }
            | Change::DocumentMoved { .. } => {
                let Some(mut metadata) = self
                    .document_storage
                    .get_metadata(id)
                    .await
                    .with_context(|| format!("failed to load document {id}'s metadata"))?
                else {
                    return Ok(());
                };
                match event.change.clone() {
                    Change::DocumentRenamed { name } => metadata.name = name,
                    Change::DocumentAttributesUpdated {
                        r#type,
                        mut attributes,
                        issued_on,
                    } => {
                        metadata.r#type = r#type;
                        metadata.issued_on = lift_issued_on(issued_on, &mut attributes);
                        metadata.attributes = attributes;
                    }
                    Change::DocumentMoved { folder_id } => metadata.folder_id = folder_id,
                    _ => unreachable!("matched above"),
                }
                self.indexer
                    .update_metadata(id, &metadata)
                    .await
                    .with_context(applied)
            }
            Change::DocumentDeleted => self.indexer.delete_document(id).await.with_context(applied),
            Change::DocumentTrashed => self
                .document_storage
                .trash_document(id, event.recorded_at())
                .await
                .with_context(applied),
            Change::DocumentRestored => self
                .document_storage
                .restore_document(id)
                .await
                .with_context(applied),
            Change::BinRetentionChanged { days } => self
                .document_storage
                .set_bin_retention(*days)
                .await
                .with_context(applied),
            Change::ScriptInstalled {
                label,
                script,
                parameters,
                folder_id,
            } => {
                let installed = InstalledScript::new(
                    id,
                    label.clone(),
                    script.clone(),
                    parameters.clone(),
                    *folder_id,
                );
                let previous = self.installation(id).await?;
                self.reset_scraper_session_on_new_version(previous.as_ref(), &installed)
                    .await
                    .with_context(applied)?;
                self.save_installation(&installed).await
            }
            Change::InstallationCredentialsUpdated { .. }
            | Change::InstallationRenamed { .. }
            | Change::InstallationFolderChanged { .. }
            | Change::InstallationUpgraded { .. } => {
                let Some(mut installed) = self.installation(id).await? else {
                    return Ok(());
                };
                match event.change.clone() {
                    Change::InstallationCredentialsUpdated { parameters } => {
                        installed.set_parameters(parameters);
                    }
                    Change::InstallationRenamed { label } => installed.set_label(label),
                    Change::InstallationFolderChanged { folder_id } => {
                        installed.set_folder_id(folder_id);
                    }
                    Change::InstallationUpgraded { script } => {
                        let previous = installed.clone();
                        installed.set_script(script);
                        self.reset_scraper_session_on_new_version(Some(&previous), &installed)
                            .await
                            .with_context(applied)?;
                    }
                    _ => unreachable!("matched above"),
                }
                self.save_installation(&installed).await
            }
            Change::ScriptUninstalled => {
                self.script_storage
                    .delete_installed_script(id)
                    .await
                    .with_context(|| format!("failed to delete installation {id} locally"))?;
                self.scraper_state_storage
                    .delete_all(&id.to_string())
                    .await
                    .with_context(|| {
                        format!("failed to forget the scraper state of installation {id}")
                    })
            }
            Change::FolderCreated {
                parent_id,
                name,
                appearance,
            } => self
                .folders
                .apply_save(Folder {
                    id,
                    parent_id: *parent_id,
                    name: name.clone(),
                    appearance: *appearance,
                })
                .await
                .with_context(applied),
            Change::FolderRenamed { name } => self
                .folders
                .apply_patch(id, FolderPatch::Rename(name.clone()))
                .await
                .with_context(applied),
            Change::FolderAppearanceChanged { appearance } => self
                .folders
                .apply_patch(id, FolderPatch::Appearance(*appearance))
                .await
                .with_context(applied),
            Change::FolderMoved {
                parent_id,
                appearance,
            } => self
                .folders
                .apply_patch(
                    id,
                    FolderPatch::Move {
                        parent_id: *parent_id,
                        appearance: *appearance,
                    },
                )
                .await
                .with_context(applied),
            Change::FolderDeleted { contents } => self
                .folders
                .apply_delete(id, *contents, event.recorded_at())
                .await
                .with_context(applied),
            Change::AttributeDefined {
                name,
                r#type,
                description,
            } => self
                .attributes
                .save_custom(&AttributeDefinition::custom(
                    name.clone(),
                    *r#type,
                    description.clone(),
                ))
                .await
                .with_context(applied),
            Change::AttributeRemoved { name } => self
                .attributes
                .delete_custom(name)
                .await
                .with_context(applied),
        }
    }

    /// The installation `id` saved here, if any.
    async fn installation(&self, id: Uuid) -> Result<Option<InstalledScript>> {
        self.script_storage
            .find_installed_script(id)
            .await
            .with_context(|| format!("failed to load installation {id}"))
    }

    async fn save_installation(&self, installed: &InstalledScript) -> Result<()> {
        self.script_storage
            .save_installed_script(installed)
            .await
            .with_context(|| {
                format!(
                    "failed to save installation {} locally",
                    installed.installation_id()
                )
            })
    }

    /// Forgets the scraper session saved under `installed`'s installation id
    /// (the name [`crate::domains::scrapers::Service::run_installed`] keeps
    /// it under) unless the installation it replaces has the same script
    /// version: a new version must not trust what an older one recorded
    /// there, such as the URLs `fyde.helpers.save_pdf` skips as already
    /// saved, so its next run fetches every document again. Reinstalling the
    /// same version (e.g. with new credentials) keeps the session.
    async fn reset_scraper_session_on_new_version(
        &self,
        previous: Option<&InstalledScript>,
        installed: &InstalledScript,
    ) -> Result<()> {
        let installation_id = installed.installation_id();
        let version = installed.script().version();
        if previous.is_some_and(|previous| previous.script().version() == version) {
            return Ok(());
        }

        self.scraper_state_storage
            .delete_session(&installation_id.to_string())
            .await
            .with_context(|| {
                format!(
                    "failed to clear the scraper session of installation {installation_id} \
                     for its script version {version}"
                )
            })
    }

    /// One pass of the consume loop spawned by [`Service::start_consume_job`]:
    /// opens a stream from the persisted
    /// cursor and processes events until the stream ends or an error
    /// occurs. Split out of [`Self::run_consume_loop`], which retries it, so
    /// tests can exercise a single pass directly.
    async fn consume_once(&self, callback: &mut (dyn FnMut(ChangelogEvent) + Send)) -> Result<()> {
        let cursor = self
            .cursor_storage
            .get_cursor()
            .await
            .context("failed to read the local changelog cursor")?;

        let since = if cursor.is_nil() { None } else { Some(cursor) };

        while !self
            .server_state
            .is_server_reachable()
            .await
            .context("failed to check server reachability")?
        {
            tokio::time::sleep(SERVER_REACHABILITY_POLL_INTERVAL).await;
        }

        self.count_remaining(since).await;

        let mut stream = self
            .grpc
            .consume_since(since)
            .await
            .with_context(|| format!("failed to open changelog stream from id {since:?}"))?;

        // Whether the indexing model is loaded: documents are indexed as
        // they're cached, so none is applied until it is.
        let mut indexing_ready = false;

        while let Some(proto_event) = stream.next().await {
            let proto_event = proto_event.context("failed to read next changelog event")?;
            let proto_id = proto_event.id.clone();
            let event = self
                .decode(proto_event)
                .await
                .map_err(|err| self.event_failed(&proto_id, err))?;
            let Stamp { session_id, seq } = event.stamp;
            let logged = LoggedEntry {
                id: event.id,
                subject_id: event.subject_id,
                event_type: event.event_type(),
                replay: false,
            };

            // The server can't forge or re-encrypt an event, but it can serve
            // an old one again under a new id, e.g. to roll an installed
            // script or a document's metadata back: a session's events are
            // applied in increasing seq only, so one at or below the last
            // applied from its session is skipped. A gap is fine (a send
            // that failed, an entry pruned).
            let last_seq = self
                .cursor_storage
                .last_seq(session_id)
                .await
                .with_context(|| {
                    format!("failed to read session {session_id}'s last applied seq")
                })?;
            if last_seq.is_some_and(|last_seq| seq <= last_seq) {
                tracing::warn!(
                    event_id = %event.id,
                    subject_id = %event.subject_id,
                    %session_id,
                    seq,
                    "skipping changelog event {}: it replays an event already applied",
                    event.id
                );
                self.cursor_storage
                    .mark_replayed(&LoggedEntry {
                        replay: true,
                        ..logged
                    })
                    .await
                    .with_context(|| {
                        format!("failed to record changelog event {} as a replay", event.id)
                    })?;
                self.cursor_storage
                    .save_cursor(event.id)
                    .await
                    .with_context(|| format!("failed to persist changelog cursor {}", event.id))?;
                self.event_applied();
                self.event_consumed();
                continue;
            }

            // A model that can't be fetched isn't the event's fault, so isn't
            // counted against it.
            if !indexing_ready && event.event_type().writes_document() {
                self.indexer.prepare().await.with_context(|| {
                    format!(
                        "cannot apply changelog event {} before the indexing model is available",
                        event.id
                    )
                })?;
                indexing_ready = true;
            }

            self.apply(&event)
                .await
                .map_err(|err| self.event_failed(&proto_id, err))?;
            self.event_applied();

            self.cursor_storage
                .mark_applied(&logged, session_id, seq)
                .await
                .with_context(|| {
                    format!("failed to record changelog event {} as applied", event.id)
                })?;
            self.cursor_storage
                .save_cursor(event.id)
                .await
                .with_context(|| format!("failed to persist changelog cursor {}", event.id))?;

            self.event_consumed();
            callback(event);
        }

        Ok(())
    }

    /// Plans (see [`plan_compaction`]) and carries out one compaction:
    /// publishes the deletions it calls for, then deletes the dead entries
    /// on the server, a batch at a time, and forgets them here. Every step
    /// is idempotent, so a run cut short (or two devices compacting at
    /// once) is simply finished by the next.
    pub(super) async fn compact(&self) -> Result<Compaction> {
        let entries = self
            .cursor_storage
            .list_entries()
            .await
            .context("failed to list the consumed changelog entries to compact")?;
        // Read after `entries`: see `plan_compaction`.
        let documents: Vec<Uuid> = entries
            .iter()
            .filter(|entry| !entry.replay && entry.event_type.is_about_document())
            .map(|entry| entry.subject_id)
            .collect::<HashSet<_>>()
            .into_iter()
            .collect();
        let mut cached = HashSet::new();
        for chunk in documents.chunks(PRUNE_BATCH) {
            let held = self
                .document_storage
                .get_metadatas(chunk)
                .await
                .context("failed to look up which documents are held here")?;
            cached.extend(held.into_iter().map(|metadata| metadata.id));
        }

        let plan = plan_compaction(&entries, &cached);
        let mut compaction = Compaction::default();

        for document in &plan.deletions {
            self.send(*document, &Change::DocumentDeleted)
                .await
                .with_context(|| {
                    format!("failed to publish the deletion of document {document}, gone from here")
                })?;
            compaction.deletions_published += 1;
        }

        for batch in plan.prunable.chunks(PRUNE_BATCH) {
            let pruned = self
                .grpc
                .prune_entries(batch.to_vec())
                .await
                .with_context(|| format!("failed to prune {} changelog entries", batch.len()))?;
            self.cursor_storage
                .delete_entries(batch)
                .await
                .context("failed to forget pruned changelog entries")?;
            compaction.pruned += pruned.count;
            compaction.released_bytes += pruned.released_bytes;
        }

        Ok(compaction)
    }

    /// The compaction loop spawned beside the consume loop by
    /// [`Service::start_consume_job`] as job `generation`: runs
    /// [`Self::compact`] [`COMPACTION_FIRST_DELAY`] after it starts, then
    /// every [`COMPACTION_INTERVAL`], skipping a run while sync hasn't
    /// caught up, until [`Self::job`] moves past `generation`. A failed
    /// run is logged and tried again at the next one.
    async fn run_compaction_loop(&self, generation: u64) {
        let mut stop = self.job.subscribe();
        let mut delay = COMPACTION_FIRST_DELAY;

        while *stop.borrow_and_update() == generation {
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = stop.changed() => continue,
            }
            delay = COMPACTION_INTERVAL;
            if *stop.borrow() != generation || !self.sync_progress().is_caught_up() {
                continue;
            }
            match self.compact().await {
                Ok(compaction) => tracing::info!(
                    deletions_published = compaction.deletions_published,
                    pruned = compaction.pruned,
                    released_bytes = compaction.released_bytes,
                    "compacted the changelog"
                ),
                Err(err) => tracing::warn!("changelog compaction failed: {err:?}"),
            }
        }
    }

    /// Moves [`Self::job`] on to a new generation and returns it.
    fn next_job(&self) -> u64 {
        self.job.send_modify(|generation| *generation += 1);
        *self.job.borrow()
    }

    /// The retry loop spawned by [`Service::start_consume_job`] onto its own
    /// background task as job `generation`: repeats [`Self::consume_once`]
    /// from the persisted cursor — after [`CONSUME_RECONNECT_DELAY`] after a
    /// clean end of stream, after a growing delay (see
    /// [`CONSUME_RETRY_INITIAL_DELAY`]) after an error, which it logs — until
    /// [`Self::job`] moves past `generation` ([`Service::stop_consume_job`],
    /// or another `start_consume_job`), even mid-delay. Split out as its own inherent method (rather than inlined
    /// in `start_consume_job`'s spawned task) so tests can exercise the loop
    /// directly, synchronously, without needing to observe a detached task's
    /// completion.
    async fn run_consume_loop(
        &self,
        generation: u64,
        callback: &mut (dyn FnMut(ChangelogEvent) + Send),
    ) {
        let mut stop = self.job.subscribe();
        let mut retry_delay = CONSUME_RETRY_INITIAL_DELAY;

        while *stop.borrow_and_update() == generation {
            let delay = tokio::select! {
                result = self.consume_once(callback) => match result {
                    Ok(()) => {
                        retry_delay = CONSUME_RETRY_INITIAL_DELAY;
                        tracing::debug!(
                            "changelog stream ended, reopening it in {CONSUME_RECONNECT_DELAY:?}"
                        );
                        CONSUME_RECONNECT_DELAY
                    }
                    Err(err) => {
                        tracing::error!(
                            "changelog consume failed, retrying in {retry_delay:?}: {err:?}"
                        );
                        let delay = retry_delay;
                        retry_delay = (retry_delay * 2).min(CONSUME_RETRY_MAX_DELAY);
                        delay
                    }
                },
                _ = stop.changed() => continue,
            };
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = stop.changed() => {}
            }
        }
    }
}

#[async_trait]
impl<
    D: DocumentStorage + 'static,
    S: ScriptStorage + 'static,
    P: ScraperStateStorage + 'static,
    O: CursorStorage + 'static,
> Service for ChangelogClient<D, S, P, O>
{
    async fn ensure_master_key(&self) -> Result<()> {
        crypto::ensure_master_key(&*self.secrets).await
    }

    async fn send(&self, subject_id: Uuid, change: &Change) -> Result<()> {
        let event_type = change.event_type();
        let _sending = self.send_lock.lock().await;

        // Saved by `users` when the session opened, and wiped when it ends:
        // a signed-out device has none, and can't publish.
        let session_id = self
            .cursor_storage
            .session_id()
            .await
            .context("failed to read this device's session id")?
            .ok_or_else(|| Error::from(ErrorKind::NotSignedIn))
            .context("no session id saved on this device: not signed in")?;
        // Local state is wiped with the session, so a new one numbers its
        // events from 1.
        let seq = self
            .cursor_storage
            .last_sent_seq()
            .await
            .context("failed to read this device's last sent changelog seq")?
            + 1;
        let stamp = Stamp { session_id, seq };

        let encrypted_content = crypto::encrypt_event(&*self.secrets, stamp, subject_id, change)
            .await
            .context("failed to encrypt changelog event")?;
        if encrypted_content.len() > super::MAX_EVENT_BYTES {
            return Err(ErrorKind::DocumentTooLarge {
                what: format!("the encrypted {event_type:?} event for {subject_id}"),
                size: encrypted_content.len(),
                max: super::MAX_EVENT_BYTES,
            }
            .into());
        }

        // Saved before sending, so a seq is never handed out twice, even if
        // this send fails after the server recorded it: its seq is then
        // only a gap.
        self.cursor_storage
            .save_last_sent_seq(seq)
            .await
            .context("failed to save this device's last sent changelog seq")?;

        self.grpc
            .record_event(encrypted_content)
            .await
            .context("failed to send changelog event to server")?;

        Ok(())
    }

    async fn start_consume_job(
        self: Arc<Self>,
        mut callback: Box<dyn FnMut(ChangelogEvent) + Send>,
    ) -> Result<()> {
        // A new generation, which also ends any job still running: only
        // one task ever consumes.
        let generation = self.next_job();
        *self.progress() = SyncProgress::default();

        let compacting = self.clone();
        tokio::spawn(async move { compacting.run_compaction_loop(generation).await });
        tokio::spawn(async move { self.run_consume_loop(generation, &mut *callback).await });

        Ok(())
    }

    fn stop_consume_job(&self) {
        // `send_modify`, not `send`: `send` is a no-op (doesn't even update
        // the value) when there are currently no receivers, which is
        // exactly the case where `stop_consume_job` is called before
        // `start_consume_job`'s task has subscribed — `send_modify` updates
        // the value unconditionally, so a task that starts afterwards still
        // sees it immediately via `subscribe`.
        self.next_job();
    }

    fn sync_progress(&self) -> SyncProgress {
        *self.progress()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::super::grpc_client::MockFydeClient;
    use super::super::models::Pruned;
    use super::super::storage::MockCursorStorage;
    use super::*;
    use crate::domains::documents::{
        DocumentIndexer, FakeCachedEmbeddings, FakeMetadata, MockEmbedder, MockEmbeddingCache,
        MockIndexer, MockStorage,
    };
    use std::collections::{BTreeMap, HashMap};

    use crate::domains::documents::attributes::MockStorage as MockAttributeStorage;
    use crate::domains::documents::{Attribute, DocumentType, Metadata};
    use crate::domains::documents::{AttributeDefinition as Definition, AttributeType};
    use crate::domains::folders::{
        FakeFolder, FolderAppearance, FolderColor, FolderContents, FolderIcon, MockApplier,
    };
    use crate::domains::scrapers::MockStateStorage;
    use crate::domains::scripts::{
        FakeInstalledScript, FakeScript, MockStorage as MockScriptStorage,
    };
    use crate::domains::secrets::MockService as MockSecretsService;
    use crate::domains::server_state::MockService as MockServerState;

    /// A [`MockFydeClient`] whose server counts nothing left to consume, for
    /// tests where sync progress isn't under test.
    fn counting_grpc() -> MockFydeClient {
        let mut mock = MockFydeClient::new();
        mock.expect_count_since().returning(|_| Ok(0));
        mock
    }

    /// A [`ServerStateService`] mock reporting the server as always
    /// reachable, for tests where reachability isn't under test.
    fn reachable_server_state() -> Arc<dyn ServerStateService> {
        let mut mock = MockServerState::new();
        mock.expect_is_server_reachable().returning(|| Ok(true));
        Arc::new(mock)
    }

    /// A [`SecretsService`] mock with a fixed raw master key set under
    /// [`crate::domains::secrets::MASTER_KEY_SECRET`], for tests
    /// exercising real `crypto::encrypt_event`/`decrypt_event` calls.
    fn fake_secrets() -> Arc<dyn SecretsService> {
        let mut mock = MockSecretsService::new();
        let encoded = crate::domains::users::encode_master_key(b"the-account-master-key")
            .unwrap()
            .to_string();
        mock.expect_get()
            .withf(|key| key == crate::domains::secrets::MASTER_KEY_SECRET)
            .returning(move |_| Ok(Some(encoded.clone())));
        Arc::new(mock)
    }

    /// An indexer with the model loaded, expected to cache nothing.
    fn ready_indexer() -> MockIndexer {
        let mut indexer = MockIndexer::new();
        indexer.expect_prepare().returning(|| Ok(()));
        indexer
    }

    /// An indexer expected to never be called.
    fn idle_indexer() -> Arc<dyn Indexer> {
        Arc::new(MockIndexer::new())
    }

    /// An upload of a document `document_id` whose content is `content`.
    fn proto_event(id: Uuid, document_id: Uuid) -> ProtoChangelogEvent {
        change_proto_event(
            id,
            document_id,
            &Change::DocumentUploaded {
                content: b"content".to_vec(),
                metadata: FakeMetadata::new().build(),
            },
        )
    }

    /// A proto event carrying `change` to `subject_id`, encrypted, as the
    /// first event of a session of its own.
    fn change_proto_event(id: Uuid, subject_id: Uuid, change: &Change) -> ProtoChangelogEvent {
        let stamp = Stamp {
            session_id: Uuid::now_v7(),
            seq: 1,
        };
        stamped_proto_event(id, stamp, subject_id, change)
    }

    /// A proto event carrying `change` to `subject_id`, encrypted, as
    /// `stamp` says.
    fn stamped_proto_event(
        id: Uuid,
        stamp: Stamp,
        subject_id: Uuid,
        change: &Change,
    ) -> ProtoChangelogEvent {
        let encrypted_content = futures::executor::block_on(crypto::encrypt_event(
            &*fake_secrets(),
            stamp,
            subject_id,
            change,
        ))
        .unwrap();
        ProtoChangelogEvent {
            id: id.to_string(),
            encrypted_content,
            session_id: stamp.session_id.to_string(),
        }
    }

    /// The `DocumentRenamed` change used by tests not about its content.
    fn renaming() -> Change {
        Change::DocumentRenamed {
            name: "renamed.pdf".to_string(),
        }
    }

    #[tokio::test]
    async fn consume_decrypts_events_and_caches_the_document() {
        let document_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();

        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .withf(|id| id.is_none())
            .returning(move |_| {
                Ok(futures::stream::iter(vec![Ok(proto_event(event_id, document_id))]).boxed())
            });

        let mut document_storage = MockStorage::new();
        document_storage
            .expect_find_document_by_checksum()
            .times(1)
            .returning(|_| Ok(None));
        let mut indexer = ready_indexer();
        indexer
            .expect_save_document()
            .withf(move |document| document.id() == document_id && document.content() == b"content")
            .times(1)
            .returning(|_| Ok(()));

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_last_seq()
            .times(1)
            .returning(|_| Ok(None));
        cursor_storage
            .expect_mark_applied()
            .times(1)
            .returning(|_, _, _| Ok(()));
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage
            .expect_save_cursor()
            .withf(move |id| *id == event_id)
            .times(1)
            .returning(|_| Ok(()));

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let received = std::sync::Arc::new(Mutex::new(Vec::new()));
        let received_in_callback = received.clone();
        let mut callback = move |event| received_in_callback.lock().unwrap().push(event);
        client.consume_once(&mut callback).await.unwrap();

        let received = received.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].id, event_id);
        assert_eq!(received[0].subject_id, document_id);
        assert_eq!(received[0].event_type(), EventType::DocumentUploaded);
    }

    #[tokio::test]
    async fn consume_records_each_applied_event_under_its_session_and_seq() {
        let document_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let session_id = Uuid::now_v7();
        let proto = stamped_proto_event(
            event_id,
            Stamp { session_id, seq: 3 },
            document_id,
            &renaming(),
        );

        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .returning(move |_| Ok(futures::stream::iter(vec![Ok(proto.clone())]).boxed()));

        let mut document_storage = MockStorage::new();
        document_storage
            .expect_get_metadata()
            .returning(|id| Ok(Some(FakeMetadata::new().with_id(id).build())));
        let mut indexer = ready_indexer();
        indexer.expect_update_metadata().returning(|_, _| Ok(()));

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage
            .expect_last_seq()
            .withf(move |session| *session == session_id)
            .times(1)
            .returning(|_| Ok(Some(2)));
        cursor_storage
            .expect_mark_applied()
            .withf(move |entry, session, seq| {
                *entry
                    == LoggedEntry {
                        id: event_id,
                        subject_id: document_id,
                        event_type: EventType::DocumentRenamed,
                        replay: false,
                    }
                    && *session == session_id
                    && *seq == 3
            })
            .times(1)
            .returning(|_, _, _| Ok(()));
        cursor_storage.expect_save_cursor().returning(|_| Ok(()));

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    /// Seqs may skip (a send that failed, an entry pruned): only going back
    /// is a replay.
    #[tokio::test]
    async fn consume_applies_an_event_after_a_gap_in_its_sessions_seqs() {
        let session_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let proto = stamped_proto_event(
            event_id,
            Stamp { session_id, seq: 9 },
            Uuid::now_v7(),
            &renaming(),
        );

        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .returning(move |_| Ok(futures::stream::iter(vec![Ok(proto.clone())]).boxed()));
        let mut document_storage = MockStorage::new();
        document_storage
            .expect_get_metadata()
            .returning(|id| Ok(Some(FakeMetadata::new().with_id(id).build())));
        let mut indexer = ready_indexer();
        indexer
            .expect_update_metadata()
            .times(1)
            .returning(|_, _| Ok(()));
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage.expect_last_seq().returning(|_| Ok(Some(4)));
        cursor_storage
            .expect_mark_applied()
            .withf(|_, _, seq| *seq == 9)
            .times(1)
            .returning(|_, _, _| Ok(()));
        cursor_storage.expect_save_cursor().returning(|_| Ok(()));
        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let mut consumed = Vec::new();
        client
            .consume_once(&mut |event| consumed.push(event.id()))
            .await
            .unwrap();

        assert_eq!(consumed, vec![event_id]);
    }

    /// The embeddings an upload left in the cache are stored with the
    /// document its event carries, never embedded again, and survive a pass
    /// that failed to save it, so the retried pass still reuses them. The
    /// cursor only moves, and the entry is only dropped, once it's saved.
    #[tokio::test]
    async fn consume_reuses_an_uploads_cached_embeddings_even_after_a_failed_pass() {
        let event_id = Uuid::now_v7();
        let metadata = FakeMetadata::new()
            .with_name("Facture mars.pdf")
            .with_transcript("Montant : 42 €")
            .build();
        let document_id = metadata.id;
        let proto = change_proto_event(
            event_id,
            document_id,
            &Change::DocumentUploaded {
                content: b"content".to_vec(),
                metadata: metadata.clone(),
            },
        );

        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .times(2)
            .returning(move |_| Ok(futures::stream::iter(vec![Ok(proto.clone())]).boxed()));
        let mut document_storage = MockStorage::new();
        document_storage
            .expect_find_document_by_checksum()
            .times(2)
            .returning(|_| Ok(None));

        // No `expect_embed_passages()`: embedding panics.
        let mut embedder = MockEmbedder::new();
        embedder.expect_load().times(2).returning(|| Ok(()));
        embedder.expect_model().return_const("e5.onnx".to_string());

        let cached = Arc::new(
            FakeCachedEmbeddings::new()
                .for_metadata(&metadata, "e5.onnx")
                .build(),
        );
        let mut sequence = mockall::Sequence::new();
        let mut cache = MockEmbeddingCache::new();
        let entry = cached.clone();
        cache
            .expect_get()
            .withf(move |id| *id == document_id)
            .times(2)
            .returning(move |_| Some(entry.clone()));
        let mut indexer_storage = MockStorage::new();
        let expected = cached.embeddings.clone();
        indexer_storage
            .expect_save_document()
            .withf(move |document, embeddings| {
                document.id() == document_id && *embeddings == expected
            })
            .times(1)
            .in_sequence(&mut sequence)
            .returning(
                |_, _| Err(ErrorKind::InvalidChangelogEvent("disk full".to_string()).into()),
            );
        let expected = cached.embeddings.clone();
        indexer_storage
            .expect_save_document()
            .withf(move |_, embeddings| *embeddings == expected)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_, _| Ok(()));
        cache
            .expect_remove()
            .withf(move |id| *id == document_id)
            .times(1)
            .in_sequence(&mut sequence)
            .return_const(());

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage
            .expect_last_seq()
            .times(2)
            .returning(|_| Ok(None));
        cursor_storage
            .expect_mark_applied()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_, _, _| Ok(()));
        cursor_storage
            .expect_save_cursor()
            .withf(move |id| *id == event_id)
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(DocumentIndexer::new(
                indexer_storage,
                Arc::new(embedder),
                Arc::new(cache),
                Arc::new(tokio::sync::Notify::new()),
            )),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let err = client.consume_once(&mut |_| {}).await.unwrap_err();
        assert!(err.to_string().contains("disk full"), "{err}");

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    #[tokio::test]
    async fn consume_skips_a_replayed_event_but_still_advances_the_cursor() {
        let document_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();

        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(vec![Ok(proto_event(event_id, document_id))]).boxed())
        });

        // No expectations set up: the mocks panic if the replay is applied.
        let document_storage = MockStorage::new();

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        // The event is its session's first: at or below what was applied.
        cursor_storage
            .expect_last_seq()
            .times(1)
            .returning(|_| Ok(Some(1)));
        cursor_storage
            .expect_mark_replayed()
            .withf(move |entry| {
                *entry
                    == LoggedEntry {
                        id: event_id,
                        subject_id: document_id,
                        event_type: EventType::DocumentUploaded,
                        replay: true,
                    }
            })
            .times(1)
            .returning(|_| Ok(()));
        cursor_storage
            .expect_save_cursor()
            .withf(move |id| *id == event_id)
            .times(1)
            .returning(|_| Ok(()));

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let calls = Arc::new(Mutex::new(0));
        let calls_in_callback = calls.clone();
        client
            .consume_once(&mut move |_| *calls_in_callback.lock().unwrap() += 1)
            .await
            .unwrap();

        assert_eq!(*calls.lock().unwrap(), 0);
    }

    #[tokio::test]
    async fn consume_skips_caching_a_document_whose_content_is_already_cached_but_still_calls_back()
    {
        let document_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let existing = Uuid::now_v7();

        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(vec![Ok(proto_event(event_id, document_id))]).boxed())
        });

        // No `expect_save_document()` set up: the mock panics if the
        // duplicate is cached anyway.
        let mut document_storage = MockStorage::new();
        document_storage
            .expect_find_document_by_checksum()
            .withf(|checksum| !checksum.is_empty())
            .times(1)
            .returning(move |_| Ok(Some(existing)));

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_last_seq()
            .times(1)
            .returning(|_| Ok(None));
        cursor_storage
            .expect_mark_applied()
            .times(1)
            .returning(|_, _, _| Ok(()));
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage
            .expect_save_cursor()
            .withf(move |id| *id == event_id)
            .times(1)
            .returning(|_| Ok(()));

        // Still told, so it drops the embeddings this upload cached.
        let mut indexer = ready_indexer();
        indexer
            .expect_skip_document()
            .withf(move |id| *id == document_id)
            .times(1)
            .return_const(());

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let received = std::sync::Arc::new(Mutex::new(Vec::new()));
        let received_in_callback = received.clone();
        let mut callback = move |event| received_in_callback.lock().unwrap().push(event);
        client.consume_once(&mut callback).await.unwrap();

        let received = received.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].subject_id, document_id);
    }

    #[tokio::test(start_paused = true)]
    async fn consume_once_waits_for_the_server_to_become_reachable_before_streaming() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let document_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();

        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(vec![Ok(proto_event(event_id, document_id))]).boxed())
        });

        let mut document_storage = MockStorage::new();
        document_storage
            .expect_find_document_by_checksum()
            .returning(|_| Ok(None));
        let mut indexer = ready_indexer();
        indexer.expect_save_document().returning(|_| Ok(()));

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_last_seq()
            .times(1)
            .returning(|_| Ok(None));
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage
            .expect_mark_applied()
            .returning(|_, _, _| Ok(()));
        cursor_storage.expect_save_cursor().returning(|_| Ok(()));

        let reachability_checks = Arc::new(AtomicU32::new(0));
        let reachability_checks_in_mock = reachability_checks.clone();
        let mut server_state = MockServerState::new();
        server_state
            .expect_is_server_reachable()
            .returning(move || {
                let attempt = reachability_checks_in_mock.fetch_add(1, Ordering::SeqCst);
                Ok(attempt >= 2)
            });

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            Arc::new(server_state),
            fake_secrets(),
        );

        let mut callback = |_| {};
        let consume_once_fut = client.consume_once(&mut callback);
        tokio::pin!(consume_once_fut);

        // Not yet reachable on the first two checks, so the stream must not
        // have been opened yet.
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_once_fut)
            .await
            .unwrap_err();
        assert_eq!(reachability_checks.load(Ordering::SeqCst), 1);

        tokio::time::advance(SERVER_REACHABILITY_POLL_INTERVAL).await;
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_once_fut)
            .await
            .unwrap_err();
        assert_eq!(reachability_checks.load(Ordering::SeqCst), 2);

        // Third check reports reachable, so the pass should now complete.
        tokio::time::advance(SERVER_REACHABILITY_POLL_INTERVAL).await;
        consume_once_fut.await.unwrap();
        assert_eq!(reachability_checks.load(Ordering::SeqCst), 3);
    }

    /// A cursor storage expecting a single pass from the very beginning of
    /// the changelog that consumes exactly `event_id`.
    fn cursor_storage_consuming(event_id: Uuid) -> MockCursorStorage {
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_last_seq()
            .times(1)
            .returning(|_| Ok(None));
        cursor_storage
            .expect_mark_applied()
            .times(1)
            .returning(|_, _, _| Ok(()));
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage
            .expect_save_cursor()
            .withf(move |id| *id == event_id)
            .times(1)
            .returning(|_| Ok(()));
        cursor_storage
    }

    /// A gRPC mock streaming the single `event`.
    fn grpc_streaming(event: ProtoChangelogEvent) -> MockFydeClient {
        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .returning(move |_| Ok(futures::stream::iter(vec![Ok(event.clone())]).boxed()));
        mock_grpc
    }

    /// A changelog client consuming the single `event` through
    /// `script_storage` and `state_storage`, and nothing else.
    fn client_applying_scripts(
        event: ProtoChangelogEvent,
        cursor_storage: MockCursorStorage,
        script_storage: MockScriptStorage,
        state_storage: MockStateStorage,
    ) -> ChangelogClient<MockStorage, MockScriptStorage, MockStateStorage, MockCursorStorage> {
        // No `MockStorage` expectations: a script event must never touch
        // the documents cache.
        ChangelogClient::new(
            grpc_streaming(event),
            MockStorage::new(),
            idle_indexer(),
            script_storage,
            state_storage,
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        )
    }

    /// The `ScriptInstalled` change publishing `installed`.
    fn installing(installed: &InstalledScript) -> Change {
        Change::ScriptInstalled {
            label: installed.label().to_string(),
            script: installed.script().clone(),
            parameters: installed.parameters().clone(),
            folder_id: installed.folder_id(),
        }
    }

    /// Consumes `change` to the installation saved here as `previous`,
    /// expecting it saved as `expected`, with `state_storage` as the
    /// scraper state.
    async fn consume_installation_change(
        previous: Option<InstalledScript>,
        change: Change,
        expected: InstalledScript,
        state_storage: MockStateStorage,
    ) {
        let installation_id = expected.installation_id();
        let event_id = Uuid::now_v7();

        let mut script_storage = MockScriptStorage::new();
        script_storage
            .expect_find_installed_script()
            .withf(move |id| *id == installation_id)
            .times(1)
            .returning(move |_| Ok(previous.clone()));
        script_storage
            .expect_save_installed_script()
            .withf(move |saved| *saved == expected)
            .times(1)
            .returning(|_| Ok(()));

        let client = client_applying_scripts(
            change_proto_event(event_id, installation_id, &change),
            cursor_storage_consuming(event_id),
            script_storage,
            state_storage,
        );

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    /// A scraper state storage expecting `installation_id`'s session to be
    /// cleared, once.
    fn state_storage_clearing(installation_id: Uuid) -> MockStateStorage {
        let mut state_storage = MockStateStorage::new();
        state_storage
            .expect_delete_session()
            .withf(move |name| name == installation_id.to_string())
            .times(1)
            .returning(|_| Ok(()));
        state_storage
    }

    #[tokio::test]
    async fn consume_saves_a_new_installation_and_clears_any_stale_scraper_session() {
        let installed = FakeInstalledScript::new().build();
        let installation_id = installed.installation_id();

        consume_installation_change(
            None,
            installing(&installed),
            installed,
            state_storage_clearing(installation_id),
        )
        .await;
    }

    #[tokio::test]
    async fn consume_clears_the_scraper_session_when_an_installation_is_upgraded() {
        let script = FakeScript::new().with_version(1).build();
        let previous = FakeInstalledScript::new()
            .with_script(script.clone())
            .build();
        let installation_id = previous.installation_id();
        let upgrade = FakeScript::new()
            .with_id(script.id())
            .with_version(2)
            .build();
        let mut expected = previous.clone();
        expected.set_script(upgrade.clone());

        consume_installation_change(
            Some(previous),
            Change::InstallationUpgraded { script: upgrade },
            expected,
            state_storage_clearing(installation_id),
        )
        .await;
    }

    #[tokio::test]
    async fn consume_keeps_the_scraper_session_when_the_same_script_version_is_reinstalled() {
        let script = FakeScript::new().with_version(3).build();
        let previous = FakeInstalledScript::new()
            .with_script(script.clone())
            .build();
        let new = FakeInstalledScript::new()
            .with_installation_id(previous.installation_id())
            .with_script(script)
            .build();

        // No `expect_delete_session`: clearing the session would panic.
        consume_installation_change(
            Some(previous),
            installing(&new),
            new,
            MockStateStorage::new(),
        )
        .await;
    }

    #[tokio::test]
    async fn consume_patches_the_installation_saved_here_with_each_change() {
        let previous = FakeInstalledScript::new()
            .with_label("Marie")
            .with_parameters(HashMap::from([(
                "username".to_string(),
                serde_json::json!("marie"),
            )]))
            .build();
        let parameters =
            HashMap::from([("username".to_string(), serde_json::json!("marie.dupont"))]);
        let folder_id = Uuid::now_v7();
        let mut credentials = previous.clone();
        credentials.set_parameters(parameters.clone());
        let mut renamed = previous.clone();
        renamed.set_label("Compte pro".to_string());
        let mut refiled = previous.clone();
        refiled.set_folder_id(Some(folder_id));

        for (change, expected) in [
            (
                Change::InstallationCredentialsUpdated { parameters },
                credentials,
            ),
            (
                Change::InstallationRenamed {
                    label: "Compte pro".to_string(),
                },
                renamed,
            ),
            (
                Change::InstallationFolderChanged {
                    folder_id: Some(folder_id),
                },
                refiled,
            ),
        ] {
            // No `expect_delete_session`: only an upgrade clears it.
            consume_installation_change(
                Some(previous.clone()),
                change,
                expected,
                MockStateStorage::new(),
            )
            .await;
        }
    }

    #[tokio::test]
    async fn consume_ignores_a_change_to_an_installation_not_saved_here() {
        let installation_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let mut script_storage = MockScriptStorage::new();
        script_storage
            .expect_find_installed_script()
            .times(1)
            .returning(|_| Ok(None));
        // No `expect_save_installed_script`: saving would panic.
        let client = client_applying_scripts(
            change_proto_event(
                event_id,
                installation_id,
                &Change::InstallationRenamed {
                    label: "Compte pro".to_string(),
                },
            ),
            cursor_storage_consuming(event_id),
            script_storage,
            MockStateStorage::new(),
        );

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    #[tokio::test]
    async fn consume_reports_each_installation_event_to_the_callback() {
        let installed = FakeInstalledScript::new().build();
        let installation_id = installed.installation_id();
        let event_id = Uuid::now_v7();
        let mut script_storage = MockScriptStorage::new();
        script_storage
            .expect_find_installed_script()
            .returning(|_| Ok(None));
        script_storage
            .expect_save_installed_script()
            .returning(|_| Ok(()));
        let client = client_applying_scripts(
            change_proto_event(event_id, installation_id, &installing(&installed)),
            cursor_storage_consuming(event_id),
            script_storage,
            state_storage_clearing(installation_id),
        );

        let received = std::sync::Arc::new(Mutex::new(Vec::new()));
        let received_in_callback = received.clone();
        let mut callback = move |event| received_in_callback.lock().unwrap().push(event);
        client.consume_once(&mut callback).await.unwrap();

        let received = received.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].event_type(), EventType::ScriptInstalled);
        assert_eq!(received[0].subject_id(), installation_id);
    }

    #[tokio::test]
    async fn consume_deletes_the_installation_and_its_scraper_state_for_an_uninstall_event() {
        let installation_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let event = change_proto_event(event_id, installation_id, &Change::ScriptUninstalled);

        let mut script_storage = MockScriptStorage::new();
        script_storage
            .expect_delete_installed_script()
            .withf(move |id| *id == installation_id)
            .times(1)
            .returning(|_| Ok(()));
        let mut state_storage = MockStateStorage::new();
        state_storage
            .expect_delete_all()
            .withf(move |name| name == installation_id.to_string())
            .times(1)
            .returning(|_| Ok(()));

        let client = client_applying_scripts(
            event,
            cursor_storage_consuming(event_id),
            script_storage,
            state_storage,
        );

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    /// A changelog client consuming the single `event`, applying folder
    /// events through `folders` and nothing else.
    fn client_applying_folders(
        event: ProtoChangelogEvent,
        cursor_storage: MockCursorStorage,
        folders: MockApplier,
    ) -> ChangelogClient<MockStorage, MockScriptStorage, MockStateStorage, MockCursorStorage> {
        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .return_once(move |_| Ok(futures::stream::iter(vec![Ok(event)]).boxed()));
        ChangelogClient::new(
            mock_grpc,
            MockStorage::new(),
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(folders),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        )
    }

    #[tokio::test]
    async fn consume_saves_a_created_folder() {
        let folder = FakeFolder::new().build();
        let event_id = Uuid::now_v7();
        let event = change_proto_event(
            event_id,
            folder.id,
            &Change::FolderCreated {
                parent_id: folder.parent_id,
                name: folder.name.clone(),
                appearance: folder.appearance,
            },
        );
        let mut folders = MockApplier::new();
        let expected = folder.clone();
        folders
            .expect_apply_save()
            .withf(move |saved| *saved == expected)
            .times(1)
            .returning(|_| Ok(()));
        let client = client_applying_folders(event, cursor_storage_consuming(event_id), folders);

        let received = std::sync::Arc::new(Mutex::new(Vec::new()));
        let received_in_callback = received.clone();
        let mut callback = move |event| received_in_callback.lock().unwrap().push(event);
        client.consume_once(&mut callback).await.unwrap();

        let received = received.lock().unwrap();
        assert_eq!(received.len(), 1);
        assert_eq!(received[0].event_type(), EventType::FolderCreated);
        assert_eq!(received[0].subject_id(), folder.id);
    }

    #[tokio::test]
    async fn consume_patches_a_folder_with_each_change() {
        let appearance = FolderAppearance {
            color: FolderColor::Teal,
            icon: FolderIcon::Briefcase,
        };
        let parent_id = Uuid::now_v7();
        for (change, patch) in [
            (
                Change::FolderRenamed {
                    name: "Emploi".to_string(),
                },
                FolderPatch::Rename("Emploi".to_string()),
            ),
            (
                Change::FolderAppearanceChanged { appearance },
                FolderPatch::Appearance(appearance),
            ),
            (
                Change::FolderMoved {
                    parent_id: Some(parent_id),
                    appearance: None,
                },
                FolderPatch::Move {
                    parent_id: Some(parent_id),
                    appearance: None,
                },
            ),
        ] {
            let folder_id = Uuid::now_v7();
            let event_id = Uuid::now_v7();
            let mut folders = MockApplier::new();
            folders
                .expect_apply_patch()
                .with(
                    mockall::predicate::eq(folder_id),
                    mockall::predicate::eq(patch),
                )
                .times(1)
                .returning(|_, _| Ok(()));
            let client = client_applying_folders(
                change_proto_event(event_id, folder_id, &change),
                cursor_storage_consuming(event_id),
                folders,
            );

            client.consume_once(&mut |_| {}).await.unwrap();
        }
    }

    #[tokio::test]
    async fn consume_applies_a_delete_folder_event_as_of_its_time() {
        let folder_id = Uuid::now_v7();
        let event_id = event_id_at(1_700_000_000);
        let event = change_proto_event(
            event_id,
            folder_id,
            &Change::FolderDeleted {
                contents: FolderContents::Keep,
            },
        );
        let mut folders = MockApplier::new();
        folders
            .expect_apply_delete()
            .with(
                mockall::predicate::eq(folder_id),
                mockall::predicate::eq(FolderContents::Keep),
                mockall::predicate::eq(1_700_000_000),
            )
            .times(1)
            .returning(|_, _, _| Ok(()));
        let client = client_applying_folders(event, cursor_storage_consuming(event_id), folders);

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    #[tokio::test]
    async fn consume_deletes_the_cached_document_for_a_deleted_event() {
        let document_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();

        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(vec![Ok(change_proto_event(
                event_id,
                document_id,
                &Change::DocumentDeleted,
            ))])
            .boxed())
        });

        // No `expect_prepare()`: a deletion embeds nothing, so it doesn't
        // wait for the indexing model.
        let mut indexer = MockIndexer::new();
        indexer
            .expect_delete_document()
            .withf(move |id| *id == document_id)
            .times(1)
            .returning(|_| Ok(()));

        // No expectations: the document is deleted through the indexer.
        let document_storage = MockStorage::new();

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_last_seq()
            .times(1)
            .returning(|_| Ok(None));
        cursor_storage
            .expect_mark_applied()
            .times(1)
            .returning(|_, _, _| Ok(()));
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage
            .expect_save_cursor()
            .withf(move |id| *id == event_id)
            .times(1)
            .returning(|_| Ok(()));

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let mut received = Vec::new();
        client
            .consume_once(&mut |event| received.push(event))
            .await
            .unwrap();

        assert_eq!(received.len(), 1);
        assert_eq!(received[0].event_type(), EventType::DocumentDeleted);
        assert_eq!(received[0].subject_id, document_id);
    }

    /// Sets up what a mock is expected to be called with.
    type ExpectOn<M> = Box<dyn Fn(&mut M)>;

    /// A time-ordered event id recorded at `seconds` past the Unix epoch.
    fn event_id_at(seconds: u64) -> Uuid {
        Uuid::new_v7(uuid::Timestamp::from_unix(uuid::NoContext, seconds, 0))
    }

    #[tokio::test]
    async fn consume_applies_the_bins_events_to_the_cached_documents() {
        let document_id = Uuid::now_v7();
        let cases: Vec<(Change, ExpectOn<MockStorage>)> = vec![
            (
                Change::DocumentTrashed,
                Box::new(move |storage: &mut MockStorage| {
                    storage
                        .expect_trash_document()
                        .with(
                            mockall::predicate::eq(document_id),
                            mockall::predicate::eq(1_700_000_000),
                        )
                        .times(1)
                        .returning(|_, _| Ok(()));
                }),
            ),
            (
                Change::DocumentRestored,
                Box::new(move |storage: &mut MockStorage| {
                    storage
                        .expect_restore_document()
                        .with(mockall::predicate::eq(document_id))
                        .times(1)
                        .returning(|_| Ok(()));
                }),
            ),
            (
                Change::BinRetentionChanged { days: 7 },
                Box::new(|storage: &mut MockStorage| {
                    storage
                        .expect_set_bin_retention()
                        .with(mockall::predicate::eq(7))
                        .times(1)
                        .returning(|_| Ok(()));
                }),
            ),
        ];

        for (change, expect) in cases {
            let event_id = event_id_at(1_700_000_000);
            let mut mock_grpc = counting_grpc();
            let proto = change_proto_event(event_id, document_id, &change);
            mock_grpc
                .expect_consume_since()
                .returning(move |_| Ok(futures::stream::iter(vec![Ok(proto.clone())]).boxed()));
            let mut document_storage = MockStorage::new();
            expect(&mut document_storage);
            // No `expect_prepare()`: the bin's events embed nothing.
            let client = ChangelogClient::new(
                mock_grpc,
                document_storage,
                Arc::new(MockIndexer::new()),
                MockScriptStorage::new(),
                MockStateStorage::new(),
                Arc::new(MockApplier::new()),
                Arc::new(MockAttributeStorage::new()),
                cursor_storage_consuming(event_id),
                reachable_server_state(),
                fake_secrets(),
            );

            let mut received = Vec::new();
            client
                .consume_once(&mut |event| received.push(event))
                .await
                .unwrap();

            assert_eq!(received.len(), 1, "{change:?}");
            assert_eq!(received[0].event_type(), change.event_type());
        }
    }

    #[tokio::test]
    async fn consume_does_not_advance_past_a_deletion_it_failed_to_apply() {
        let event_id = Uuid::now_v7();

        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(vec![Ok(change_proto_event(
                event_id,
                Uuid::now_v7(),
                &Change::DocumentDeleted,
            ))])
            .boxed())
        });

        let mut indexer = MockIndexer::new();
        indexer
            .expect_delete_document()
            .returning(|_| Err(ErrorKind::InvalidChangelogEvent("disk full".into()).into()));

        // No `expect_mark_applied()`/`expect_save_cursor()`: the cursor
        // stays before the event, so the next pass retries it.
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage.expect_last_seq().returning(|_| Ok(None));
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));

        let client = ChangelogClient::new(
            mock_grpc,
            MockStorage::new(),
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let err = client.consume_once(&mut |_| {}).await.unwrap_err();

        assert!(err.has_context(), "missing context: {err}");
    }

    #[tokio::test]
    async fn consume_patches_the_cached_documents_metadata_with_each_change() {
        let folder_id = Uuid::now_v7();
        let attributes = BTreeMap::from([("amount".to_string(), Attribute::Integer(42))]);
        let cached = FakeMetadata::new()
            .with_name("old.pdf")
            .with_folder(None)
            .build();
        for (change, expected) in [
            (
                renaming(),
                Metadata {
                    name: "renamed.pdf".to_string(),
                    ..cached.clone()
                },
            ),
            (
                Change::DocumentAttributesUpdated {
                    r#type: Some(DocumentType::Invoice),
                    attributes: attributes.clone(),
                    issued_on: Some("2026-01-31".to_string()),
                },
                Metadata {
                    r#type: Some(DocumentType::Invoice),
                    attributes: attributes.clone(),
                    issued_on: Some("2026-01-31".to_string()),
                    ..cached.clone()
                },
            ),
            (
                // Published before the date was a field of its own.
                Change::DocumentAttributesUpdated {
                    r#type: Some(DocumentType::Invoice),
                    attributes: BTreeMap::from([
                        ("amount".to_string(), Attribute::Integer(42)),
                        (
                            "issued_on".to_string(),
                            Attribute::Date("2025-12-01".to_string()),
                        ),
                    ]),
                    issued_on: None,
                },
                Metadata {
                    r#type: Some(DocumentType::Invoice),
                    attributes: attributes.clone(),
                    issued_on: Some("2025-12-01".to_string()),
                    ..cached.clone()
                },
            ),
            (
                Change::DocumentMoved {
                    folder_id: Some(folder_id),
                },
                Metadata {
                    folder_id: Some(folder_id),
                    ..cached.clone()
                },
            ),
        ] {
            let document_id = cached.id;
            let event_id = Uuid::now_v7();

            let mut document_storage = MockStorage::new();
            let held = cached.clone();
            document_storage
                .expect_get_metadata()
                .withf(move |id| *id == document_id)
                .times(1)
                .returning(move |_| Ok(Some(held.clone())));
            let mut indexer = ready_indexer();
            indexer
                .expect_update_metadata()
                .withf(move |id, metadata| *id == document_id && *metadata == expected)
                .times(1)
                .returning(|_, _| Ok(()));

            let client = ChangelogClient::new(
                grpc_streaming(change_proto_event(event_id, document_id, &change)),
                document_storage,
                Arc::new(indexer),
                MockScriptStorage::new(),
                MockStateStorage::new(),
                Arc::new(MockApplier::new()),
                Arc::new(MockAttributeStorage::new()),
                cursor_storage_consuming(event_id),
                reachable_server_state(),
                fake_secrets(),
            );

            client.consume_once(&mut |_| {}).await.unwrap();
        }
    }

    #[tokio::test]
    async fn consume_ignores_a_change_to_a_document_not_cached_here() {
        let document_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let mut document_storage = MockStorage::new();
        document_storage
            .expect_get_metadata()
            .times(1)
            .returning(|_| Ok(None));

        // No `expect_update_metadata`: updating would panic.
        let client = ChangelogClient::new(
            grpc_streaming(change_proto_event(event_id, document_id, &renaming())),
            document_storage,
            Arc::new(ready_indexer()),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage_consuming(event_id),
            reachable_server_state(),
            fake_secrets(),
        );

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    #[tokio::test]
    async fn consume_resumes_from_the_persisted_cursor() {
        let document_id = Uuid::now_v7();
        let cursor = Uuid::now_v7();
        let event_id = Uuid::now_v7();

        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .withf(move |id| *id == Some(cursor))
            .returning(move |_| {
                let event = proto_event(event_id, document_id);
                Ok(futures::stream::iter(vec![Ok(event)]).boxed())
            });

        let mut document_storage = MockStorage::new();
        document_storage
            .expect_find_document_by_checksum()
            .returning(|_| Ok(None));
        let mut indexer = ready_indexer();
        indexer.expect_save_document().returning(|_| Ok(()));

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_last_seq()
            .times(1)
            .returning(|_| Ok(None));
        cursor_storage
            .expect_mark_applied()
            .times(1)
            .returning(|_, _, _| Ok(()));
        cursor_storage
            .expect_get_cursor()
            .returning(move || Ok(cursor));
        cursor_storage
            .expect_save_cursor()
            .withf(move |id| *id == event_id)
            .times(1)
            .returning(|_| Ok(()));

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    /// A client streaming `events` from the beginning (nil cursor), caching
    /// every `DocumentUploaded` event that gets that far as a new document.
    fn client_streaming(
        events: Vec<ProtoChangelogEvent>,
    ) -> ChangelogClient<MockStorage, MockScriptStorage, MockStateStorage, MockCursorStorage> {
        client_streaming_from(counting_grpc(), events)
    }

    /// [`client_streaming`] over `mock_grpc`, which must answer
    /// `count_since` itself.
    fn client_streaming_from(
        mut mock_grpc: MockFydeClient,
        events: Vec<ProtoChangelogEvent>,
    ) -> ChangelogClient<MockStorage, MockScriptStorage, MockStateStorage, MockCursorStorage> {
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(events.clone().into_iter().map(Ok)).boxed())
        });

        let mut document_storage = MockStorage::new();
        document_storage
            .expect_find_document_by_checksum()
            .returning(|_| Ok(None));
        let mut indexer = ready_indexer();
        indexer.expect_save_document().returning(|_| Ok(()));

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage.expect_last_seq().returning(|_| Ok(None));
        cursor_storage
            .expect_mark_applied()
            .returning(|_, _, _| Ok(()));
        cursor_storage.expect_save_cursor().returning(|_| Ok(()));

        ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        )
    }

    /// Two chained events, as [`client_streaming`] streams them.
    fn two_chained_events() -> Vec<ProtoChangelogEvent> {
        let (first_id, second_id) = (Uuid::now_v7(), Uuid::now_v7());
        vec![
            proto_event(first_id, Uuid::now_v7()),
            proto_event(second_id, Uuid::now_v7()),
        ]
    }

    /// A [`MockFydeClient`] whose server counts `count` events from the
    /// beginning of the changelog.
    fn grpc_counting(count: u64) -> MockFydeClient {
        let mut mock = MockFydeClient::new();
        mock.expect_count_since()
            .withf(|id| id.is_none())
            .returning(move |_| Ok(count));
        mock
    }

    #[tokio::test]
    async fn sync_progress_counts_consumed_events_against_the_servers_count() {
        let client = client_streaming_from(grpc_counting(3), two_chained_events());

        client.consume_once(&mut |_| {}).await.unwrap();

        let progress = client.sync_progress();
        assert_eq!(
            progress,
            SyncProgress {
                consumed: 2,
                total: Some(3)
            }
        );
        assert!(!progress.is_caught_up());
    }

    #[tokio::test]
    async fn sync_progress_raises_the_total_for_events_recorded_after_the_count() {
        let client = client_streaming_from(grpc_counting(1), two_chained_events());

        client.consume_once(&mut |_| {}).await.unwrap();

        let progress = client.sync_progress();
        assert_eq!(
            progress,
            SyncProgress {
                consumed: 2,
                total: Some(2)
            }
        );
        assert!(progress.is_caught_up());
    }

    #[tokio::test]
    async fn sync_progress_is_caught_up_at_once_when_nothing_is_left_to_consume() {
        let client = client_streaming_from(grpc_counting(0), Vec::new());

        client.consume_once(&mut |_| {}).await.unwrap();

        assert!(client.sync_progress().is_caught_up());
    }

    #[tokio::test]
    async fn sync_progress_adds_a_later_passs_count_to_what_was_consumed() {
        let mut mock_grpc = MockFydeClient::new();
        let mut counts = vec![2, 1].into_iter();
        mock_grpc
            .expect_count_since()
            .returning(move |_| Ok(counts.next().unwrap()));
        let client = client_streaming_from(mock_grpc, two_chained_events());

        client.consume_once(&mut |_| {}).await.unwrap();
        client.consume_once(&mut |_| {}).await.unwrap();

        // 2 consumed, then 1 more counted: 3, until the second pass's two
        // events raise it.
        assert_eq!(
            client.sync_progress(),
            SyncProgress {
                consumed: 4,
                total: Some(4)
            }
        );
    }

    #[tokio::test]
    async fn sync_progress_has_no_total_but_consumes_when_the_server_cannot_count() {
        let mut mock_grpc = MockFydeClient::new();
        mock_grpc.expect_count_since().returning(|_| {
            Err(ErrorKind::InvalidResponse("CountSince is not implemented".into()).into())
        });
        let client = client_streaming_from(mock_grpc, two_chained_events());

        let mut consumed = 0;
        client.consume_once(&mut |_| consumed += 1).await.unwrap();

        assert_eq!(consumed, 2);
        let progress = client.sync_progress();
        assert_eq!(
            progress,
            SyncProgress {
                consumed: 2,
                total: None
            }
        );
        assert!(!progress.is_caught_up());
    }

    #[tokio::test]
    async fn consume_applies_a_sessions_events_in_turn() {
        let session_id = Uuid::now_v7();
        let (first_id, second_id) = (Uuid::now_v7(), Uuid::now_v7());
        let first = stamped_proto_event(
            first_id,
            Stamp { session_id, seq: 1 },
            Uuid::now_v7(),
            &Change::DocumentDeleted,
        );
        let second = stamped_proto_event(
            second_id,
            Stamp { session_id, seq: 2 },
            Uuid::now_v7(),
            &Change::DocumentDeleted,
        );
        let applied = Arc::new(Mutex::new(None::<u64>));

        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(vec![Ok(first.clone()), Ok(second.clone())]).boxed())
        });
        let mut indexer = MockIndexer::new();
        indexer
            .expect_delete_document()
            .times(2)
            .returning(|_| Ok(()));
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        let reading = applied.clone();
        cursor_storage
            .expect_last_seq()
            .returning(move |_| Ok(*reading.lock().unwrap()));
        let writing = applied.clone();
        cursor_storage
            .expect_mark_applied()
            .returning(move |_, _, seq| {
                *writing.lock().unwrap() = Some(seq);
                Ok(())
            });
        cursor_storage.expect_save_cursor().returning(|_| Ok(()));
        let client = ChangelogClient::new(
            mock_grpc,
            MockStorage::new(),
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let mut consumed = Vec::new();
        client
            .consume_once(&mut |event| consumed.push(event.id()))
            .await
            .unwrap();

        assert_eq!(consumed, vec![first_id, second_id]);
        assert_eq!(*applied.lock().unwrap(), Some(2));
    }

    #[tokio::test]
    async fn consume_fails_on_an_event_it_cannot_decrypt() {
        let undecryptable = ProtoChangelogEvent {
            id: Uuid::now_v7().to_string(),
            encrypted_content: vec![0; 128],
            session_id: Uuid::now_v7().to_string(),
        };
        let client = client_streaming(vec![undecryptable]);

        let mut consumed = 0;
        let err = client
            .consume_once(&mut |_| consumed += 1)
            .await
            .unwrap_err();

        assert!(err.has_context(), "missing context: {err}");
        assert_eq!(consumed, 0);
    }

    /// A server serving an event under another session, e.g. to get a
    /// replay past the seq check, is caught: the session encrypted with it
    /// says who really published it.
    #[tokio::test]
    async fn consume_rejects_an_event_the_server_attributes_to_another_session() {
        let proto = ProtoChangelogEvent {
            session_id: Uuid::now_v7().to_string(),
            ..stamped_proto_event(
                Uuid::now_v7(),
                Stamp {
                    session_id: Uuid::now_v7(),
                    seq: 1,
                },
                Uuid::now_v7(),
                &Change::DocumentDeleted,
            )
        };
        let client = client_streaming(vec![proto]);

        let mut consumed = 0;
        let err = client
            .consume_once(&mut |_| consumed += 1)
            .await
            .unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::InvalidChangelogEvent);
        assert_eq!(consumed, 0);
    }

    /// An entry the server names no recording session for is invalid: it
    /// names one for every entry.
    #[tokio::test]
    async fn consume_rejects_an_event_the_server_names_no_session_for() {
        let proto = ProtoChangelogEvent {
            session_id: String::new(),
            ..stamped_proto_event(
                Uuid::now_v7(),
                Stamp {
                    session_id: Uuid::now_v7(),
                    seq: 1,
                },
                Uuid::now_v7(),
                &Change::DocumentDeleted,
            )
        };
        let client = client_streaming(vec![proto]);

        let mut consumed = 0;
        let err = client
            .consume_once(&mut |_| consumed += 1)
            .await
            .unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::InvalidChangelogEvent);
        assert!(err.has_context(), "missing context: {err}");
        assert_eq!(consumed, 0);
    }

    /// The session an event is ordered and deduped by is the one encrypted
    /// with it.
    #[tokio::test]
    async fn consume_orders_an_event_by_the_session_encrypted_with_it() {
        let session_id = Uuid::now_v7();
        let event_id = Uuid::now_v7();
        let proto = stamped_proto_event(
            event_id,
            Stamp { session_id, seq: 2 },
            Uuid::now_v7(),
            &Change::DocumentDeleted,
        );

        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .returning(move |_| Ok(futures::stream::iter(vec![Ok(proto.clone())]).boxed()));
        let mut indexer = MockIndexer::new();
        indexer
            .expect_delete_document()
            .times(1)
            .returning(|_| Ok(()));
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage
            .expect_last_seq()
            .withf(move |session| *session == session_id)
            .times(1)
            .returning(|_| Ok(Some(1)));
        cursor_storage
            .expect_mark_applied()
            .withf(move |_, session, seq| *session == session_id && *seq == 2)
            .times(1)
            .returning(|_, _, _| Ok(()));
        cursor_storage.expect_save_cursor().returning(|_| Ok(()));
        let client = ChangelogClient::new(
            mock_grpc,
            MockStorage::new(),
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let mut consumed = Vec::new();
        client
            .consume_once(&mut |event| consumed.push(event.id()))
            .await
            .unwrap();

        assert_eq!(consumed, vec![event_id]);
    }

    #[tokio::test(start_paused = true)]
    async fn run_consume_loop_never_returns_and_retries_after_an_error() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_in_mock = attempts.clone();
        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            if attempts_in_mock.fetch_add(1, Ordering::SeqCst) == 0 {
                Err(ErrorKind::InvalidChangelogEvent("boom".to_string()).into())
            } else {
                // A never-ending stream, mirroring the real `WatchEvents`
                // RPC staying open: this keeps the retried attempt parked
                // awaiting the next event, rather than looping back into
                // `consume_since` in a tight, unyielding busy loop the way
                // an immediately-exhausted stream would.
                Ok(futures::stream::pending().boxed())
            }
        });

        let document_storage = MockStorage::new();

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let mut callback = |_| {};
        let consume_fut = client.run_consume_loop(0, &mut callback);
        tokio::pin!(consume_fut);

        // The first attempt fails immediately; the loop waits before retrying.
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Once the delay is over it retries, parking in the second attempt's
        // never-ending stream rather than returning.
        tokio::time::advance(CONSUME_RETRY_INITIAL_DELAY).await;
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn run_consume_loop_waits_before_reopening_a_stream_that_ended_cleanly() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let attempts = Arc::new(AtomicU32::new(0));
        let attempts_in_mock = attempts.clone();
        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            attempts_in_mock.fetch_add(1, Ordering::SeqCst);
            Ok(futures::stream::empty().boxed())
        });
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        let client = ChangelogClient::new(
            mock_grpc,
            MockStorage::new(),
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        let mut callback = |_| {};
        let consume_fut = client.run_consume_loop(0, &mut callback);
        tokio::pin!(consume_fut);

        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Not reopened before the delay is over...
        tokio::time::advance(CONSUME_RECONNECT_DELAY / 2).await;
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // ...and reopened once it is.
        tokio::time::advance(CONSUME_RECONNECT_DELAY / 2).await;
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    /// A client whose every `consume_since` fails, counting the attempts in
    /// `attempts`.
    fn always_failing_client(
        attempts: Arc<std::sync::atomic::AtomicU32>,
    ) -> ChangelogClient<MockStorage, MockScriptStorage, MockStateStorage, MockCursorStorage> {
        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            attempts.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Err(ErrorKind::InvalidChangelogEvent("boom".to_string()).into())
        });

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));

        ChangelogClient::new(
            mock_grpc,
            MockStorage::new(),
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        )
    }

    #[tokio::test(start_paused = true)]
    async fn run_consume_loop_doubles_its_retry_delay_after_each_failure() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let attempts = Arc::new(AtomicU32::new(0));
        let client = always_failing_client(attempts.clone());

        let mut callback = |_| {};
        let consume_fut = client.run_consume_loop(0, &mut callback);
        tokio::pin!(consume_fut);

        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);

        // Second attempt after the initial delay...
        tokio::time::advance(CONSUME_RETRY_INITIAL_DELAY).await;
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        // ...the third only after twice as long.
        tokio::time::advance(CONSUME_RETRY_INITIAL_DELAY).await;
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 2);

        tokio::time::advance(CONSUME_RETRY_INITIAL_DELAY).await;
        tokio::time::timeout(std::time::Duration::from_millis(0), &mut consume_fut)
            .await
            .unwrap_err();
        assert_eq!(attempts.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn stop_consume_job_interrupts_a_loop_waiting_to_retry() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let attempts = Arc::new(AtomicU32::new(0));
        let client = Arc::new(always_failing_client(attempts.clone()));

        let loop_client = client.clone();
        let loop_task =
            tokio::spawn(async move { loop_client.run_consume_loop(0, &mut |_| {}).await });

        // Let the first attempt fail and the loop start waiting to retry.
        while attempts.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        client.stop_consume_job();

        tokio::time::timeout(std::time::Duration::from_millis(100), loop_task)
            .await
            .expect("run_consume_loop did not return promptly after stop_consume_job()")
            .unwrap();
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stop_consume_job_interrupts_a_loop_parked_on_an_idle_stream() {
        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .returning(|_| Ok(futures::stream::pending().boxed()));

        let document_storage = MockStorage::new();

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));

        let client = Arc::new(ChangelogClient::new(
            mock_grpc,
            document_storage,
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        ));

        let loop_client = client.clone();
        let loop_task =
            tokio::spawn(async move { loop_client.run_consume_loop(0, &mut |_| {}).await });

        // Give the loop a chance to actually start and park on the
        // never-ending stream before stopping it.
        tokio::task::yield_now().await;

        client.stop_consume_job();

        tokio::time::timeout(std::time::Duration::from_secs(1), loop_task)
            .await
            .expect("run_consume_loop did not return promptly after stop_consume_job()")
            .unwrap();
    }

    #[tokio::test]
    async fn stop_consume_job_called_before_the_loop_starts_makes_it_return_immediately() {
        // No `expect_consume_since()`: the mock panics if it's called,
        // which is how this test proves the loop never opens a stream when
        // it's already been stopped.
        let mock_grpc = counting_grpc();
        let document_storage = MockStorage::new();
        let cursor_storage = MockCursorStorage::new();

        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        // The job the loop runs as, stopped before it starts.
        let generation = *client.job.borrow();
        client.stop_consume_job();

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.run_consume_loop(generation, &mut |_| {}),
        )
        .await
        .expect("run_consume_loop did not return promptly");
    }

    #[tokio::test]
    async fn start_consume_job_returns_as_soon_as_the_loop_is_spawned() {
        // The stream never yields anything and never closes, so if
        // `start_consume_job` awaited the loop inline instead of spawning
        // it onto its own task, this test would time out.
        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_consume_since()
            .returning(|_| Ok(futures::stream::pending().boxed()));

        let document_storage = MockStorage::new();

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));

        let client = Arc::new(ChangelogClient::new(
            mock_grpc,
            document_storage,
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        ));

        tokio::time::timeout(
            std::time::Duration::from_secs(1),
            client.clone().start_consume_job(Box::new(|_| {})),
        )
        .await
        .expect("start_consume_job did not return promptly")
        .unwrap();

        // Stop the background task the call above spawned, so it doesn't
        // keep running after the test ends.
        client.stop_consume_job();
    }

    /// A job stopped then started again before its task ever ran (as at a
    /// logout followed by a login) must not resume beside the new one: two
    /// tasks would apply the same events at once.
    #[tokio::test]
    async fn start_consume_job_right_after_a_stop_leaves_only_the_new_job_consuming() {
        use std::sync::atomic::{AtomicU32, Ordering};

        let streams_opened = Arc::new(AtomicU32::new(0));
        let mut mock_grpc = counting_grpc();
        let opened = streams_opened.clone();
        mock_grpc.expect_consume_since().returning(move |_| {
            opened.fetch_add(1, Ordering::SeqCst);
            Ok(futures::stream::pending().boxed())
        });

        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));

        let client = Arc::new(ChangelogClient::new(
            mock_grpc,
            MockStorage::new(),
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        ));

        // `#[tokio::test]`'s single-threaded runtime runs neither spawned
        // task until this test yields.
        client
            .clone()
            .start_consume_job(Box::new(|_| {}))
            .await
            .unwrap();
        client.stop_consume_job();
        client
            .clone()
            .start_consume_job(Box::new(|_| {}))
            .await
            .unwrap();

        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(streams_opened.load(Ordering::SeqCst), 1);

        client.stop_consume_job();
    }

    /// Consumes `change`, as the only event of a pass, against
    /// `attributes`.
    async fn consume_attribute_change(change: Change, attributes: MockAttributeStorage) {
        let event_id = event_id_at(1_700_000_000);
        let mut mock_grpc = counting_grpc();
        let proto = change_proto_event(event_id, Uuid::now_v7(), &change);
        mock_grpc
            .expect_consume_since()
            .returning(move |_| Ok(futures::stream::iter(vec![Ok(proto.clone())]).boxed()));
        // No `MockStorage` nor `expect_prepare()` expectations: an
        // attribute's events touch no document.
        let client = ChangelogClient::new(
            mock_grpc,
            MockStorage::new(),
            Arc::new(MockIndexer::new()),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(attributes),
            cursor_storage_consuming(event_id),
            reachable_server_state(),
            fake_secrets(),
        );

        let mut received = Vec::new();
        client
            .consume_once(&mut |event| received.push(event))
            .await
            .unwrap();

        assert_eq!(received.len(), 1, "{change:?}");
        assert_eq!(received[0].event_type(), change.event_type());
    }

    #[tokio::test]
    async fn consume_saves_the_users_own_attribute_an_attribute_defined_event_defines() {
        let mut attributes = MockAttributeStorage::new();
        attributes
            .expect_save_custom()
            .withf(|definition: &Definition| {
                *definition
                    == Definition::custom(
                        "warranty_end".to_string(),
                        AttributeType::Date,
                        "When the warranty ends".to_string(),
                    )
            })
            .times(1)
            .returning(|_| Ok(()));

        consume_attribute_change(
            Change::AttributeDefined {
                name: "warranty_end".to_string(),
                r#type: AttributeType::Date,
                description: "When the warranty ends".to_string(),
            },
            attributes,
        )
        .await;
    }

    #[tokio::test]
    async fn consume_deletes_the_users_own_attribute_an_attribute_removed_event_removes() {
        let mut attributes = MockAttributeStorage::new();
        attributes
            .expect_delete_custom()
            .withf(|name: &str| name == "warranty_end")
            .times(1)
            .returning(|_| Ok(()));

        consume_attribute_change(
            Change::AttributeRemoved {
                name: "warranty_end".to_string(),
            },
            attributes,
        )
        .await;
    }

    #[test]
    fn plan_compaction_leaves_attribute_events_alone() {
        let mut log = Log::new();
        let attribute = Uuid::now_v7();
        log.push(attribute, EventType::AttributeDefined);
        log.push(attribute, EventType::AttributeDefined);
        log.push(attribute, EventType::AttributeRemoved);

        let plan = plan_compaction(&log.0, &held(&[]));

        assert_eq!(plan, CompactionPlan::default());
    }

    /// Builds a log of consumed entries, in order, for `plan_compaction`.
    struct Log(Vec<LoggedEntry>);

    impl Log {
        fn new() -> Self {
            Self(Vec::new())
        }

        /// Appends an entry about `subject_id`, returning its id.
        fn push(&mut self, subject_id: Uuid, event_type: EventType) -> Uuid {
            self.push_entry(subject_id, event_type, false)
        }

        fn push_entry(&mut self, subject_id: Uuid, event_type: EventType, replay: bool) -> Uuid {
            // Strictly increasing, as the server's ids are.
            let id = Uuid::from_u128(1_000 + self.0.len() as u128);
            self.0.push(LoggedEntry {
                id,
                subject_id,
                event_type,
                replay,
            });
            id
        }
    }

    fn held(documents: &[Uuid]) -> HashSet<Uuid> {
        documents.iter().copied().collect()
    }

    #[test]
    fn plan_compaction_prunes_everything_about_a_deleted_document_but_its_deletion() {
        let mut log = Log::new();
        let document = Uuid::now_v7();
        let upload = log.push(document, EventType::DocumentUploaded);
        let rename = log.push(document, EventType::DocumentRenamed);
        let mov = log.push(document, EventType::DocumentMoved);
        log.push(document, EventType::DocumentDeleted);

        let plan = plan_compaction(&log.0, &held(&[]));

        assert_eq!(
            plan,
            CompactionPlan {
                deletions: Vec::new(),
                prunable: vec![upload, rename, mov],
            }
        );
    }

    /// A document in the bin is still held: none of its bin moves is
    /// pruned, and nothing publishes a deletion for it, until it's deleted
    /// for good. Then they go with the rest of its entries.
    #[test]
    fn plan_compaction_prunes_a_documents_bin_moves_only_once_it_is_deleted() {
        let mut log = Log::new();
        let trashed = Uuid::now_v7();
        log.push(trashed, EventType::DocumentUploaded);
        log.push(trashed, EventType::DocumentTrashed);
        log.push(trashed, EventType::DocumentRestored);
        log.push(trashed, EventType::DocumentTrashed);
        let deleted = Uuid::now_v7();
        let upload = log.push(deleted, EventType::DocumentUploaded);
        let trash = log.push(deleted, EventType::DocumentTrashed);
        log.push(deleted, EventType::DocumentDeleted);
        log.push(Uuid::nil(), EventType::BinRetentionChanged);

        let plan = plan_compaction(&log.0, &held(&[trashed]));

        assert_eq!(
            plan,
            CompactionPlan {
                deletions: Vec::new(),
                prunable: vec![upload, trash],
            }
        );
    }

    #[test]
    fn plan_compaction_keeps_only_the_last_deletion_of_a_document_deleted_twice() {
        let mut log = Log::new();
        let document = Uuid::now_v7();
        let upload = log.push(document, EventType::DocumentUploaded);
        let first = log.push(document, EventType::DocumentDeleted);
        log.push(document, EventType::DocumentDeleted);

        let plan = plan_compaction(&log.0, &held(&[]));

        assert_eq!(plan.prunable, vec![upload, first]);
    }

    #[test]
    fn plan_compaction_prunes_a_held_documents_superseded_renames_and_attribute_updates() {
        let mut log = Log::new();
        let document = Uuid::now_v7();
        log.push(document, EventType::DocumentUploaded);
        let first_rename = log.push(document, EventType::DocumentRenamed);
        let first_attributes = log.push(document, EventType::DocumentAttributesUpdated);
        log.push(document, EventType::DocumentRenamed);
        log.push(document, EventType::DocumentAttributesUpdated);

        let plan = plan_compaction(&log.0, &held(&[document]));

        assert_eq!(
            plan,
            CompactionPlan {
                deletions: Vec::new(),
                prunable: vec![first_rename, first_attributes],
            }
        );
    }

    #[test]
    fn plan_compaction_keeps_a_held_documents_upload_and_last_change_of_each_kind() {
        let mut log = Log::new();
        let document = Uuid::now_v7();
        log.push(document, EventType::DocumentUploaded);
        log.push(document, EventType::DocumentRenamed);
        log.push(document, EventType::DocumentMoved);
        log.push(document, EventType::DocumentAttributesUpdated);

        assert_eq!(
            plan_compaction(&log.0, &held(&[document])),
            CompactionPlan::default()
        );
    }

    #[test]
    fn plan_compaction_prunes_a_superseded_move_only_with_no_folder_deleted_in_between() {
        let mut log = Log::new();
        let document = Uuid::now_v7();
        log.push(document, EventType::DocumentUploaded);
        let superseded = log.push(document, EventType::DocumentMoved);
        // A device behind that skipped the next move would have the
        // document elsewhere when this folder's deletion takes its contents.
        let kept = log.push(document, EventType::DocumentMoved);
        log.push(Uuid::now_v7(), EventType::FolderDeleted);
        log.push(document, EventType::DocumentMoved);

        let plan = plan_compaction(&log.0, &held(&[document]));

        assert_eq!(plan.prunable, vec![superseded]);
        assert!(!plan.prunable.contains(&kept));
    }

    #[test]
    fn plan_compaction_publishes_a_deletion_first_for_a_document_gone_without_one() {
        let mut log = Log::new();
        // Skipped as a duplicate upload, or deleted with its folder.
        let skipped = Uuid::now_v7();
        log.push(skipped, EventType::DocumentUploaded);
        log.push(skipped, EventType::DocumentRenamed);
        log.push(skipped, EventType::DocumentRenamed);
        let later = Uuid::now_v7();
        log.push(later, EventType::DocumentUploaded);

        let plan = plan_compaction(&log.0, &held(&[]));

        assert_eq!(
            plan,
            CompactionPlan {
                deletions: vec![skipped, later],
                prunable: Vec::new(),
            }
        );
    }

    #[test]
    fn plan_compaction_prunes_replays_and_leaves_folders_and_installations_alone() {
        let mut log = Log::new();
        let folder = Uuid::now_v7();
        let installation = Uuid::now_v7();
        log.push(folder, EventType::FolderCreated);
        log.push(folder, EventType::FolderRenamed);
        log.push(folder, EventType::FolderRenamed);
        log.push(installation, EventType::ScriptInstalled);
        log.push(installation, EventType::InstallationCredentialsUpdated);
        log.push(installation, EventType::InstallationCredentialsUpdated);
        log.push(installation, EventType::ScriptUninstalled);
        let replay = log.push_entry(folder, EventType::FolderRenamed, true);

        let plan = plan_compaction(&log.0, &held(&[]));

        assert_eq!(
            plan,
            CompactionPlan {
                deletions: Vec::new(),
                prunable: vec![replay],
            }
        );
    }

    #[test]
    fn plan_compaction_ignores_a_replay_when_finding_a_documents_last_entry() {
        let mut log = Log::new();
        let document = Uuid::now_v7();
        log.push(document, EventType::DocumentUploaded);
        log.push(document, EventType::DocumentDeleted);
        // The server serving the upload again: skipped, so the document stays
        // deleted.
        let replay = log.push_entry(document, EventType::DocumentUploaded, true);

        let plan = plan_compaction(&log.0, &held(&[]));

        assert_eq!(plan.deletions, Vec::<Uuid>::new());
        assert_eq!(plan.prunable.len(), 2);
        assert!(plan.prunable.contains(&replay));
    }

    /// A client compacting `entries`, holding the documents `cached`.
    fn compacting_client(
        entries: Vec<LoggedEntry>,
        cached: Vec<Uuid>,
        grpc: MockFydeClient,
        mut cursor_storage: MockCursorStorage,
    ) -> ChangelogClient<MockStorage, MockScriptStorage, MockStateStorage, MockCursorStorage> {
        cursor_storage
            .expect_list_entries()
            .times(1)
            .return_once(move || Ok(entries));
        let mut document_storage = MockStorage::new();
        document_storage
            .expect_get_metadatas()
            .returning(move |ids| {
                Ok(ids
                    .iter()
                    .filter(|id| cached.contains(id))
                    .map(|id| FakeMetadata::new().with_id(*id).build())
                    .collect())
            });
        ChangelogClient::new(
            grpc,
            document_storage,
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        )
    }

    #[tokio::test]
    async fn compact_prunes_dead_entries_on_the_server_then_forgets_them() {
        let mut log = Log::new();
        let deleted = Uuid::now_v7();
        let upload = log.push(deleted, EventType::DocumentUploaded);
        log.push(deleted, EventType::DocumentDeleted);
        let kept = Uuid::now_v7();
        log.push(kept, EventType::DocumentUploaded);

        let mut sequence = mockall::Sequence::new();
        let mut grpc = counting_grpc();
        grpc.expect_prune_entries()
            .with(mockall::predicate::eq(vec![upload]))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| {
                Ok(Pruned {
                    count: 1,
                    released_bytes: 512,
                })
            });
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_delete_entries()
            .withf(move |ids| ids == [upload])
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        let client = compacting_client(log.0, vec![kept], grpc, cursor_storage);

        let compaction = client.compact().await.unwrap();

        assert_eq!(
            compaction,
            Compaction {
                deletions_published: 0,
                pruned: 1,
                released_bytes: 512,
            }
        );
    }

    #[tokio::test]
    async fn compact_publishes_a_deletion_for_a_document_gone_without_one_and_prunes_nothing_else()
    {
        let mut log = Log::new();
        let skipped = Uuid::now_v7();
        log.push(skipped, EventType::DocumentUploaded);

        let mut grpc = counting_grpc();
        grpc.expect_record_event()
            .withf(move |encrypted_content| {
                let (_, subject_id, change) = futures::executor::block_on(crypto::decrypt_event(
                    &*fake_secrets(),
                    encrypted_content,
                ))
                .unwrap();
                subject_id == skipped && change == Change::DocumentDeleted
            })
            .times(1)
            .returning(|_| Ok(Uuid::now_v7()));
        // No `expect_prune_entries()`: nothing is dead yet.
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_session_id()
            .returning(|| Ok(Some(Uuid::now_v7())));
        cursor_storage.expect_last_sent_seq().returning(|| Ok(0));
        cursor_storage
            .expect_save_last_sent_seq()
            .returning(|_| Ok(()));
        let client = compacting_client(log.0, Vec::new(), grpc, cursor_storage);

        let compaction = client.compact().await.unwrap();

        assert_eq!(compaction.deletions_published, 1);
        assert_eq!(compaction.pruned, 0);
    }

    #[tokio::test]
    async fn compact_prunes_in_batches_the_server_accepts() {
        let mut log = Log::new();
        for _ in 0..PRUNE_BATCH + 1 {
            log.push_entry(Uuid::now_v7(), EventType::FolderRenamed, true);
        }

        let batches = Arc::new(Mutex::new(Vec::new()));
        let recording = batches.clone();
        let mut grpc = counting_grpc();
        grpc.expect_prune_entries().times(2).returning(move |ids| {
            recording.lock().unwrap().push(ids.len());
            Ok(Pruned {
                count: ids.len() as u64,
                released_bytes: 0,
            })
        });
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_delete_entries()
            .times(2)
            .returning(|_| Ok(()));
        let client = compacting_client(log.0, Vec::new(), grpc, cursor_storage);

        let compaction = client.compact().await.unwrap();

        assert_eq!(*batches.lock().unwrap(), vec![PRUNE_BATCH, 1]);
        assert_eq!(compaction.pruned, PRUNE_BATCH as u64 + 1);
    }

    #[tokio::test]
    async fn compact_forgets_nothing_when_the_server_fails_to_prune() {
        let mut log = Log::new();
        log.push_entry(Uuid::now_v7(), EventType::FolderRenamed, true);

        let mut grpc = counting_grpc();
        grpc.expect_prune_entries()
            .times(1)
            .returning(|_| Err(ErrorKind::InvalidResponse("down".into()).into()));
        // No `expect_delete_entries()`: the entries stay to prune next time.
        let client = compacting_client(log.0, Vec::new(), grpc, MockCursorStorage::new());

        let err = client.compact().await.unwrap_err();

        assert!(err.has_context(), "missing context: {err}");
    }

    /// A client sending through `grpc`, with `cursor_storage` holding the
    /// last seq it sent.
    fn sending_client(
        grpc: MockFydeClient,
        cursor_storage: MockCursorStorage,
    ) -> ChangelogClient<MockStorage, MockScriptStorage, MockStateStorage, MockCursorStorage> {
        ChangelogClient::new(
            grpc,
            MockStorage::new(),
            idle_indexer(),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        )
    }

    #[tokio::test]
    async fn send_encrypts_the_event_with_this_sessions_id_and_next_seq() {
        let document_id = Uuid::now_v7();
        let session_id = Uuid::now_v7();
        let metadata = FakeMetadata::new().build();

        let mut sequence = mockall::Sequence::new();
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_session_id()
            .times(1)
            .returning(move || Ok(Some(session_id)));
        cursor_storage
            .expect_last_sent_seq()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|| Ok(4));
        // Saved before the event is sent, so its seq is never handed out
        // again.
        cursor_storage
            .expect_save_last_sent_seq()
            .with(mockall::predicate::eq(5))
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));
        let mut mock_grpc = counting_grpc();
        let expected_metadata = metadata.clone();
        mock_grpc
            .expect_record_event()
            .withf(move |encrypted_content| {
                let decrypted = futures::executor::block_on(crypto::decrypt_event(
                    &*fake_secrets(),
                    encrypted_content,
                ))
                .unwrap();
                decrypted
                    == (
                        Stamp { session_id, seq: 5 },
                        document_id,
                        Change::DocumentUploaded {
                            content: b"body".to_vec(),
                            metadata: expected_metadata.clone(),
                        },
                    )
            })
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(Uuid::now_v7()));

        sending_client(mock_grpc, cursor_storage)
            .send(
                document_id,
                &Change::DocumentUploaded {
                    content: b"body".to_vec(),
                    metadata,
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn send_starts_at_seq_one_in_a_session_that_never_sent() {
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_session_id()
            .returning(|| Ok(Some(Uuid::now_v7())));
        cursor_storage.expect_last_sent_seq().returning(|| Ok(0));
        cursor_storage
            .expect_save_last_sent_seq()
            .with(mockall::predicate::eq(1))
            .times(1)
            .returning(|_| Ok(()));
        let mut mock_grpc = counting_grpc();
        mock_grpc
            .expect_record_event()
            .withf(|encrypted_content| {
                let (stamp, _, _) = futures::executor::block_on(crypto::decrypt_event(
                    &*fake_secrets(),
                    encrypted_content,
                ))
                .unwrap();
                stamp.seq == 1
            })
            .times(1)
            .returning(|_| Ok(Uuid::now_v7()));

        sending_client(mock_grpc, cursor_storage)
            .send(Uuid::now_v7(), &Change::DocumentDeleted)
            .await
            .unwrap();
    }

    /// A send that fails after the seq was saved leaves it as a gap: the
    /// next event gets the following one, never the same.
    #[tokio::test]
    async fn send_never_hands_out_a_seq_again_after_a_failed_send() {
        let last_sent = Arc::new(Mutex::new(1_u64));
        let mut cursor_storage = MockCursorStorage::new();
        let reading = last_sent.clone();
        cursor_storage
            .expect_session_id()
            .returning(|| Ok(Some(Uuid::now_v7())));
        cursor_storage
            .expect_last_sent_seq()
            .returning(move || Ok(*reading.lock().unwrap()));
        let saving = last_sent.clone();
        cursor_storage
            .expect_save_last_sent_seq()
            .returning(move |seq| {
                *saving.lock().unwrap() = seq;
                Ok(())
            });
        let mut attempts = 0;
        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_record_event().returning(move |_| {
            attempts += 1;
            if attempts == 1 {
                Err(ErrorKind::InvalidResponse("down".into()).into())
            } else {
                Ok(Uuid::now_v7())
            }
        });
        let client = sending_client(mock_grpc, cursor_storage);

        assert!(client.send(Uuid::now_v7(), &renaming()).await.is_err());
        client.send(Uuid::now_v7(), &renaming()).await.unwrap();

        assert_eq!(*last_sent.lock().unwrap(), 3);
    }

    /// A signed-out device has no session id to stamp events with: nothing
    /// is sent and no seq is used up.
    #[tokio::test]
    async fn send_refuses_to_publish_without_a_saved_session_id() {
        // No `expect_record_event()` nor `expect_save_last_sent_seq()`.
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage.expect_session_id().returning(|| Ok(None));
        let client = sending_client(counting_grpc(), cursor_storage);

        let err = client
            .send(Uuid::now_v7(), &Change::DocumentDeleted)
            .await
            .unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::NotSignedIn);
    }

    #[tokio::test]
    async fn send_refuses_an_event_larger_than_the_server_accepts() {
        // No `expect_record_event()` nor `expect_save_last_sent_seq()`: the
        // mocks panic if it reaches the transport layer, or uses up a seq.
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_session_id()
            .returning(|| Ok(Some(Uuid::now_v7())));
        cursor_storage.expect_last_sent_seq().returning(|| Ok(0));
        let client = sending_client(counting_grpc(), cursor_storage);

        let err = client
            .send(
                Uuid::now_v7(),
                &Change::DocumentUploaded {
                    content: vec![0; super::super::MAX_EVENT_BYTES],
                    metadata: FakeMetadata::new().build(),
                },
            )
            .await
            .unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::DocumentTooLarge);
    }

    /// A client streaming `events` from the beginning (nil cursor) to
    /// `indexer`, with no duplicate of an upload cached and every document
    /// a change is about cached, which must not apply (nor skip) any of
    /// them.
    fn client_applying_nothing(
        events: Vec<ProtoChangelogEvent>,
        indexer: MockIndexer,
    ) -> ChangelogClient<MockStorage, MockScriptStorage, MockStateStorage, MockCursorStorage> {
        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(events.clone().into_iter().map(Ok)).boxed())
        });
        let mut document_storage = MockStorage::new();
        document_storage
            .expect_find_document_by_checksum()
            .returning(|_| Ok(None));
        document_storage
            .expect_get_metadata()
            .returning(|id| Ok(Some(FakeMetadata::new().with_id(id).build())));

        // No `mark_applied`/`save_cursor`: the mock panics if the event is
        // recorded as applied or the cursor moves past it.
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage.expect_last_seq().returning(|_| Ok(None));

        ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        )
    }

    #[tokio::test]
    async fn consume_prepares_the_indexing_model_once_per_pass_before_the_first_document() {
        let (first_id, second_id) = (Uuid::now_v7(), Uuid::now_v7());
        let first = change_proto_event(first_id, Uuid::now_v7(), &renaming());
        let second = proto_event(second_id, Uuid::now_v7());

        let mut sequence = mockall::Sequence::new();
        let mut indexer = MockIndexer::new();
        indexer
            .expect_prepare()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|| Ok(()));
        indexer
            .expect_update_metadata()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_, _| Ok(()));
        indexer
            .expect_save_document()
            .times(1)
            .in_sequence(&mut sequence)
            .returning(|_| Ok(()));

        let mut mock_grpc = counting_grpc();
        mock_grpc.expect_consume_since().returning(move |_| {
            Ok(futures::stream::iter(vec![Ok(first.clone()), Ok(second.clone())]).boxed())
        });
        let mut document_storage = MockStorage::new();
        document_storage
            .expect_find_document_by_checksum()
            .returning(|_| Ok(None));
        document_storage
            .expect_get_metadata()
            .returning(|id| Ok(Some(FakeMetadata::new().with_id(id).build())));
        let mut cursor_storage = MockCursorStorage::new();
        cursor_storage
            .expect_get_cursor()
            .returning(|| Ok(Uuid::nil()));
        cursor_storage.expect_last_seq().returning(|_| Ok(None));
        cursor_storage
            .expect_mark_applied()
            .times(2)
            .returning(|_, _, _| Ok(()));
        cursor_storage
            .expect_save_cursor()
            .times(2)
            .returning(|_| Ok(()));
        let client = ChangelogClient::new(
            mock_grpc,
            document_storage,
            Arc::new(indexer),
            MockScriptStorage::new(),
            MockStateStorage::new(),
            Arc::new(MockApplier::new()),
            Arc::new(MockAttributeStorage::new()),
            cursor_storage,
            reachable_server_state(),
            fake_secrets(),
        );

        client.consume_once(&mut |_| {}).await.unwrap();
    }

    #[tokio::test]
    async fn consume_applies_no_document_until_the_indexing_model_is_available() {
        let event_id = Uuid::now_v7();
        // No `save_document`: the mock panics if the document is cached
        // without its embeddings.
        let mut indexer = MockIndexer::new();
        indexer
            .expect_prepare()
            .times(1)
            .returning(|| Err(ErrorKind::ModelDownloadStatus(503).into()));
        let client = client_applying_nothing(vec![proto_event(event_id, Uuid::now_v7())], indexer);

        let mut called_back = false;
        let err = client
            .consume_once(&mut |_| called_back = true)
            .await
            .unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::ModelDownloadFailed);
        assert!(err.to_string().contains(&event_id.to_string()), "{err}");
        assert!(!called_back);
    }

    #[tokio::test]
    async fn consume_leaves_the_cursor_before_a_document_that_fails_to_index() {
        let event_id = Uuid::now_v7();
        let mut indexer = ready_indexer();
        indexer
            .expect_save_document()
            .times(1)
            .returning(|_| Err(ErrorKind::InvalidModel("boom".to_string()).into()));
        let client = client_applying_nothing(vec![proto_event(event_id, Uuid::now_v7())], indexer);

        let mut called_back = false;
        let err = client
            .consume_once(&mut |_| called_back = true)
            .await
            .unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::ModelLoadFailed);
        assert!(
            err.to_string()
                .contains(&format!("failed to apply changelog event {event_id}")),
            "{err}"
        );
        assert!(!called_back);
    }

    #[tokio::test]
    async fn consume_leaves_the_cursor_before_a_metadata_update_that_fails_to_index() {
        let mut indexer = ready_indexer();
        indexer
            .expect_update_metadata()
            .times(1)
            .returning(|_, _| Err(ErrorKind::InvalidModel("boom".to_string()).into()));
        let client = client_applying_nothing(
            vec![change_proto_event(
                Uuid::now_v7(),
                Uuid::now_v7(),
                &renaming(),
            )],
            indexer,
        );

        let err = client.consume_once(&mut |_| {}).await.unwrap_err();

        assert_eq!(err.code(), crate::ErrorCode::ModelLoadFailed);
    }

    /// Runs `consume_once` on `client` `passes` times, each expected to
    /// fail, returning the error lines logged meanwhile.
    async fn failing_passes_logs(
        client: &ChangelogClient<
            MockStorage,
            MockScriptStorage,
            MockStateStorage,
            MockCursorStorage,
        >,
        passes: u32,
    ) -> Vec<String> {
        use tracing_subscriber::prelude::*;

        let lines = Arc::new(Mutex::new(Vec::new()));
        let sink = lines.clone();
        let layer = crate::tools::log::CallbackLayer {
            callback: Arc::new(move |level, line| {
                if level == crate::LogLevel::Error {
                    sink.lock().unwrap().push(line);
                }
            }),
        };
        let _guard = tracing::subscriber::set_default(tracing_subscriber::registry().with(layer));
        for _ in 0..passes {
            client.consume_once(&mut |_| {}).await.unwrap_err();
        }

        lines.lock().unwrap().clone()
    }

    #[tokio::test]
    async fn consume_reports_an_event_failing_pass_after_pass_as_blocking_sync() {
        let event_id = Uuid::now_v7();
        let mut indexer = ready_indexer();
        indexer
            .expect_save_document()
            .returning(|_| Err(ErrorKind::InvalidModel("boom".to_string()).into()));
        let client = client_applying_nothing(vec![proto_event(event_id, Uuid::now_v7())], indexer);

        let logs = failing_passes_logs(&client, POISON_PILL_PASSES - 1).await;
        assert_eq!(logs, Vec::<String>::new());

        let logs = failing_passes_logs(&client, 2).await;
        assert_eq!(logs.len(), 2, "{logs:?}");
        assert!(
            logs.iter()
                .all(|line| line.contains(&event_id.to_string()) && line.contains("blocking sync")),
            "{logs:?}"
        );
    }

    #[tokio::test]
    async fn consume_counts_failing_passes_afresh_for_another_event() {
        let (first_id, second_id) = (Uuid::now_v7(), Uuid::now_v7());
        let mut indexer = ready_indexer();
        indexer
            .expect_save_document()
            .returning(|_| Err(ErrorKind::InvalidModel("boom".to_string()).into()));
        let first = client_applying_nothing(vec![proto_event(first_id, Uuid::now_v7())], indexer);
        let logs = failing_passes_logs(&first, POISON_PILL_PASSES - 1).await;
        assert_eq!(logs, Vec::<String>::new());

        // The same client state, now failing on another event.
        let mut indexer = ready_indexer();
        indexer
            .expect_save_document()
            .returning(|_| Err(ErrorKind::InvalidModel("boom".to_string()).into()));
        let second = client_applying_nothing(vec![proto_event(second_id, Uuid::now_v7())], indexer);
        *second.failure_streak.lock().unwrap() = first.failure_streak.lock().unwrap().clone();
        let logs = failing_passes_logs(&second, 1).await;

        assert_eq!(logs, Vec::<String>::new());
        assert_eq!(
            *second.failure_streak.lock().unwrap(),
            Some((second_id.to_string(), 1))
        );
    }

    #[tokio::test]
    async fn consume_forgets_an_events_failing_passes_once_it_applies() {
        let event_id = Uuid::now_v7();
        let client = client_streaming(vec![proto_event(event_id, Uuid::now_v7())]);
        *client.failure_streak.lock().unwrap() =
            Some((event_id.to_string(), POISON_PILL_PASSES - 1));

        client.consume_once(&mut |_| {}).await.unwrap();

        assert_eq!(*client.failure_streak.lock().unwrap(), None);
    }

    #[tokio::test]
    async fn consume_does_not_count_an_unavailable_model_against_the_event() {
        let mut indexer = MockIndexer::new();
        indexer
            .expect_prepare()
            .returning(|| Err(ErrorKind::ModelDownloadStatus(503).into()));
        let client =
            client_applying_nothing(vec![proto_event(Uuid::now_v7(), Uuid::now_v7())], indexer);

        let logs = failing_passes_logs(&client, POISON_PILL_PASSES + 1).await;

        assert_eq!(logs, Vec::<String>::new());
        assert_eq!(*client.failure_streak.lock().unwrap(), None);
    }
}
