#![forbid(unsafe_code)]
mod token_tree;

mod archive_friends;
mod attachments;
mod audio_io;
mod cabals;
mod co_writer;
mod connected_collections;
mod connected_imports;
mod context_attachments;
mod document_bindings;
mod document_watcher;
mod export_original;
mod external_import;
mod hf_download;
mod import_batch;
mod import_jobs;
mod inference;
mod material_commands;
mod material_context;
mod material_media;
mod material_references;
mod materials;
mod microphone_capture;
mod model_catalog;
mod model_download;
mod peer_compute;
mod peer_media;
mod preferences;
mod private_sidecar;
mod reference_diagnostics;
mod server_weave;
mod shader_preview;
mod signal;
mod speech_input;
mod terminal;
mod terminal_media;
mod terminal_receipts;
mod workspace_chat;
pub use workspace_chat::{
    WorkspaceChatExecutor, WorkspaceChatFuture, WorkspaceChatOutput, WorkspaceChatRequest,
    WorkspaceChatRoute, WorkspaceChatService,
};
mod workspace_copy;
mod workspace_output;
mod workspace_owner;
mod workspace_preview;
mod workspace_references;
mod workspace_roots;
mod workspace_source_import;
mod workspace_template;

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, Metadata};
use std::io::Read as _;
use std::marker::PhantomData;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime};

use loom_backend_llama::{
    ContinuationCase, ContinuationContextBinding, DownloadCancellation, DownloadControl,
    DownloadError, ExactContinuationRequest, ExactContinuationResult, GgufDownloadRequest,
    GgufHeaderStatus, JoinedLlamaGeneration, JoinedLlamaRuntime, LlamaBackend, LlamaBackendError,
    LlamaGenerationControl, LlamaGenerationHandle, LocalModelProfile, MAX_MODEL_DOWNLOAD_BYTES,
    ModelDiscoveryOptions, ModelRelease, NativeHostRuntime, ProcessExitJoinedLlamaRuntime,
    SamplerKind, SamplingConfig, Sha256Digest, VerifiedModelDescriptor,
    continuation_context_binding, discover_gguf_models, model_environment_from_verified,
    validate_candidate_receipt_binding, validate_gguf_download_request,
};
use loom_document::{DocumentContent, MergeError, MergeOutcome, three_way_merge};
use loom_host::{
    ActiveGenerationRoute, AgencyGate, BranchCancellation, DEFAULT_MAX_ACTIVE_GENERATION_BRANCHES,
    GenerationFamilyIdentity, GenerationOperationPhase, GenerationOperationSnapshot,
    GenerationRegistry, GenerationRegistryError, GenerationSupervisor, GenerationTerminalClass,
    GenerationTerminalRecord,
};
use loom_store::{
    BranchPageCursor, DocumentFileAuthority, DocumentReconciliationSnapshot,
    ExternalReconciliationOutcome, ExternalReconciliationRequest, IdempotentSaveOutcome,
    LoadedDocument, MAX_BRANCH_BODY_BYTES, ProjectStore, StoredBranchBody, StoredBranchPage,
    StoredBranchRecord, StoredBranchStatus, StoredBranchSummary, StoredGenerationProgressText,
    TerminalCandidateInput, TerminalEvidenceInput, TerminalGenerationInput, TransientDraft,
    VisibleProjectionState,
};
#[cfg(test)]
use loom_types::BuildWriterProfileId;
use loom_types::{
    ArtifactId, AuthorityPolicy, BlobId, BranchId, BuildModelPolicy, BuildModelPolicyIdentity,
    ByteRange, CancelGenerationCommand, CandidateId, CommandId, CommandReceipt, ContextRecipe,
    DocumentId, DocumentKind, GenerationEventKind, GenerationRunId, GenerationStart,
    GenerationTerminalStatus, LoomEvent, ModelEnvironment, ModelRole, ProjectId, PromptMode,
    PromptRecipe, RevisionId, SelectionDecision, derive_weave_case_ids, now_unix_ms,
};
use same_file::Handle as FileIdentityHandle;
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tauri::plugin::{Builder as PluginBuilder, TauriPlugin};
use tauri::{AppHandle, Emitter, Manager, RunEvent, Runtime, State, WindowEvent};
use tauri_plugin_dialog::DialogExt;

use crate::attachments::{
    AttachmentStoreError, LoadedImageAsset, StoredImageAsset, is_canonical_image_asset_file_name,
    store_image_asset,
};
use crate::audio_io::{audio_record_start, audio_record_stop, audio_synthesize};
use crate::cabals::{
    cabal_context_publish, cabal_context_review, cabal_edit, cabal_join, cabal_network_get,
    cabal_network_set, cabal_open, cabal_recover, cabal_revoke, cabal_share, cabal_snapshot,
    cabal_transfer_owner, cabal_workspace, compute_grant, compute_host_snapshot,
    compute_job_cancel, compute_job_check, compute_job_get, compute_job_prepare,
    compute_job_submit, compute_jobs, compute_peer_offers, compute_revoke,
};
use crate::co_writer::{
    CoWriterError, CoWriterSummary, apply_to_document as apply_co_writer,
    delete as delete_co_writer, list as list_co_writers, save_from_document as save_co_writer,
};
#[cfg(test)]
use crate::context_attachments::import_path as import_context_attachment_path;
use crate::context_attachments::{
    ContextAttachmentError, DocumentContextSnapshot, add_document_context_snapshot,
    document_context_snapshot, read_context_media, remove_document_context_snapshot,
    resolve_for_generation_with_budget, set_document_context_snapshot,
};
use crate::document_watcher::DocumentFilesystemWatcher;
use crate::external_import::document_import_external;
use crate::model_catalog::{ModelCatalogSnapshot, catalog_model_identity, embedded_model_catalog};
use crate::model_download::{
    ModelDownloadRegistry, ModelDownloadRegistryError, ModelDownloadSnapshot, ModelDownloadSpec,
    ModelLibraryError, ReservationOutcome, model_target_path,
};
use crate::shader_preview::shader_preview;
use crate::signal::signal_request;
use crate::speech_input::{
    SpeechInputError, SpeechInputService, SpeechInputSnapshot, SpeechInputTarget,
    SpeechRecordingSnapshot,
};
use crate::terminal::{
    terminal_cancel, terminal_list, terminal_recover, terminal_run, terminal_run_peer,
    workspace_pane_cancel, workspace_pane_list, workspace_pane_run,
};
use crate::workspace_template::{workspace_template_enable, workspace_template_get};
use speech_native_host::SpeechHostStatus;

const INITIAL_DOCUMENT: &str = "Untitled.md";
const DEFAULT_PROJECT_DIRECTORY: &str = "writing";
const MAX_UNTITLED_DOCUMENT_CANDIDATES: u32 = 10_000;
const PROJECT_CLOSE_GENERATION_WAIT: Duration = Duration::from_secs(3);
const MAX_MODEL_DOWNLOAD_URL_BYTES: usize = 16 * 1024;
const POLICY_MODEL_HASH_BUFFER_BYTES: usize = 1024 * 1024;
const MAX_TRACKED_GENERATION_WORKERS: usize = DEFAULT_MAX_ACTIVE_GENERATION_BRANCHES;
const COMPLETION_SNAPSHOT_BRANCH_LIMIT: usize = 24;
const COMPLETION_SNAPSHOT_CAPTURE_ATTEMPTS: usize = 3;
pub const ARCHIVE_FRIENDS_MENU_ID: &str = "loom.help.archive-friends";
pub const APPLICATION_QUIT_MENU_ID: &str = "loom.application.quit";
pub const FILE_NEW_DOCUMENT_MENU_ID: &str = "loom.file.new-document";
pub const FILE_OPEN_PROJECT_MENU_ID: &str = "loom.file.open-project";
pub const FILE_SAVE_MENU_ID: &str = "loom.file.save";
pub const FILE_EXPORT_COPY_MENU_ID: &str = "loom.file.export-copy";
pub const FILE_COMMAND_EVENT: &str = "loom://file-command";
pub const REVERSE_COMPLETION_MENU_ID: &str = "loom.edit.reverse-completion";
pub const REVERSE_COMPLETION_EVENT: &str = "loom://reverse-completion";
const LOOM_ASSET_SCHEME: &str = "loom-asset";
const LOOM_ASSET_TOKEN_VERSION: &str = "v3";
const LOOM_CONTEXT_MEDIA_TOKEN_VERSION: &str = "v2";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum FileMenuCommand {
    NewDocument,
    OpenProject,
    Save,
    ExportCopy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
struct FileMenuCommandEvent {
    command: FileMenuCommand,
}

fn file_menu_command(menu_id: &str) -> Option<FileMenuCommand> {
    match menu_id {
        FILE_NEW_DOCUMENT_MENU_ID => Some(FileMenuCommand::NewDocument),
        FILE_OPEN_PROJECT_MENU_ID => Some(FileMenuCommand::OpenProject),
        FILE_SAVE_MENU_ID => Some(FileMenuCommand::Save),
        FILE_EXPORT_COPY_MENU_ID => Some(FileMenuCommand::ExportCopy),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ApplicationPhase {
    #[default]
    Running,
    Closing,
    ExitAuthorized,
}

struct ApplicationCloseAttempt<'a> {
    state: &'a PluginState,
    phase: MutexGuard<'a, ApplicationPhase>,
    authorized: bool,
}

#[derive(Debug)]
struct ApplicationShutdownProof {
    native_runtime: ApplicationNativeShutdown,
    desktop_workers: DesktopWorkersJoined,
}

#[derive(Debug)]
enum ApplicationNativeShutdown {
    Graceful(JoinedLlamaRuntime),
    ProcessExit(ProcessExitJoinedLlamaRuntime),
}

#[derive(Debug)]
struct ReadyToExit {
    proof: ApplicationShutdownProof,
}

#[derive(Debug)]
struct WorkerRegistryIdentity;

#[derive(Debug)]
struct DesktopWorkersJoined {
    model_loads: ModelLoadsDrained,
    generation_workers: GenerationWorkersJoined,
    download_workers: DownloadWorkersJoined,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum SessionPhase {
    #[default]
    Closed,
    Choosing,
    Open,
}

#[derive(Debug, Default)]
struct Session {
    phase: SessionPhase,
    document_filesystem_watcher: Option<DocumentFilesystemWatcher>,
    store: Option<ProjectStore>,
    workspace: Option<workspace_owner::Owner>,
    active_session_id: Option<CommandId>,
    agency: AgencyGate,
    last_close: Option<ProjectCloseReceipt>,
}

const AUTOMATIC_FAMILY_BURST_LIMIT: u8 = 2;
const AUTOMATIC_BUDGET_WINDOW: Duration = Duration::from_secs(5);
const MAX_TRACKED_AUTOMATIC_SCOPES: usize = 16_384;

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct AutomaticBudgetScope {
    project: ProjectId,
    session: CommandId,
    document: DocumentId,
    source_revision: RevisionId,
}

#[derive(Debug, Default)]
struct AutomaticBudgetLedger {
    active_session: Option<(ProjectId, CommandId)>,
    families_by_scope: BTreeMap<AutomaticBudgetScope, AutomaticBudgetWindow>,
}

#[derive(Debug)]
struct AutomaticBudgetWindow {
    started: Instant,
    spent: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AutomaticBudgetError {
    Capacity,
    Exhausted,
    Poisoned,
}

#[derive(Debug, Default)]
struct AutomaticBudgetAuthority {
    ledger: Mutex<AutomaticBudgetLedger>,
}

#[derive(Debug)]
struct AutomaticBudgetReservation<'authority> {
    authority: &'authority AutomaticBudgetAuthority,
    scope: AutomaticBudgetScope,
    window_started: Instant,
    committed: bool,
}

impl AutomaticBudgetAuthority {
    #[cfg(test)]
    fn reserve(
        &self,
        writer: &AutomaticSuggestionAuthority,
        scope: AutomaticBudgetScope,
    ) -> Result<AutomaticBudgetReservation<'_>, AutomaticBudgetError> {
        self.reserve_at(writer, scope, Instant::now())
    }

    #[cfg(test)]
    fn reserve_at(
        &self,
        _writer: &AutomaticSuggestionAuthority,
        scope: AutomaticBudgetScope,
        now: Instant,
    ) -> Result<AutomaticBudgetReservation<'_>, AutomaticBudgetError> {
        self.reserve_scope_at(scope, now)
    }

    fn reserve_scope_at(
        &self,
        scope: AutomaticBudgetScope,
        now: Instant,
    ) -> Result<AutomaticBudgetReservation<'_>, AutomaticBudgetError> {
        let mut ledger = self
            .ledger
            .lock()
            .map_err(|_| AutomaticBudgetError::Poisoned)?;
        let session = (scope.project, scope.session);
        if ledger.active_session != Some(session) {
            ledger.active_session = Some(session);
            ledger.families_by_scope.clear();
        }
        // Only the current immutable revision of each document can request
        // automatic work. Dropping superseded revisions keeps the ledger
        // bounded by the number of project documents, not edit count.
        ledger.families_by_scope.retain(|candidate, _| {
            candidate.document != scope.document
                || candidate.source_revision == scope.source_revision
        });
        if !ledger.families_by_scope.contains_key(&scope)
            && ledger.families_by_scope.len() >= MAX_TRACKED_AUTOMATIC_SCOPES
        {
            return Err(AutomaticBudgetError::Capacity);
        }
        let window = ledger
            .families_by_scope
            .entry(scope)
            .or_insert(AutomaticBudgetWindow {
                started: now,
                spent: 0,
            });
        if now.saturating_duration_since(window.started) >= AUTOMATIC_BUDGET_WINDOW {
            *window = AutomaticBudgetWindow {
                started: now,
                spent: 0,
            };
        }
        if window.spent >= AUTOMATIC_FAMILY_BURST_LIMIT {
            return Err(AutomaticBudgetError::Exhausted);
        }
        window.spent += 1;
        let window_started = window.started;
        drop(ledger);
        Ok(AutomaticBudgetReservation {
            authority: self,
            scope,
            window_started,
            committed: false,
        })
    }

    fn refund(&self, scope: AutomaticBudgetScope, window_started: Instant) {
        let Ok(mut ledger) = self.ledger.lock() else {
            // Poisoning fails closed: never mint replacement authority when
            // the exact prior reservation state cannot be proven.
            return;
        };
        let Some(window) = ledger.families_by_scope.get_mut(&scope) else {
            return;
        };
        if window.started != window_started {
            return;
        }
        window.spent = window.spent.saturating_sub(1);
        if window.spent == 0 {
            ledger.families_by_scope.remove(&scope);
        }
    }
}

impl AutomaticBudgetReservation<'_> {
    fn commit(mut self) {
        self.committed = true;
    }
}

impl Drop for AutomaticBudgetReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.authority.refund(self.scope, self.window_started);
        }
    }
}

/// A batch belongs to one exact immutable input snapshot; targets only cap work.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct LoompadBatch {
    admission_policy: llama_native_types::FirstWordChoicePolicy,
    snapshot_id: String,
    sample_target: u32,
    batch_offset: u32,
}

#[derive(Debug, Default)]
struct LoompadBudget {
    session: Option<CommandId>,
    snapshots: BTreeMap<String, (Vec<CommandId>, Instant)>,
}

impl LoompadBudget {
    fn check(
        &mut self,
        session: CommandId,
        batch: &LoompadBatch,
        now: Instant,
    ) -> Result<(), IpcFailure> {
        if self.session != Some(session) {
            self.session = Some(session);
            self.snapshots.clear();
        }
        let previous = self.snapshots.get(&batch.snapshot_id);
        let expected = previous.map_or(0, |(commands, _)| {
            u32::try_from(commands.len())
                .unwrap_or(u32::MAX)
                .saturating_mul(4)
        });
        if batch.batch_offset != expected || expected >= batch.sample_target || expected >= 256 {
            let mut failure = IpcFailure::new(
                "speculation_offset_conflict",
                format!("this exact snapshot requires batch offset {expected}"),
                false,
            );
            failure.speculation_recovery = Some(Box::new(LoompadRecovery {
                snapshot_id: batch.snapshot_id.clone(),
                next_offset: expected,
                command_ids: previous.map_or_else(Vec::new, |(commands, _)| {
                    commands.iter().map(ToString::to_string).collect()
                }),
            }));
            return Err(failure);
        }
        if previous
            .is_some_and(|(_, last)| now.saturating_duration_since(*last) < AUTOMATIC_BUDGET_WINDOW)
        {
            return Err(IpcFailure::new(
                "automatic_generation_throttled",
                "idle choices are cooling down before the next four-choice batch",
                true,
            ));
        }
        if previous.is_none() && self.snapshots.len() >= MAX_TRACKED_AUTOMATIC_SCOPES {
            return Err(IpcFailure::new(
                "automatic_budget_capacity",
                "the bounded idle-choice ledger is full",
                false,
            ));
        }
        Ok(())
    }

    fn commit(&mut self, batch: &LoompadBatch, command: CommandId, now: Instant) {
        // Called only after the family is durably registered, under admission.
        // Cancellation spends admitted work; setup failures spend nothing.
        let entry = self
            .snapshots
            .entry(batch.snapshot_id.clone())
            .or_insert_with(|| (Vec::new(), now));
        entry.0.push(command);
        entry.1 = now;
    }
}

fn recorded_loompad_batch(
    store: &ProjectStore,
    context_recipe_artifact_id: ArtifactId,
) -> Result<Option<LoompadBatch>, IpcFailure> {
    let Some(bytes) = store
        .generation_context_evidence(context_recipe_artifact_id)
        .map_err(IpcFailure::store)?
    else {
        return Ok(None);
    };
    let evidence: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        IpcFailure::new("generation_provenance_mismatch", error.to_string(), false)
    })?;
    evidence
        .get("loompad")
        .map(|value| {
            serde_json::from_value(value.clone()).map_err(|error| {
                IpcFailure::new("generation_provenance_mismatch", error.to_string(), false)
            })
        })
        .transpose()
}

fn recorded_weave_first_word_choices(
    store: &ProjectStore,
    context_recipe_artifact_id: ArtifactId,
) -> Result<Option<llama_native_types::FirstWordChoicePolicy>, IpcFailure> {
    let missing = || {
        IpcFailure::new(
            "generation_provenance_missing",
            "This retained Weave family has no first-word policy binding. Read its existing status; do not retry it under an inferred policy.",
            false,
        )
    };
    let bytes = store
        .generation_context_evidence(context_recipe_artifact_id)
        .map_err(IpcFailure::store)?
        .ok_or_else(missing)?;
    let evidence: serde_json::Value = serde_json::from_slice(&bytes).map_err(|error| {
        IpcFailure::new("generation_provenance_mismatch", error.to_string(), false)
    })?;
    // An explicit null means no first-word constraint. Absence is not that
    // policy: older evidence cannot prove an exact semantic retry.
    let value = evidence.get("first_word_choices").ok_or_else(missing)?;
    serde_json::from_value(value.clone()).map_err(|error| {
        IpcFailure::new("generation_provenance_mismatch", error.to_string(), false)
    })
}

#[derive(Debug)]
struct PreparedProject {
    id: CommandId,
    store: Option<ProjectStore>,
    workspace_session: Option<CommandId>,
    workspace_revision: Option<RevisionId>,
    granted_root: Option<String>,
}

#[derive(Debug)]
pub struct PluginState {
    startup_at: Instant,
    close_requested: Arc<AtomicBool>,
    exit_authorized: AtomicBool,
    application: Arc<Mutex<ApplicationPhase>>,
    session: Mutex<Session>,
    prepared_project: Mutex<Option<PreparedProject>>,
    folder_picker_open: AtomicBool,
    archive_friends: Arc<archive_friends::Provider>,
    imports: Arc<import_jobs::ImportJobs>,
    previews: Arc<import_jobs::ImportJobs>,
    inference: Option<Arc<inference::Service>>,
    native_runtime: Arc<NativeHostRuntime>,
    backend: Arc<LlamaBackend>,
    model: Arc<Mutex<ModelRegistry>>,
    model_lifecycle: Arc<Mutex<()>>,
    peer_compute: Arc<peer_compute::IdleComputeOwner>,
    user_model_paths: Mutex<BTreeSet<PathBuf>>,
    automatic_budget: AutomaticBudgetAuthority,
    loompad_budget: Mutex<LoompadBudget>,
    token_tree: token_tree::TreeOwner,
    generations: Arc<GenerationRegistry>,
    generation_lifecycle: GenerationSupervisor,
    generation_workers: GenerationWorkerRegistry,
    model_loads: Arc<ModelLoadRegistry>,
    downloads: Arc<ModelDownloadRegistry>,
    download_workers: DownloadWorkerRegistry,
    speech_input: Arc<SpeechInputService>,
    signal: Arc<signal::SignalService>,
    cabals: Arc<cabals::CabalService>,
    audio_capture: audio_io::CapturePersistence,
    app_local_data_root: Option<PathBuf>,
    isolate_model_discovery: bool,
    build_model_policy: BuildModelPolicy,
}

impl Default for PluginState {
    fn default() -> Self {
        Self::with_app_local_data_root(None, false, BuildModelPolicy::default())
    }
}

impl PluginState {
    fn emit_timing(&self, phase: &'static str) {
        // Timings deliberately carry no prompt, manuscript, model path, or
        // generated text. They are a local diagnostic timeline only.
        eprintln!(
            "loom_timing phase={phase} elapsed_ms={}",
            self.startup_at.elapsed().as_millis()
        );
    }

    fn shutdown_inference(&self) -> Result<(), IpcFailure> {
        if let Some(service) = &self.inference {
            tauri::async_runtime::block_on(service.gateway.shutdown()).map_err(|_| {
                IpcFailure::new(
                    "inference_shutdown_failed",
                    "configured inference did not drain cleanly",
                    false,
                )
            })?;
        }
        Ok(())
    }

    fn with_app_local_data_root(
        app_local_data_root: Option<PathBuf>,
        isolate_model_discovery: bool,
        build_model_policy: BuildModelPolicy,
    ) -> Self {
        Self::with_app_local_data_root_and_runtime(
            app_local_data_root,
            isolate_model_discovery,
            build_model_policy,
            None,
        )
    }

    fn with_app_local_data_root_and_runtime(
        app_local_data_root: Option<PathBuf>,
        isolate_model_discovery: bool,
        build_model_policy: BuildModelPolicy,
        runtime: Option<Arc<NativeHostRuntime>>,
    ) -> Self {
        let native_runtime = runtime.unwrap_or_else(|| Arc::new(NativeHostRuntime::default()));
        let backend = Arc::new(LlamaBackend::with_default_native_runtime(Arc::clone(
            &native_runtime,
        )));
        let generation_lifecycle = GenerationSupervisor::new(64)
            .expect("the production generation progress capacity is valid");
        let state = Self {
            startup_at: Instant::now(),
            close_requested: Arc::new(AtomicBool::new(false)),
            exit_authorized: AtomicBool::new(false),
            application: Arc::new(Mutex::new(ApplicationPhase::default())),
            session: Mutex::new(Session::default()),
            prepared_project: Mutex::new(None),
            folder_picker_open: AtomicBool::new(false),
            archive_friends: Arc::default(),
            imports: Arc::default(),
            previews: Arc::default(),
            inference: None,
            native_runtime,
            backend,
            model: Arc::new(Mutex::new(ModelRegistry::default())),
            model_lifecycle: Arc::new(Mutex::new(())),
            peer_compute: Arc::new(peer_compute::IdleComputeOwner::default()),
            user_model_paths: Mutex::new(BTreeSet::new()),
            automatic_budget: AutomaticBudgetAuthority::default(),
            loompad_budget: Mutex::new(LoompadBudget::default()),
            token_tree: token_tree::TreeOwner::default(),
            generations: Arc::new(GenerationRegistry::default()),
            generation_workers: GenerationWorkerRegistry::new(generation_lifecycle.clone()),
            generation_lifecycle,
            model_loads: Arc::new(ModelLoadRegistry::default()),
            downloads: Arc::new(ModelDownloadRegistry::default()),
            download_workers: DownloadWorkerRegistry::default(),
            speech_input: Arc::new(SpeechInputService::new(app_local_data_root.clone())),
            signal: Arc::new(signal::SignalService::default()),
            cabals: Arc::new(cabals::CabalService::default()),
            audio_capture: audio_io::CapturePersistence::default(),
            app_local_data_root,
            isolate_model_discovery,
            build_model_policy,
        };
        state
            .cabals
            .set_compute_executor(Arc::new(peer_compute::NativeExecutor::from_state(&state)));
        state
    }
}

impl Drop for PluginState {
    fn drop(&mut self) {
        self.archive_friends.cancel_all();
        self.close_requested.store(true, Ordering::Release);
        self.exit_authorized.store(false, Ordering::Release);
        self.prepared_project
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let session = self
            .session
            .get_mut()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        // Stop filesystem callbacks before tearing down any session-owned
        // native authority that those callbacks can wake in the renderer.
        let document_filesystem_watcher = session.document_filesystem_watcher.take();
        drop(document_filesystem_watcher);
        let owner_filesystem_watcher = session
            .workspace
            .as_mut()
            .and_then(|owner| owner.filesystem_watcher.take());
        drop(owner_filesystem_watcher);
        if let Ok(mut phase) = self.application.lock() {
            *phase = ApplicationPhase::Closing;
        }
        self.peer_compute.close_and_drain();
        if let Err(error) = self.generation_lifecycle.quiesce() {
            eprintln!("Loom could not quiesce generation lifecycle during plugin drop: {error}");
        }
        let _desktop_workers = self.join_desktop_workers_for_exit();
        tauri::async_runtime::block_on(self.signal.shutdown());
        tauri::async_runtime::block_on(self.cabals.shutdown());
        if let Err(error) = tauri::async_runtime::block_on(self.speech_input.shutdown()) {
            eprintln!("Loom speech input did not stop during plugin drop: {error}");
        }
        if let Err(error) = self.shutdown_inference() {
            eprintln!("Loom inference teardown: {}", error.message);
        }
        let _native_runtime = self.native_runtime.shutdown_for_process_exit();
        if let Err(error) = self.generation_lifecycle.close() {
            eprintln!("Loom generation lifecycle did not close during plugin drop: {error}");
        }
    }
}

#[derive(Clone, Debug)]
struct LoadedModel {
    /// User-visible path that selected this model. This may be a Hugging Face
    /// snapshot symlink; keep it separate from the canonical execution path so
    /// sibling artifacts (notably the multimodal projector) remain discoverable.
    selected_path: PathBuf,
    profile: LocalModelProfile,
    descriptor: VerifiedModelDescriptor,
}

mod automatic_writer_authority {
    use super::*;

    /// A resident model whose exact bytes and native capabilities were bound
    /// to one writer entry in the closed build policy.
    ///
    /// The fields and constructor stay private to this module. Production code
    /// can obtain the witness only through `AuthorizedWeaveModel::bind`.
    #[derive(Debug)]
    pub(super) struct PolicyBoundAutomaticWriter {
        loaded: LoadedModel,
        #[cfg(test)]
        profile_id: BuildWriterProfileId,
        #[cfg(test)]
        rank: u32,
        #[cfg(test)]
        policy_identity: BuildModelPolicyIdentity,
    }

    /// An explicitly selected local model whose native descriptor proves the
    /// exact text-completion contract used by Loom suggestions. This witness
    /// deliberately carries no build-policy identity and therefore cannot be
    /// used by quiet/default model discovery.
    #[derive(Debug)]
    pub(super) struct VerifiedTextAutomaticWriter {
        loaded: LoadedModel,
    }

    #[derive(Debug)]
    pub(super) enum AutomaticSuggestionAuthority {
        Policy(PolicyBoundAutomaticWriter),
        VerifiedText(VerifiedTextAutomaticWriter),
    }

    #[derive(Debug)]
    enum AuthorizedWeaveModelKind {
        Automatic(AutomaticSuggestionAuthority),
        Manual(LoadedModel),
    }

    /// An exact request whose model authority was preserved through request
    /// construction. Its payload is intentionally not exposed to the plugin;
    /// submission consumes this wrapper and is the only escape hatch.
    #[derive(Debug)]
    pub(super) struct AuthorizedWeaveRequest {
        request: ExactContinuationRequest,
    }

    /// The only model authority accepted by the shared Weave submission path.
    /// Manual requests retain their explicit escape hatch; automatic requests
    /// necessarily pass either exact build-policy checks or a non-forgeable
    /// native-verified text-only capability check before request creation.
    #[derive(Debug)]
    pub(super) struct AuthorizedWeaveModel {
        policy: ValidatedWeavePolicy,
        kind: AuthorizedWeaveModelKind,
    }

    impl PolicyBoundAutomaticWriter {
        fn bind(loaded: LoadedModel, policy: &BuildModelPolicy) -> Result<Self, IpcFailure> {
            let matched = policy
                .matching_writer(
                    &loaded.descriptor.model_sha256,
                    loaded.descriptor.model_file_bytes,
                )
                .ok_or_else(|| {
                    IpcFailure::new(
                        "automatic_writer_not_in_build_policy",
                        "automatic suggestions require the exact local writer selected by this Loom build",
                        false,
                    )
                })?;
            let writer = matched.writer();
            let expectation = PolicyWriterExpectation {
                profile_id: writer.profile_id().to_owned(),
                rank: matched.rank(),
                role: writer.role(),
                prompt_mode: writer.prompt_mode(),
                model_sha256: writer.model_sha256(),
                model_file_bytes: writer.model_file_bytes(),
                projector_name: None,
                projector_sha256: None,
                projector_file_bytes: None,
                maximum_context_tokens: None,
            };
            validate_policy_model_descriptor(
                &loaded.descriptor,
                &loaded.profile.model_path,
                &expectation,
            )?;
            Ok(Self {
                loaded,
                #[cfg(test)]
                profile_id: writer.typed_profile_id(),
                #[cfg(test)]
                rank: matched.rank(),
                #[cfg(test)]
                policy_identity: policy.identity(),
            })
        }
    }

    impl VerifiedTextAutomaticWriter {
        fn bind(loaded: LoadedModel) -> Result<Self, IpcFailure> {
            let capabilities = &loaded.descriptor.capabilities;
            if loaded.descriptor.projector_sha256.is_some() || !capabilities.media.is_empty() {
                let image = capabilities.media.iter().any(|capability| {
                    capability.kind == loom_backend_llama::VerifiedMediaKind::Image
                });
                let audio = capabilities.media.iter().any(|capability| {
                    capability.kind == loom_backend_llama::VerifiedMediaKind::Audio
                });
                if loaded.descriptor.projector_sha256.is_none()
                    || !capabilities.chat.is_supported()
                    || !image
                    || !audio
                {
                    return Err(IpcFailure::new(
                        "automatic_writer_media_unsupported",
                        "a multimodal writing model requires one verified projector with exact chat, image, and audio support",
                        false,
                    ));
                }
            }
            if !capabilities.completion_text.is_supported()
                || !capabilities.generated_token_ids.is_supported()
                || !capabilities.ordered_outputs.is_supported()
                || !capabilities.per_case_sampling.is_supported()
                || !capabilities.per_case_cancellation.is_supported()
                || capabilities.max_cases == 0
            {
                return Err(IpcFailure::new(
                    "automatic_writer_capability_mismatch",
                    "native inspection did not prove the text-completion, generated-token, and bounded batch controls required by writing suggestions",
                    false,
                ));
            }
            Ok(Self { loaded })
        }
    }

    impl AutomaticSuggestionAuthority {
        fn bind(loaded: LoadedModel, policy: &BuildModelPolicy) -> Result<Self, IpcFailure> {
            if policy
                .matching_writer(
                    &loaded.descriptor.model_sha256,
                    loaded.descriptor.model_file_bytes,
                )
                .is_some()
            {
                return PolicyBoundAutomaticWriter::bind(loaded, policy).map(Self::Policy);
            }
            VerifiedTextAutomaticWriter::bind(loaded).map(Self::VerifiedText)
        }

        fn loaded(&self) -> &LoadedModel {
            match self {
                Self::Policy(writer) => &writer.loaded,
                Self::VerifiedText(writer) => &writer.loaded,
            }
        }
    }

    impl AuthorizedWeaveRequest {
        pub(super) fn submit(
            self,
            backend: &LlamaBackend,
        ) -> Result<LlamaGenerationHandle, LlamaBackendError> {
            backend.start_exact_continuation(self.request)
        }
    }

    impl AuthorizedWeaveModel {
        pub(super) fn bind(
            policy: ValidatedWeavePolicy,
            loaded: LoadedModel,
            build_policy: &BuildModelPolicy,
        ) -> Result<Self, IpcFailure> {
            let kind = match &policy {
                ValidatedWeavePolicy::AutomaticV2
                | ValidatedWeavePolicy::AutomaticV3
                | ValidatedWeavePolicy::AutomaticVisualV4
                | ValidatedWeavePolicy::AutomaticVisualV5
                | ValidatedWeavePolicy::LoompadV2 { .. }
                | ValidatedWeavePolicy::LoompadVisualV3 { .. }
                | ValidatedWeavePolicy::LoompadVisualV4 { .. } => {
                    AuthorizedWeaveModelKind::Automatic(AutomaticSuggestionAuthority::bind(
                        loaded,
                        build_policy,
                    )?)
                }
                ValidatedWeavePolicy::ManualV2 { .. } => AuthorizedWeaveModelKind::Manual(loaded),
            };
            Ok(Self { policy, kind })
        }

        pub(super) fn branch_count(&self) -> u32 {
            self.policy.branch_count()
        }

        pub(super) fn first_word_choices(
            &self,
        ) -> Option<llama_native_types::FirstWordChoicePolicy> {
            self.policy.first_word_choices()
        }

        pub(super) fn bind_document_kind(
            &self,
            kind: DocumentKind,
        ) -> Result<ResolvedWeavePolicy, IpcFailure> {
            self.policy.bind_document_kind(kind)
        }

        pub(super) fn admit(&self, gate: &AgencyGate) -> Result<(), IpcFailure> {
            let admission = match &self.kind {
                AuthorizedWeaveModelKind::Automatic(_) => gate.admit_automation(),
                AuthorizedWeaveModelKind::Manual(_) => gate.admit_manual_generation(),
            };
            admission
                .map_err(|error| IpcFailure::new("generation_blocked", error.to_string(), false))
        }

        pub(super) fn loaded(&self) -> &LoadedModel {
            match &self.kind {
                AuthorizedWeaveModelKind::Automatic(writer) => writer.loaded(),
                AuthorizedWeaveModelKind::Manual(loaded) => loaded,
            }
        }

        pub(super) fn automatic_writer(&self) -> Option<&AutomaticSuggestionAuthority> {
            match &self.kind {
                AuthorizedWeaveModelKind::Automatic(writer) => Some(writer),
                AuthorizedWeaveModelKind::Manual(_) => None,
            }
        }

        pub(super) fn into_exact_continuation_request(
            self,
            request_id: String,
            exact_manuscript_prefix: String,
            context_preamble: String,
            media: Vec<llama_native_types::MediaInput>,
            prompt_recipe: PromptRecipe,
            cases: Vec<ContinuationCase>,
        ) -> AuthorizedWeaveRequest {
            let Self { policy, kind } = self;
            let first_word_choices = policy.first_word_choices();
            let model = match kind {
                AuthorizedWeaveModelKind::Automatic(writer) => match writer {
                    AutomaticSuggestionAuthority::Policy(writer) => writer.loaded.profile,
                    AutomaticSuggestionAuthority::VerifiedText(writer) => writer.loaded.profile,
                },
                AuthorizedWeaveModelKind::Manual(loaded) => loaded.profile,
            };
            AuthorizedWeaveRequest {
                request: ExactContinuationRequest {
                    request_id,
                    model,
                    exact_manuscript_prefix,
                    context_preamble,
                    media,
                    first_word_choices,
                    prompt_recipe,
                    cases,
                },
            }
        }

        #[cfg(test)]
        pub(super) fn automatic_binding(
            &self,
        ) -> Option<(BuildWriterProfileId, u32, BuildModelPolicyIdentity)> {
            match &self.kind {
                AuthorizedWeaveModelKind::Automatic(AutomaticSuggestionAuthority::Policy(
                    writer,
                )) => Some((writer.profile_id, writer.rank, writer.policy_identity)),
                AuthorizedWeaveModelKind::Automatic(
                    AutomaticSuggestionAuthority::VerifiedText(_),
                )
                | AuthorizedWeaveModelKind::Manual(_) => None,
            }
        }
    }
}

use automatic_writer_authority::AuthorizedWeaveModel;
#[cfg(test)]
use automatic_writer_authority::AutomaticSuggestionAuthority;

#[derive(Clone, Debug)]
struct GenerationResultBinding {
    first_word_choices: Option<llama_native_types::FirstWordChoicePolicy>,
    exact_prompt_blob_id: BlobId,
    context_binding: ContinuationContextBinding,
    model_environment: ModelEnvironment,
    model: VerifiedModelDescriptor,
    generations: BTreeMap<GenerationRunId, GenerationStart>,
}

#[derive(Clone, Debug, Default)]
enum ModelRegistry {
    #[default]
    Empty,
    Loading {
        path: PathBuf,
        previous: Option<Box<LoadedModel>>,
    },
    Unloading(Box<LoadedModel>),
    ResidencyUnknown {
        reason: String,
    },
    Loaded(Box<LoadedModel>),
}

#[derive(Debug)]
enum GenerationWorkerSlot {
    Reserved,
    Running {
        worker: JoinHandle<()>,
        owner: GenerationWorkerOwner,
        lifecycle_worker_id: u64,
    },
}

/// Product builds have exactly one owner kind. The test-only controlled owner
/// exercises hostile cancellation while retaining the same outer `JoinHandle`
/// and registry lifecycle as the native owner.
#[derive(Debug)]
enum GenerationWorkerOwner {
    Llama(Box<LlamaGenerationHandle>),
    Terminal(Arc<terminal::TerminalControl>),
    Server(Arc<server_weave::Cancellation>),
    #[cfg(test)]
    Controlled(Arc<dyn ControlledGenerationWorkerCancellation>),
}

#[cfg(test)]
trait ControlledGenerationWorkerCancellation: std::fmt::Debug + Send + Sync {
    fn cancel_all(&self);
}

#[derive(Debug)]
enum GenerationBackendWorkerJoined {
    Llama(JoinedLlamaGeneration),
    Terminal {
        count: usize,
        panicked: bool,
    },
    Server,
    #[cfg(test)]
    Controlled,
}

type GenerationWorkerJoinTarget = (String, JoinHandle<()>, GenerationWorkerOwner, u64);
type GenerationWorkerJoinParts = (
    usize,
    Vec<GenerationBackendWorkerJoined>,
    Vec<String>,
    Vec<String>,
);

#[derive(Debug, Default)]
struct GenerationWorkerState {
    workers: BTreeMap<String, GenerationWorkerSlot>,
    join_failure: Option<String>,
}

#[derive(Debug)]
struct GenerationWorkerRegistry {
    identity: Arc<WorkerRegistryIdentity>,
    state: Mutex<GenerationWorkerState>,
    lifecycle: GenerationSupervisor,
}

#[derive(Debug)]
struct ModelLoadRegistry {
    identity: Arc<WorkerRegistryIdentity>,
    state: Mutex<ModelLoadState>,
    drained: Condvar,
}

#[derive(Debug)]
struct ModelLoadState {
    accepting: bool,
    active: usize,
}

#[derive(Debug)]
struct ModelLoadPermit {
    lifetime: Arc<ModelLoadLifetime>,
}

#[derive(Debug)]
struct ModelLoadWorkerGuard {
    _lifetime: Arc<ModelLoadLifetime>,
}

#[derive(Debug)]
struct ModelLoadLifetime {
    registry: Arc<ModelLoadRegistry>,
}

#[derive(Debug)]
struct ModelLoadsDrained {
    registry_identity: Arc<WorkerRegistryIdentity>,
    count: usize,
}

#[derive(Debug)]
struct GenerationWorkersJoined {
    registry_identity: Arc<WorkerRegistryIdentity>,
    family_count: usize,
    backend_workers: Vec<GenerationBackendWorkerJoined>,
    expected_worker_ids: Vec<String>,
    joined_worker_ids: Vec<String>,
}

#[derive(Debug)]
enum DownloadWorkerSlot {
    Reserved,
    Running {
        worker: JoinHandle<()>,
        cancellation: DownloadCancellation,
    },
}

#[derive(Debug, Default)]
struct DownloadWorkerState {
    workers: BTreeMap<CommandId, DownloadWorkerSlot>,
    join_failure: Option<String>,
}

#[derive(Debug)]
struct DownloadWorkerRegistry {
    identity: Arc<WorkerRegistryIdentity>,
    state: Mutex<DownloadWorkerState>,
}

#[derive(Debug)]
struct DownloadWorkerReservation<'registry, 'admission> {
    registry: &'registry DownloadWorkerRegistry,
    command_id: CommandId,
    attached: bool,
    _admission: PhantomData<&'admission ApplicationPhase>,
}

#[derive(Debug)]
struct DownloadWorkerAttachError {
    failure: IpcFailure,
    worker: JoinHandle<()>,
}

#[derive(Debug)]
struct DownloadWorkersJoined {
    registry_identity: Arc<WorkerRegistryIdentity>,
    count: usize,
}

#[derive(Debug)]
struct GenerationWorkerReservation<'registry, 'admission> {
    registry: &'registry GenerationWorkerRegistry,
    request_id: String,
    attached: bool,
    _admission: PhantomData<&'admission ApplicationPhase>,
}

#[derive(Debug)]
struct GenerationWorkerAttachError {
    failure: Box<IpcFailure>,
    worker: JoinHandle<()>,
    owner: GenerationWorkerOwner,
}

#[derive(Debug, Default)]
struct GenerationWorkerStartGate {
    attached: Mutex<bool>,
    changed: Condvar,
}

impl GenerationWorkerStartGate {
    fn wait(&self) {
        let mut attached = self
            .attached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while !*attached {
            attached = self
                .changed
                .wait(attached)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
    }

    fn release(&self) {
        let mut attached = self
            .attached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *attached = true;
        drop(attached);
        self.changed.notify_all();
    }
}

impl Default for ModelLoadRegistry {
    fn default() -> Self {
        Self {
            identity: Arc::new(WorkerRegistryIdentity),
            state: Mutex::new(ModelLoadState {
                accepting: true,
                active: 0,
            }),
            drained: Condvar::new(),
        }
    }
}

impl ModelLoadRegistry {
    fn reserve(
        self: &Arc<Self>,
        _admission: &MutexGuard<'_, ApplicationPhase>,
    ) -> Result<ModelLoadPermit, IpcFailure> {
        let mut state = self.state.lock().map_err(|_| {
            IpcFailure::new(
                "model_load_worker_state_poisoned",
                "the local model loader entered an invalid state; restart Loom",
                false,
            )
        })?;
        if !state.accepting {
            return Err(IpcFailure::new(
                "application_quiescing",
                "Loom will not start local model verification while the application is closing",
                true,
            ));
        }
        state.active = state.active.checked_add(1).ok_or_else(|| {
            IpcFailure::new(
                "model_load_worker_capacity",
                "the local model loader count overflowed",
                false,
            )
        })?;
        Ok(ModelLoadPermit {
            lifetime: Arc::new(ModelLoadLifetime {
                registry: Arc::clone(self),
            }),
        })
    }

    /// Permanently closes model-load admission and waits until both every
    /// admitted async command and its blocking worker have released their
    /// shared lifetime, including registry commit or rollback.
    fn close_and_drain(&self) -> ModelLoadsDrained {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.accepting = false;
        let count = state.active;
        while state.active != 0 {
            state = self
                .drained
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        ModelLoadsDrained {
            registry_identity: Arc::clone(&self.identity),
            count,
        }
    }

    fn reopen_after_aborted_close(&self) -> Result<(), IpcFailure> {
        let mut state = self.state.lock().map_err(|_| {
            IpcFailure::new(
                "model_load_worker_state_poisoned",
                "the local model loader entered an invalid state; restart Loom",
                false,
            )
        })?;
        if state.active != 0 {
            return Err(IpcFailure::new(
                "model_load_worker_active",
                "the local model loader cannot reopen while verification is active",
                true,
            ));
        }
        state.accepting = true;
        Ok(())
    }
}

impl ModelLoadPermit {
    fn worker_guard(&self) -> ModelLoadWorkerGuard {
        ModelLoadWorkerGuard {
            _lifetime: Arc::clone(&self.lifetime),
        }
    }
}

impl Drop for ModelLoadLifetime {
    fn drop(&mut self) {
        let mut state = self
            .registry
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.active = state
            .active
            .checked_sub(1)
            .expect("a model-load permit can be released only once");
        if state.active == 0 {
            self.registry.drained.notify_all();
        }
    }
}

impl ModelLoadsDrained {
    fn belongs_to(&self, registry: &ModelLoadRegistry) -> bool {
        Arc::ptr_eq(&self.registry_identity, &registry.identity)
    }

    const fn count(&self) -> usize {
        self.count
    }
}

impl GenerationWorkerOwner {
    fn cancel_all(&self) {
        match self {
            Self::Llama(owner) => {
                let _ = owner.cancel_all();
            }
            Self::Terminal(control) => control.cancel(),
            Self::Server(owner) => owner.cancel_all(),
            #[cfg(test)]
            Self::Controlled(cancellation) => cancellation.cancel_all(),
        }
    }

    /// Consumes the sole backend-worker owner and returns only after its exact
    /// nested worker has been joined. Cancellation panics in hostile fixtures
    /// are contained before the join; product owners use the infallible,
    /// per-case-catch native path.
    fn shutdown_joined(self) -> GenerationBackendWorkerJoined {
        match self {
            Self::Llama(owner) => GenerationBackendWorkerJoined::Llama(owner.shutdown_joined()),
            Self::Terminal(control) => GenerationBackendWorkerJoined::Terminal {
                count: control.joined_count(),
                panicked: control.panicked(),
            },
            Self::Server(owner) => {
                owner.cancel_all();
                GenerationBackendWorkerJoined::Server
            }
            #[cfg(test)]
            Self::Controlled(cancellation) => {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    cancellation.cancel_all();
                }));
                GenerationBackendWorkerJoined::Controlled
            }
        }
    }

    #[cfg(test)]
    fn controlled(cancellation: Arc<dyn ControlledGenerationWorkerCancellation>) -> Self {
        Self::Controlled(cancellation)
    }
}

impl GenerationBackendWorkerJoined {
    const fn worker_panicked(&self) -> bool {
        match self {
            Self::Llama(joined) => joined.worker_panicked(),
            Self::Terminal { panicked, .. } => *panicked,
            Self::Server => false,
            #[cfg(test)]
            Self::Controlled => false,
        }
    }

    const fn joined_worker_count(&self) -> usize {
        match self {
            Self::Llama(joined) => joined.joined_worker_count(),
            Self::Terminal { count, .. } => *count,
            Self::Server => 0,
            #[cfg(test)]
            Self::Controlled => 0,
        }
    }
}

impl GenerationWorkerRegistry {
    fn reserve<'registry, 'admission>(
        &'registry self,
        request_id: &str,
        _admission: &'admission MutexGuard<'_, ApplicationPhase>,
    ) -> Result<GenerationWorkerReservation<'registry, 'admission>, IpcFailure> {
        self.reap_finished()?;
        let mut state = self.lock()?;
        if let Some(failure) = &state.join_failure {
            return Err(IpcFailure::new(
                "generation_worker_join_failed",
                failure.clone(),
                false,
            ));
        }
        if state.workers.len() >= MAX_TRACKED_GENERATION_WORKERS {
            return Err(IpcFailure::new(
                "generation_worker_capacity",
                format!(
                    "Loom already owns the maximum of {MAX_TRACKED_GENERATION_WORKERS} generation workers"
                ),
                true,
            ));
        }
        if state.workers.contains_key(request_id) {
            return Err(IpcFailure::new(
                "generation_worker_duplicate",
                "the generation request already owns a desktop worker",
                false,
            ));
        }
        state
            .workers
            .insert(request_id.to_owned(), GenerationWorkerSlot::Reserved);
        Ok(GenerationWorkerReservation {
            registry: self,
            request_id: request_id.to_owned(),
            attached: false,
            _admission: PhantomData,
        })
    }

    fn reap_finished(&self) -> Result<usize, IpcFailure> {
        let finished = {
            let mut state = self.lock()?;
            if let Some(failure) = &state.join_failure {
                return Err(IpcFailure::new(
                    "generation_worker_join_failed",
                    failure.clone(),
                    false,
                ));
            }
            let finished_ids = state
                .workers
                .iter()
                .filter_map(|(request_id, slot)| match slot {
                    GenerationWorkerSlot::Running { worker, owner, .. }
                        if worker.is_finished() || matches!(owner, GenerationWorkerOwner::Terminal(control) if control.is_settled()) => {
                        Some(request_id.clone())
                    }
                    GenerationWorkerSlot::Reserved | GenerationWorkerSlot::Running { .. } => None,
                })
                .collect::<Vec<_>>();
            finished_ids
                .into_iter()
                .filter_map(|request_id| match state.workers.remove(&request_id) {
                    Some(GenerationWorkerSlot::Running {
                        worker,
                        owner,
                        lifecycle_worker_id,
                    }) => Some((request_id, worker, owner, lifecycle_worker_id)),
                    Some(GenerationWorkerSlot::Reserved) | None => None,
                })
                .collect::<Vec<_>>()
        };
        self.join_workers(finished).map(|(count, _, _, _)| count)
    }

    fn join_all(&self) -> Result<GenerationWorkersJoined, IpcFailure> {
        let workers = {
            let mut state = self.lock()?;
            if let Some(failure) = &state.join_failure {
                return Err(IpcFailure::new(
                    "generation_worker_join_failed",
                    failure.clone(),
                    false,
                ));
            }
            if state
                .workers
                .values()
                .any(|slot| matches!(slot, GenerationWorkerSlot::Reserved))
            {
                return Err(IpcFailure::new(
                    "generation_worker_starting",
                    "a generation worker is still entering its owned lifecycle",
                    true,
                ));
            }
            std::mem::take(&mut state.workers)
                .into_iter()
                .filter_map(|(request_id, slot)| match slot {
                    GenerationWorkerSlot::Running {
                        worker,
                        owner,
                        lifecycle_worker_id,
                    } => Some((request_id, worker, owner, lifecycle_worker_id)),
                    GenerationWorkerSlot::Reserved => None,
                })
                .collect::<Vec<_>>()
        };
        let (family_count, backend_workers, expected_worker_ids, joined_worker_ids) =
            self.join_workers(workers)?;
        Ok(GenerationWorkersJoined {
            registry_identity: Arc::clone(&self.identity),
            family_count,
            backend_workers,
            expected_worker_ids,
            joined_worker_ids,
        })
    }

    /// Final event-loop fallback for an operating-system exit that can no
    /// longer be prevented. Every reservation is statically tied to an
    /// application-admission guard, so owning that phase mutex proves there
    /// can be no unattached worker here.
    fn join_all_for_exit(&self) -> GenerationWorkersJoined {
        let workers = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut state.workers)
                .into_iter()
                .filter_map(|(request_id, slot)| match slot {
                    GenerationWorkerSlot::Running {
                        worker,
                        owner,
                        lifecycle_worker_id,
                    } => Some((request_id, worker, owner, lifecycle_worker_id)),
                    GenerationWorkerSlot::Reserved => None,
                })
                .collect::<Vec<_>>()
        };
        let family_count = workers.len();
        let mut backend_workers = Vec::with_capacity(family_count);
        let expected_worker_ids = workers
            .iter()
            .map(|(request_id, ..)| request_id.clone())
            .collect::<Vec<_>>();
        let mut joined_worker_ids = Vec::with_capacity(family_count);
        for (request_id, worker, owner, lifecycle_worker_id) in workers.into_iter().rev() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                owner.cancel_all();
            }));
            let _ = worker.join();
            backend_workers.push(owner.shutdown_joined());
            let _ = self.lifecycle.note_worker_joined(lifecycle_worker_id);
            joined_worker_ids.push(request_id);
        }
        GenerationWorkersJoined {
            registry_identity: Arc::clone(&self.identity),
            family_count,
            backend_workers,
            expected_worker_ids,
            joined_worker_ids,
        }
    }

    fn join_workers(
        &self,
        workers: Vec<GenerationWorkerJoinTarget>,
    ) -> Result<GenerationWorkerJoinParts, IpcFailure> {
        let family_count = workers.len();
        let mut panicked = false;
        let mut backend_workers = Vec::with_capacity(family_count);
        let expected_worker_ids = workers
            .iter()
            .map(|(request_id, ..)| request_id.clone())
            .collect::<Vec<_>>();
        let mut joined_worker_ids = Vec::with_capacity(family_count);
        for (request_id, worker, owner, lifecycle_worker_id) in workers.into_iter().rev() {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                owner.cancel_all();
            }));
            panicked |= worker.join().is_err();
            let backend_worker = owner.shutdown_joined();
            panicked |= backend_worker.worker_panicked();
            backend_workers.push(backend_worker);
            self.lifecycle
                .note_worker_joined(lifecycle_worker_id)
                .map_err(|error| {
                    IpcFailure::new(
                        "generation_worker_lifecycle_failed",
                        error.to_string(),
                        false,
                    )
                })?;
            joined_worker_ids.push(request_id);
        }
        if panicked {
            return Err(self.record_join_failure());
        }
        Ok((
            family_count,
            backend_workers,
            expected_worker_ids,
            joined_worker_ids,
        ))
    }

    fn record_join_failure(&self) -> IpcFailure {
        let message =
            "a desktop generation worker panicked; Loom will not infer safe native teardown"
                .to_owned();
        let Ok(mut state) = self.lock() else {
            return IpcFailure::new(
                "generation_worker_state_poisoned",
                "the generation worker registry entered an invalid state; restart Loom",
                false,
            );
        };
        state.join_failure = Some(message.clone());
        IpcFailure::new("generation_worker_join_failed", message, false)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, GenerationWorkerState>, IpcFailure> {
        self.state.lock().map_err(|_| {
            IpcFailure::new(
                "generation_worker_state_poisoned",
                "the generation worker registry entered an invalid state; restart Loom",
                false,
            )
        })
    }
}

impl Default for GenerationWorkerRegistry {
    fn default() -> Self {
        Self::new(
            GenerationSupervisor::new(64)
                .expect("the fixture generation progress capacity is valid"),
        )
    }
}

impl GenerationWorkerRegistry {
    fn new(lifecycle: GenerationSupervisor) -> Self {
        Self {
            identity: Arc::new(WorkerRegistryIdentity),
            state: Mutex::new(GenerationWorkerState::default()),
            lifecycle,
        }
    }
}

impl GenerationWorkersJoined {
    fn belongs_to(&self, registry: &GenerationWorkerRegistry) -> bool {
        Arc::ptr_eq(&self.registry_identity, &registry.identity)
    }

    #[cfg(test)]
    const fn count(&self) -> usize {
        self.family_count
    }

    fn joined_worker_count(&self) -> usize {
        debug_assert_eq!(self.expected_worker_ids.len(), self.family_count);
        debug_assert_eq!(self.joined_worker_ids.len(), self.family_count);
        self.family_count.saturating_add(
            self.backend_workers
                .iter()
                .map(GenerationBackendWorkerJoined::joined_worker_count)
                .sum::<usize>(),
        )
    }
}

impl Default for DownloadWorkerRegistry {
    fn default() -> Self {
        Self {
            identity: Arc::new(WorkerRegistryIdentity),
            state: Mutex::new(DownloadWorkerState::default()),
        }
    }
}

impl DownloadWorkerRegistry {
    fn reserve<'registry, 'admission>(
        &'registry self,
        command_id: CommandId,
        _admission: &'admission MutexGuard<'_, ApplicationPhase>,
    ) -> Result<DownloadWorkerReservation<'registry, 'admission>, IpcFailure> {
        let mut state = self.lock()?;
        if let Some(failure) = &state.join_failure {
            return Err(IpcFailure::new(
                "download_worker_join_failed",
                failure.clone(),
                false,
            ));
        }
        if state.workers.contains_key(&command_id) {
            return Err(IpcFailure::new(
                "download_worker_duplicate",
                "the model download already owns a desktop worker",
                false,
            ));
        }
        if state.workers.len() >= crate::model_download::MAX_RETAINED_MODEL_DOWNLOADS {
            return Err(IpcFailure::new(
                "download_worker_capacity",
                "Loom must join completed model downloads before starting another",
                true,
            ));
        }
        state
            .workers
            .insert(command_id, DownloadWorkerSlot::Reserved);
        Ok(DownloadWorkerReservation {
            registry: self,
            command_id,
            attached: false,
            _admission: PhantomData,
        })
    }

    fn reap_finished(&self) -> Result<usize, IpcFailure> {
        let workers = {
            let mut state = self.lock()?;
            if let Some(failure) = &state.join_failure {
                return Err(IpcFailure::new(
                    "download_worker_join_failed",
                    failure.clone(),
                    false,
                ));
            }
            let finished = state
                .workers
                .iter()
                .filter_map(|(command_id, slot)| match slot {
                    DownloadWorkerSlot::Running { worker, .. } if worker.is_finished() => {
                        Some(*command_id)
                    }
                    DownloadWorkerSlot::Reserved | DownloadWorkerSlot::Running { .. } => None,
                })
                .collect::<Vec<_>>();
            finished
                .into_iter()
                .filter_map(|command_id| match state.workers.remove(&command_id) {
                    Some(DownloadWorkerSlot::Running { worker, .. }) => Some(worker),
                    Some(DownloadWorkerSlot::Reserved) | None => None,
                })
                .collect::<Vec<_>>()
        };
        self.join_workers(workers)
    }

    fn join_all(&self) -> Result<DownloadWorkersJoined, IpcFailure> {
        let workers = {
            let mut state = self.lock()?;
            if let Some(failure) = &state.join_failure {
                return Err(IpcFailure::new(
                    "download_worker_join_failed",
                    failure.clone(),
                    false,
                ));
            }
            if state
                .workers
                .values()
                .any(|slot| matches!(slot, DownloadWorkerSlot::Reserved))
            {
                return Err(IpcFailure::new(
                    "download_worker_starting",
                    "a model download is still entering its owned lifecycle",
                    true,
                ));
            }
            std::mem::take(&mut state.workers)
                .into_values()
                .filter_map(|slot| match slot {
                    DownloadWorkerSlot::Running { worker, .. } => Some(worker),
                    DownloadWorkerSlot::Reserved => None,
                })
                .collect::<Vec<_>>()
        };
        let count = self.join_workers(workers)?;
        Ok(DownloadWorkersJoined {
            registry_identity: Arc::clone(&self.identity),
            count,
        })
    }

    fn join_all_for_exit(&self) -> DownloadWorkersJoined {
        let workers = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            std::mem::take(&mut state.workers)
                .into_values()
                .filter_map(|slot| match slot {
                    DownloadWorkerSlot::Running {
                        worker,
                        cancellation,
                    } => Some((worker, cancellation)),
                    DownloadWorkerSlot::Reserved => None,
                })
                .collect::<Vec<_>>()
        };
        let count = workers.len();
        for (worker, cancellation) in workers {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                cancellation.cancel();
            }));
            let _ = worker.join();
        }
        DownloadWorkersJoined {
            registry_identity: Arc::clone(&self.identity),
            count,
        }
    }

    fn join_workers(&self, workers: Vec<JoinHandle<()>>) -> Result<usize, IpcFailure> {
        let count = workers.len();
        let mut first_failure = None;
        for worker in workers {
            if worker.join().is_err() {
                first_failure.get_or_insert_with(|| "worker panicked".to_owned());
            }
        }
        if let Some(error) = first_failure {
            let message = format!(
                "a desktop model download worker failed before it could be joined: {error}"
            );
            if let Ok(mut state) = self.state.lock() {
                state.join_failure = Some(message.clone());
            }
            return Err(IpcFailure::new(
                "download_worker_join_failed",
                message,
                false,
            ));
        }
        Ok(count)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, DownloadWorkerState>, IpcFailure> {
        self.state.lock().map_err(|_| {
            IpcFailure::new(
                "download_worker_state_poisoned",
                "the download worker registry entered an invalid state; restart Loom",
                false,
            )
        })
    }
}

impl DownloadWorkerReservation<'_, '_> {
    fn attach(
        mut self,
        worker: JoinHandle<()>,
        cancellation: DownloadCancellation,
    ) -> Result<(), DownloadWorkerAttachError> {
        let mut state = match self.registry.lock() {
            Ok(state) => state,
            Err(failure) => return Err(DownloadWorkerAttachError { failure, worker }),
        };
        match state.workers.get_mut(&self.command_id) {
            Some(slot @ DownloadWorkerSlot::Reserved) => {
                *slot = DownloadWorkerSlot::Running {
                    worker,
                    cancellation,
                };
                self.attached = true;
                Ok(())
            }
            Some(DownloadWorkerSlot::Running { .. }) | None => Err(DownloadWorkerAttachError {
                failure: IpcFailure::new(
                    "download_worker_state_changed",
                    "the model download worker reservation changed before attachment",
                    false,
                ),
                worker,
            }),
        }
    }
}

impl Drop for DownloadWorkerReservation<'_, '_> {
    fn drop(&mut self) {
        if self.attached {
            return;
        }
        if let Ok(mut state) = self.registry.state.lock()
            && matches!(
                state.workers.get(&self.command_id),
                Some(DownloadWorkerSlot::Reserved)
            )
        {
            state.workers.remove(&self.command_id);
        }
    }
}

impl DownloadWorkersJoined {
    fn belongs_to(&self, registry: &DownloadWorkerRegistry) -> bool {
        Arc::ptr_eq(&self.registry_identity, &registry.identity)
    }

    const fn count(&self) -> usize {
        self.count
    }
}

impl GenerationWorkerReservation<'_, '_> {
    fn attach(
        mut self,
        worker: JoinHandle<()>,
        owner: GenerationWorkerOwner,
    ) -> Result<(), GenerationWorkerAttachError> {
        let lifecycle_worker_id = match self.registry.lifecycle.current_lease(&self.request_id) {
            Ok(Some(lease)) => lease.identity().sequence,
            Ok(None) => {
                return Err(GenerationWorkerAttachError {
                    failure: Box::new(IpcFailure::new(
                        "generation_worker_lifecycle_missing",
                        "the generation worker has no authoritative lifecycle reservation",
                        false,
                    )),
                    worker,
                    owner,
                });
            }
            Err(error) => {
                return Err(GenerationWorkerAttachError {
                    failure: Box::new(IpcFailure::new(
                        "generation_worker_lifecycle_failed",
                        error.to_string(),
                        false,
                    )),
                    worker,
                    owner,
                });
            }
        };
        if let Err(error) = self
            .registry
            .lifecycle
            .note_worker_started(lifecycle_worker_id)
        {
            return Err(GenerationWorkerAttachError {
                failure: Box::new(IpcFailure::new(
                    "generation_worker_lifecycle_failed",
                    error.to_string(),
                    false,
                )),
                worker,
                owner,
            });
        }
        let mut state = match self.registry.lock() {
            Ok(state) => state,
            Err(failure) => {
                let _ = self
                    .registry
                    .lifecycle
                    .note_worker_joined(lifecycle_worker_id);
                return Err(GenerationWorkerAttachError {
                    failure: Box::new(failure),
                    worker,
                    owner,
                });
            }
        };
        match state.workers.get_mut(&self.request_id) {
            Some(slot @ GenerationWorkerSlot::Reserved) => {
                *slot = GenerationWorkerSlot::Running {
                    worker,
                    owner,
                    lifecycle_worker_id,
                };
                self.attached = true;
                Ok(())
            }
            Some(GenerationWorkerSlot::Running { .. }) | None => {
                let _ = self
                    .registry
                    .lifecycle
                    .note_worker_joined(lifecycle_worker_id);
                Err(GenerationWorkerAttachError {
                    failure: Box::new(IpcFailure::new(
                        "generation_worker_state_changed",
                        "the desktop generation worker reservation changed before attachment",
                        false,
                    )),
                    worker,
                    owner,
                })
            }
        }
    }
}

impl Drop for GenerationWorkerReservation<'_, '_> {
    fn drop(&mut self) {
        if self.attached {
            return;
        }
        if let Ok(mut state) = self.registry.state.lock()
            && matches!(
                state.workers.get(&self.request_id),
                Some(GenerationWorkerSlot::Reserved)
            )
        {
            state.workers.remove(&self.request_id);
        }
    }
}

enum ModelLoadPlan {
    Ready(ModelCapabilitySummary),
    Inspect {
        selected_path: PathBuf,
        canonical_path: PathBuf,
        profile: LocalModelProfile,
    },
}

enum PolicyModelLoadPlan {
    Ready(ModelCapabilitySummary),
    Inspect {
        selected_path: PathBuf,
        canonical_path: PathBuf,
        profile: LocalModelProfile,
        expectation: PolicyWriterExpectation,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct PolicyWriterExpectation {
    profile_id: String,
    rank: u32,
    role: ModelRole,
    prompt_mode: PromptMode,
    model_sha256: BlobId,
    model_file_bytes: u64,
    projector_name: Option<String>,
    projector_sha256: Option<String>,
    projector_file_bytes: Option<u64>,
    maximum_context_tokens: Option<u32>,
}

// Automatic completion needs enough history for a manuscript prefix, not the
// model's entire trained window. Keeping this bound explicit also prevents a
// high-memory Mac from selecting a context whose native attention metadata
// exceeds the host admission budget.
const AUTOMATIC_WRITER_MAXIMUM_CONTEXT_TOKENS: u32 = 32_768;

#[derive(Clone, Debug, Eq, PartialEq)]
struct PolicyFileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

#[derive(Debug)]
struct VerifiedPolicyFile {
    canonical_path: PathBuf,
    identity: FileIdentityHandle,
    stamp: PolicyFileStamp,
}

#[derive(Debug)]
struct PolicyInspectionFailure {
    failure: IpcFailure,
    native_inspection_started: bool,
}

struct PreparedModelDownload {
    command_id: CommandId,
    request: GgufDownloadRequest,
    spec: ModelDownloadSpec,
}

#[derive(Debug)]
struct LlamaCancellation {
    handle: Arc<LlamaGenerationControl>,
}

impl BranchCancellation for LlamaCancellation {
    fn cancel_branch(&self, branch_id: BranchId) -> bool {
        self.handle.cancel_branch(branch_id)
    }
}

#[derive(Debug, Default)]
pub struct Builder {
    build_model_policy: BuildModelPolicy,
    app_local_data_root: Option<PathBuf>,
    isolate_model_discovery: bool,
    application_native_runtime: Option<Arc<NativeHostRuntime>>,
}

impl Builder {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_application_native_runtime(mut self, runtime: Arc<NativeHostRuntime>) -> Self {
        self.application_native_runtime = Some(runtime);
        self
    }

    #[must_use]
    pub fn with_build_model_policy(mut self, build_model_policy: BuildModelPolicy) -> Self {
        self.build_model_policy = build_model_policy;
        self
    }

    #[must_use]
    pub fn with_app_local_data_root(mut self, app_local_data_root: Option<PathBuf>) -> Self {
        self.app_local_data_root = app_local_data_root;
        self
    }

    #[must_use]
    pub fn with_isolated_model_discovery(mut self, isolate: bool) -> Self {
        self.isolate_model_discovery = isolate;
        self
    }

    // Keep the renderer authority surface as one explicit, auditable registry.
    #[allow(clippy::too_many_lines)]
    pub fn build<R: Runtime>(self) -> TauriPlugin<R> {
        let build_model_policy = self.build_model_policy;
        let app_local_data_root = self.app_local_data_root;
        let isolate_model_discovery = self.isolate_model_discovery;
        let application_native_runtime = self.application_native_runtime;
        PluginBuilder::new("loom")
            .register_uri_scheme_protocol(LOOM_ASSET_SCHEME, |context, request| {
                let Some(state) = context.app_handle().try_state::<PluginState>() else {
                    return empty_loom_asset_response(http::StatusCode::SERVICE_UNAVAILABLE);
                };
                loom_asset_protocol_response(&state, context.webview_label(), &request)
            })
            .register_uri_scheme_protocol(workspace_preview::SCHEME, |context, request| {
                let Some(state) = context.app_handle().try_state::<PluginState>() else {
                    return empty_loom_asset_response(http::StatusCode::SERVICE_UNAVAILABLE);
                };
                workspace_preview::response(&state, context.webview_label(), &request)
            })
            .invoke_handler(tauri::generate_handler![
                token_tree::token_tree_node,
                token_tree::token_tree_cancel,
                preferences::preferences_get,
                preferences::preferences_update,
                signal_request,
                cabal_network_get,
                cabal_network_set,
                cabal_snapshot,
                cabal_share,
                cabal_context_review,
                cabal_context_publish,
                cabal_join,
                cabal_open,
                cabal_workspace,
                cabal_edit,
                cabal_revoke,
                cabal_transfer_owner,
                cabal_recover,
                compute_host_snapshot,
                compute_grant,
                compute_revoke,
                compute_peer_offers,
                compute_job_prepare,
                compute_job_get,
                compute_jobs,
                compute_job_submit,
                compute_job_check,
                compute_job_cancel,
                project_open_default,
                project_prepare_open,
                project_prepare_open_path,
                workspace_owner::workspace_roots_get,
                workspace_owner::workspace_root_prepare,
                workspace_owner::workspace_root_remove,
                workspace_source_import::workspace_source_import_paths,
                workspace_source_import::workspace_source_import_choose,
                workspace_source_import::workspace_source_import_paste,
                workspace_source_import::workspace_source_import_cancel,
                project_drop_directories,
                project_commit_open,
                project_discard_open,
                project_close,
                project_current,
                project_recover,
                document_create,
                material_commands::material_list,
                material_references::material_resolve_reference,
                reference_diagnostics::document_reference_diagnostics,
                material_commands::material_read,
                material_media::pdf::material_pdf_page,
                material_commands::material_search,
                material_commands::material_read_evidence,
                material_commands::material_bind_attachment,
                material_commands::material_set_pinned,
                material_commands::material_rename,
                material_commands::material_remove,
                material_commands::material_add_library,
                material_commands::material_add_library_path,
                workspace_template_get,
                workspace_output::workspace_pane_output,
                workspace_output::workspace_document_resolve,
                workspace_references::workspace_reference_resolve,
                workspace_template_enable,
                audio_record_start,
                audio_record_stop,
                audio_synthesize,
                document_rename,
                document_delete,
                import_batch::import_text_sources,
                import_batch::attachment_import_batch_choose,
                workspace_copy::workspace_copy_files,
                workspace_copy::directory::workspace_copy_folder_choose,
                connected_imports::import_account_cancel,
                connected_imports::import_source_url,
                connected_imports::import_accounts,
                connected_imports::import_account_connect,
                connected_imports::import_account_disconnect,
                connected_imports::collections::collection_add,
                connected_imports::collections::collection_authorize,
                connected_imports::collections::collection_refresh,
                connected_imports::collections::collection_status,
                connected_imports::collections::collection_cancel,
                connected_imports::collections::collection_members,
                connected_imports::collections::collection_read_member,
                attachment_ingest,
                attachment_import_choose,
                attachment_import_paths,
                attachment_reveal_original,
                document_context_list,
                document_context_add,
                document_context_add_many,
                document_context_remove,
                document_context_text_get,
                document_context_text_set,
                document_context_snapshot_set,
                co_writer_list,
                co_writer_save,
                co_writer_apply,
                co_writer_delete,
                speech_input_capabilities,
                speech_input_record_start,
                speech_input_record_stop,
                speech_input_record_cancel,
                speech_input_status,
                speech_input_cancel,
                document_open,
                document_import_external,
                document_checkpoint,
                document_export_choose,
                document_reveal,
                document_draft_upsert,
                document_draft_clear,
                document_reconciliation_preview,
                document_reconcile_apply,
                inference_status,
                visual_ghost_rendered,
                build_model_policy_get,
                model_catalog_list,
                model_list,
                model_choose,
                model_load,
                model_load_catalog_candidate,
                model_load_policy_candidate,
                model_unload,
                model_download_start,
                model_download_cancel,
                model_download_status,
                model_download_list,
                completion_snapshot,
                branch_page,
                branch_get,
                branch_body,
                weave_status,
                weave_start,
                workspace_chat::workspace_chat_route,
                terminal_run,
                terminal_list,
                terminal_cancel,
                workspace_pane_run,
                workspace_pane_list,
                workspace_pane_cancel,
                terminal_recover,
                terminal_run_peer,
                shader_preview,
                generation_cancel,
                candidate_keep,
                candidate_promote,
                suggestions_set,
                focus_mode_set,
                application_close,
                application_close_abort,
                application_close_pending,
            ])
            .setup(move |app, _api| {
                let app_local_data_root = app_local_data_root
                    .clone()
                    .or_else(|| app.path().app_local_data_dir().ok());
                let mut state = PluginState::with_app_local_data_root_and_runtime(
                    app_local_data_root,
                    isolate_model_discovery,
                    build_model_policy,
                    application_native_runtime,
                );
                let inference_path = if isolate_model_discovery {
                    state
                        .app_local_data_root
                        .as_ref()
                        .map(|root| root.join(".loom.toml"))
                } else {
                    app.path()
                        .home_dir()
                        .ok()
                        .map(|home| home.join(".loom.toml"))
                };
                if let Some(path) = inference_path {
                    match inference::Service::read(&path) {
                        Ok(service) => state.inference = service,
                        Err(error) => eprintln!("Loom inference: {}", error.message),
                    }
                }
                state.emit_timing("native_plugin_ready");
                app.manage(state);
                signal::resume(app);
                Ok(())
            })
            .on_window_ready(|window| {
                if window.label() != "main" {
                    return;
                }
                let event_app = window.app_handle().clone();
                window.on_window_event(move |event| {
                    if let WindowEvent::CloseRequested { api, .. } = event
                        && !prepare_application_exit_request(&event_app)
                    {
                        api.prevent_close();
                        emit_application_close_request(&event_app);
                    }
                });
            })
            .on_event(|app, event| {
                if let RunEvent::Exit = event {
                    quiesce_unpreventable_runtime_exit(app);
                }
                if let RunEvent::MenuEvent(menu_event) = event {
                    handle_menu_event(app, menu_event.id().as_ref());
                }
                if let RunEvent::ExitRequested { api, .. } = event
                    && !prepare_application_exit_request(app)
                {
                    api.prevent_exit();
                    emit_application_close_request(app);
                }
            })
            .build()
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn inference_status(state: State<'_, PluginState>) -> inference::Status {
    state
        .inference
        .as_ref()
        .map_or_else(inference::Status::default, inference::Service::status)
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn visual_ghost_rendered(state: State<'_, PluginState>) {
    // Native stderr is the packaged acceptance timing stream. This command
    // accepts no renderer data, so timing cannot carry author content.
    state.emit_timing("visual_ghost_rendered");
}

fn handle_menu_event<R: Runtime>(app: &AppHandle<R>, menu_id: &str) {
    if menu_id == ARCHIVE_FRIENDS_MENU_ID {
        archive_friends::show_help(app);
        return;
    }
    if menu_id == APPLICATION_QUIT_MENU_ID {
        let _ = prepare_application_exit_request(app);
        emit_application_close_request(app);
        return;
    }
    if menu_id == REVERSE_COMPLETION_MENU_ID {
        let _ = app.emit(REVERSE_COMPLETION_EVENT, ());
        return;
    }
    if let Some(command) = file_menu_command(menu_id) {
        let _ = app.emit(FILE_COMMAND_EVENT, FileMenuCommandEvent { command });
    }
}

#[derive(Clone, Debug, Serialize)]
struct LoompadRecovery {
    snapshot_id: String,
    next_offset: u32,
    command_ids: Vec<String>,
}

#[derive(Clone, Debug, Serialize)]
pub struct IpcFailure {
    code: &'static str,
    message: String,
    retryable: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    retained_collection_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retained_collection_state: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    speculation_recovery: Option<Box<LoompadRecovery>>,
}

impl IpcFailure {
    fn new(code: &'static str, message: impl Into<String>, retryable: bool) -> Self {
        Self {
            code,
            message: message.into(),
            retryable,
            retained_collection_id: None,
            retained_collection_state: None,
            speculation_recovery: None,
        }
    }

    fn with_retained_collection(mut self, id: &str, state: &'static str) -> Self {
        self.retained_collection_id = Some(id.to_string());
        self.retained_collection_state = Some(state);
        self
    }

    fn attachment(error: &AttachmentStoreError) -> Self {
        let code = match error {
            AttachmentStoreError::Empty => "attachment_empty",
            AttachmentStoreError::TooLarge => "attachment_too_large",
            AttachmentStoreError::InvalidBase64 => "attachment_invalid_base64",
            AttachmentStoreError::UnsupportedImage => "attachment_unsupported_image",
            AttachmentStoreError::MediaTypeMismatch => "attachment_media_type_mismatch",
            AttachmentStoreError::MalformedImage => "attachment_malformed_image",
            AttachmentStoreError::ImageDimensionsExceeded { .. } => {
                "attachment_dimensions_exceeded"
            }
            AttachmentStoreError::ImageDecodeLimit { .. } => "attachment_decode_limit_exceeded",
            AttachmentStoreError::ProjectImageQuotaExceeded { .. } => {
                "attachment_project_quota_exceeded"
            }
            AttachmentStoreError::AssetDirectoryEntryLimit { .. } => {
                "attachment_asset_directory_too_large"
            }
            AttachmentStoreError::UnsafeAssetDirectory => "attachment_asset_directory_refused",
            AttachmentStoreError::UnsafeAssetPath => "attachment_asset_path_refused",
            AttachmentStoreError::DigestCollision => "attachment_digest_collision",
            AttachmentStoreError::DirectoryDurability(_) => "attachment_durability_unconfirmed",
            AttachmentStoreError::Io(_) => "attachment_storage_failed",
        };
        let retryable = matches!(
            error,
            AttachmentStoreError::DirectoryDurability(_) | AttachmentStoreError::Io(_)
        );
        Self::new(code, error.to_string(), retryable)
    }

    fn context_attachment(error: &ContextAttachmentError) -> Self {
        let code = match error {
            ContextAttachmentError::UnsafeSource => "attachment_source_refused",
            ContextAttachmentError::SourceSize => "attachment_size_refused",
            ContextAttachmentError::Processing(_) => "attachment_processing_failed",
            ContextAttachmentError::ContextLimit => "attachment_context_limit",
            ContextAttachmentError::ManualTextLimit => "attachment_context_text_limit",
            ContextAttachmentError::ContextInvalid => "attachment_context_invalid",
            ContextAttachmentError::Io(_) => "attachment_storage_failed",
            ContextAttachmentError::Json(_) => "attachment_metadata_invalid",
        };
        Self::new(
            code,
            error.to_string(),
            matches!(error, ContextAttachmentError::Io(_)),
        )
    }

    fn co_writer(error: &CoWriterError) -> Self {
        let code = match error {
            CoWriterError::InvalidName => "co_writer_invalid_name",
            CoWriterError::Empty => "co_writer_empty",
            CoWriterError::Limit => "co_writer_limit",
            CoWriterError::NotFound => "co_writer_not_found",
            CoWriterError::Invalid => "co_writer_store_invalid",
            CoWriterError::State => "co_writer_state_unavailable",
            CoWriterError::Context(_) => "co_writer_context_failed",
            CoWriterError::Io(_) => "co_writer_storage_failed",
            CoWriterError::Json(_) => "co_writer_metadata_invalid",
        };
        Self::new(
            code,
            error.to_string(),
            matches!(error, CoWriterError::Io(_) | CoWriterError::State),
        )
    }

    fn speech_input(error: &SpeechInputError) -> Self {
        let code = match error {
            SpeechInputError::Host(_) => "speech_host_failed",
            SpeechInputError::State => "speech_state_unavailable",
            SpeechInputError::Capacity => "speech_session_limit",
            SpeechInputError::NotFound => "speech_request_not_found",
            SpeechInputError::Scope => "speech_request_scope_mismatch",
            SpeechInputError::InvalidWav => "speech_invalid_wav",
            SpeechInputError::Microphone(_) => "microphone_capture_failed",
            SpeechInputError::RecordingNotFound => "microphone_recording_not_found",
            SpeechInputError::RecordingScope => "microphone_recording_scope_mismatch",
            SpeechInputError::Backend(_) => "speech_backend_failed",
            SpeechInputError::Unavailable(_) => "speech_backend_unavailable",
            SpeechInputError::Task(_) => "speech_worker_failed",
        };
        Self::new(
            code,
            error.to_string(),
            matches!(error, SpeechInputError::Host(_) | SpeechInputError::Task(_)),
        )
    }

    #[allow(clippy::needless_pass_by_value)]
    fn store(error: loom_store::StoreError) -> Self {
        use loom_store::StoreError;

        let code = match &error {
            StoreError::Vault(desktop_vault::VaultError::Locked) => "vault_locked",
            StoreError::Vault(desktop_vault::VaultError::Unsupported)
            | StoreError::UnsupportedStoragePlatform => "private_storage_unsupported",
            StoreError::Vault(_) => "private_storage_invalid",
            StoreError::EncryptionUnavailable => "vault_unavailable",
            StoreError::DocumentSnapshot(_) => "document_snapshot_error",
            StoreError::Io(_) => "filesystem_error",
            StoreError::Sqlite(_) => "database_error",
            StoreError::Json(_) => "manifest_json_error",
            StoreError::Document(_) => "document_projection_error",
            StoreError::NonUtf8Path(_) => "non_utf8_path",
            StoreError::UnsafeRelativePath(_) => "unsafe_relative_path",
            StoreError::SymbolicLink(_) => "symbolic_link_refused",
            StoreError::NotDirectory(_) => "not_a_directory",
            StoreError::FolderTooLarge { .. } => "writing_folder_too_large",
            StoreError::NotRegularFile(_) => "not_a_regular_file",
            StoreError::AlreadyInitialized(_) => "project_already_initialized",
            StoreError::ProjectAlreadyOpen(_) => "project_already_open",
            StoreError::NotAProject(_) => "not_a_loom_project",
            StoreError::UnsupportedFormat(_) => "unsupported_project_format",
            StoreError::UnsupportedSchema { .. } => "unsupported_project_schema",
            StoreError::InvalidProjectName { .. } => "invalid_project_name",
            StoreError::InvalidDocumentTitle { .. } => "invalid_document_title",
            StoreError::InvalidDocumentFileName { .. } => "invalid_document_file_name",
            StoreError::ReasonTooLong { .. } => "checkpoint_reason_too_long",
            StoreError::DocumentTooLarge { .. } => "document_too_large",
            StoreError::DocumentKindMismatch { .. } => "document_kind_mismatch",
            StoreError::VisibleFileConflict { .. } => "visible_file_conflict",
            StoreError::VisibleFileAlreadyExists(_) => "visible_file_already_exists",
            StoreError::DocumentAlreadyExists(_) => "document_already_exists",
            StoreError::UncheckpointedVisibleChange(_) => "external_file_change",
            StoreError::VisibleFileIdentityChanged(_) => "document_path_changed",
            StoreError::DocumentFileAuthorityMismatch => "stale_document_action",
            StoreError::DocumentExplicitlyDeleted(_) => "document_explicitly_deleted",
            StoreError::DocumentHasTransientDraft(_) => "document_has_transient_draft",
            StoreError::DocumentHasPendingOutbox(_) => "document_has_pending_projection",
            StoreError::DocumentLifecycleUncertain(_) => "document_lifecycle_uncertain",
            StoreError::UnsupportedDocumentLifecyclePlatform => "document_lifecycle_unsupported",
            StoreError::ExternalVisibleFileDeleted(_) => "external_file_deleted",
            StoreError::ExternalVisibleBlobMismatch { .. } => "external_file_conflict",
            StoreError::ExternalVisibleInvalidUtf8(_) => "external_file_invalid_utf8",
            StoreError::MissingBlob { .. } => "missing_content_blob",
            StoreError::UnregisteredBlob(_) => "unregistered_content_blob",
            StoreError::CorruptBlob { .. } => "corrupt_content_blob",
            StoreError::CorruptDatabase(_) => "corrupt_project_database",
            StoreError::NoActiveRevision(_) => "no_active_revision",
            StoreError::SourceRevisionMismatch { .. } => "source_revision_conflict",
            StoreError::SourceBlobMismatch { .. } => "source_blob_conflict",
            StoreError::ArtifactKindMismatch { .. } => "artifact_kind_mismatch",
            StoreError::ModelEnvironmentContentConflict { .. } => {
                "model_environment_content_conflict"
            }
            StoreError::GenerationRunNotFound(_) => "generation_run_not_found",
            StoreError::InvalidBranchPageLimit { .. } => "invalid_branch_page_limit",
            StoreError::InvalidBranchPageCursor => "invalid_branch_page_cursor",
            StoreError::InvalidBranchBodyLimit { .. } => "invalid_branch_body_limit",
            StoreError::BranchBodyTooLarge { .. } => "branch_body_too_large",
            StoreError::EmptyGenerationFamily => "empty_generation_family",
            StoreError::DuplicateGenerationRun(_) => "duplicate_generation_run",
            StoreError::DuplicateGenerationBranch(_) => "duplicate_generation_branch",
            StoreError::GenerationFamilySourceMismatch => "generation_family_source_mismatch",
            StoreError::CandidateNotFound(_) => "candidate_not_found",
            StoreError::LegacyCandidateNotAdmitted => "legacy_candidate_not_admitted",
            StoreError::GenerationAlreadyTerminal(_) => "generation_already_terminal",
            StoreError::CompletedGenerationRequiresCandidate => {
                "generation_terminal_candidate_required"
            }
            StoreError::CandidateReadyRequiresTerminalCandidate => {
                "candidate_ready_requires_terminal"
            }
            StoreError::GenerationProgressEventLimitExceeded { .. }
            | StoreError::GenerationProgressTextLimitExceeded { .. } => {
                "generation_progress_limit_exceeded"
            }
            StoreError::FailedGenerationRequiresError => "failed_generation_requires_error",
            StoreError::CriticCannotPromote => "critic_cannot_promote",
            StoreError::ModelRoleNotAssigned => "model_role_not_assigned",
            StoreError::InvalidAuthorityPolicy => "invalid_authority_policy",
            StoreError::InvalidGenerationRange => "invalid_generation_range",
            StoreError::NonCanonicalGeneratedText => "noncanonical_generated_text",
            StoreError::IdempotencyConflict { .. } => "idempotency_conflict",
            StoreError::ProvenancePayloadTooLarge { .. } => "provenance_payload_too_large",
            StoreError::EditDiffBudgetExceeded { .. } => "edit_diff_budget_exceeded",
            StoreError::RevisionSegmentLimitExceeded { .. } => "revision_segment_limit_exceeded",
            StoreError::TransientDraftVersionConflict { .. } => "transient_draft_version_conflict",
            StoreError::TransientDraftIdentityMismatch { .. } => {
                "transient_draft_identity_mismatch"
            }
        };
        let retryable = matches!(
            error,
            StoreError::ProjectAlreadyOpen(_)
                | StoreError::DocumentLifecycleUncertain(_)
                | StoreError::Vault(desktop_vault::VaultError::Locked)
        );
        Self::new(code, error.to_string(), retryable)
    }

    fn merge(error: &MergeError) -> Self {
        let code = match error {
            MergeError::HybridMetadataRequired => "hybrid_reconciliation_unsupported",
            MergeError::BudgetExceeded { .. } => "merge_budget_exceeded",
            MergeError::RangeTooLarge => "merge_range_too_large",
            MergeError::InvalidEditScript => "merge_invalid_edit_script",
        };
        Self::new(code, error.to_string(), false)
    }

    fn backend(error: &LlamaBackendError) -> Self {
        let retryable = matches!(error, LlamaBackendError::ResultTimeout);
        Self::new("local_model_error", error.to_string(), retryable)
    }

    fn generation_registry(error: &GenerationRegistryError) -> Self {
        let retryable = matches!(error, GenerationRegistryError::CapacityExceeded { .. });
        Self::new("generation_lifecycle_error", error.to_string(), retryable)
    }

    fn model_download_registry(error: &ModelDownloadRegistryError) -> Self {
        let (code, retryable) = match error {
            ModelDownloadRegistryError::IdempotencyConflict { .. } => {
                ("model_download_idempotency_conflict", false)
            }
            ModelDownloadRegistryError::ActiveCapacity { .. }
            | ModelDownloadRegistryError::RetainedCapacity { .. } => {
                ("model_download_capacity", true)
            }
            ModelDownloadRegistryError::NotFound(_) => ("model_download_not_found", false),
            ModelDownloadRegistryError::AlreadyTerminal(_) => {
                ("model_download_already_terminal", false)
            }
            ModelDownloadRegistryError::Poisoned => ("model_download_state_error", false),
        };
        Self::new(code, error.to_string(), retryable)
    }

    fn model_library(error: &ModelLibraryError) -> Self {
        let (code, retryable) = match error {
            ModelLibraryError::InvalidFileName => ("invalid_model_file_name", false),
        };
        Self::new(code, error.to_string(), retryable)
    }

    fn model_download_request(error: &DownloadError) -> Self {
        Self::new("invalid_model_download", error.to_string(), false)
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ProjectSnapshot {
    project_id: String,
    session_id: String,
    title: String,
    root: String,
    schema_version: u32,
    documents: Vec<DocumentSummary>,
    directories: Vec<String>,
    retained_output_document_ids: Vec<String>,
    folder_warnings: Vec<String>,
    pending_recovery: u64,
}

#[derive(Clone, Debug, Serialize)]
pub struct ProjectCloseReceipt {
    command_id: String,
    project_id: String,
    session_id: String,
    closed_at_unix_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct DocumentSummary {
    document_id: String,
    relative_path: String,
    title: String,
    kind: DocumentKind,
    revision_id: Option<String>,
    active_blob_id: Option<String>,
    word_count: usize,
    externally_modified: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct OpenDocument {
    summary: DocumentSummary,
    visible_blob_id: String,
    text: String,
    transient_draft: Option<TransientDraftSnapshot>,
}

#[derive(Clone, Debug, Serialize)]
pub struct TransientDraftSnapshot {
    document_id: String,
    source_revision_id: String,
    blob_id: String,
    version: String,
    kind: DocumentKind,
    text: String,
    updated_at_unix_ms: i64,
    replayed: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct TransientDraftWriteReceipt {
    document_id: String,
    source_revision_id: String,
    blob_id: String,
    version: String,
    kind: DocumentKind,
    updated_at_unix_ms: i64,
    replayed: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconciliationAppSource {
    Caller,
    TransientDraft,
    Base,
}

/// Exact, untruncated inputs and immutable identities for one bounded merge
/// preview. `external_text` is the canonical merge input;
/// `external_visible_text` is the exact UTF-8 text currently on disk and is
/// the value bound by `external_visible_blob_id`.
#[derive(Clone, Debug, Serialize)]
pub struct ReconciliationPreview {
    project_id: String,
    session_id: String,
    document_id: String,
    relative_path: String,
    kind: DocumentKind,
    active_revision_id: String,
    active_artifact_id: String,
    base_blob_id: String,
    app_blob_id: String,
    external_blob_id: String,
    external_visible_blob_id: String,
    base_text: String,
    app_text: String,
    external_text: String,
    external_visible_text: String,
    app_source: ReconciliationAppSource,
    draft_version: Option<String>,
    outcome: MergeOutcome,
}

#[derive(Clone, Debug, Serialize)]
pub struct Receipt {
    command_id: String,
    command_kind: String,
    project_id: String,
    schema_version: u32,
    source_revision_id: Option<String>,
    result_revision_id: Option<String>,
    result_blob_id: Option<String>,
    request_fingerprint: Option<String>,
    replayed: bool,
    visible_projection: Option<VisibleProjectionState>,
    artifact_ids: Vec<String>,
    completed_at_unix_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecoveryReport {
    recovered: usize,
    conflicts: Vec<String>,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Debug, Serialize)]
pub struct ModelCapabilitySummary {
    model_id: String,
    display_name: String,
    local: bool,
    loaded: bool,
    chat: bool,
    completion: bool,
    fill_in_middle: bool,
    output_tokens: bool,
    logprobs: bool,
    model_path: String,
    file_bytes: u64,
    header_verified: bool,
    architecture: Option<String>,
    context_tokens: Option<u32>,
    model_sha256: Option<String>,
    projector_present: Option<bool>,
    projector_sha256: Option<String>,
    media_kinds: Vec<&'static str>,
    /// A size-only policy hint. It is emitted only for uninspected discoveries.
    policy_candidate: Option<PolicyProfileSummary>,
    /// Exact policy identity after native inspection and digest agreement.
    policy_verified: Option<PolicyProfileSummary>,
    /// Compatibility alias for the first UI slice. New code uses
    /// `policy_verified.profile_id`.
    tested_profile: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
pub struct PolicyProfileSummary {
    profile_id: String,
    rank: u32,
}

#[derive(Clone, Debug, Serialize)]
pub struct ModelUnloadOutcome {
    model_id: Option<String>,
    resident_slot_released: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct BranchSnapshot {
    run_id: String,
    branch_id: String,
    weave_command_id: Option<String>,
    document_id: String,
    candidate_id: Option<String>,
    source_revision_id: String,
    target_start_byte: u64,
    target_end_byte: u64,
    text: String,
    output_blob_id: Option<String>,
    output_byte_len: Option<u64>,
    status: &'static str,
    seed: String,
    model_id: String,
    selection: Option<&'static str>,
    error: Option<String>,
    error_truncated: bool,
    created_at_unix_ms: i64,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct BranchCursorSnapshot {
    /// Decimal u64, preserved as text across the JavaScript boundary.
    sequence: String,
    run_id: String,
}

impl TryFrom<BranchCursorSnapshot> for BranchPageCursor {
    type Error = IpcFailure;

    fn try_from(cursor: BranchCursorSnapshot) -> Result<Self, Self::Error> {
        let sequence = cursor.sequence.parse::<u64>().map_err(|_| {
            IpcFailure::new(
                "invalid_branch_page_cursor",
                "branch cursor sequence is not a decimal u64",
                false,
            )
        })?;
        let run_id = cursor.run_id.parse::<GenerationRunId>().map_err(|_| {
            IpcFailure::new(
                "invalid_branch_page_cursor",
                "branch cursor run ID is not a valid ULID",
                false,
            )
        })?;
        Ok(Self { sequence, run_id })
    }
}

impl From<BranchPageCursor> for BranchCursorSnapshot {
    fn from(cursor: BranchPageCursor) -> Self {
        Self {
            sequence: cursor.sequence.to_string(),
            run_id: cursor.run_id.to_string(),
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct BranchSummarySnapshot {
    run_id: String,
    branch_id: String,
    weave_command_id: Option<String>,
    document_id: String,
    candidate_id: Option<String>,
    source_revision_id: String,
    target_start_byte: u64,
    target_end_byte: u64,
    output_blob_id: Option<String>,
    output_byte_len: Option<u64>,
    status: &'static str,
    seed: Option<String>,
    model_id: Option<String>,
    selection: Option<&'static str>,
    error: Option<String>,
    error_truncated: bool,
    created_at_unix_ms: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct BranchPageSnapshot {
    branches: Vec<BranchSummarySnapshot>,
    next_cursor: Option<BranchCursorSnapshot>,
    has_more: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompletionOperationBranchSnapshot {
    run_id: String,
    branch_id: String,
    partial_text: Option<CompletionPartialTextSnapshot>,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompletionPartialTextSnapshot {
    /// Decimal u64, preserved as text across the JavaScript boundary.
    sequence: String,
    /// Decimal u64, preserved as text across the JavaScript boundary.
    utf8_byte_len: String,
    text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompletionTerminalSnapshot {
    operation_id: String,
    attempt_id: String,
    /// Decimal u64, preserved as text across the JavaScript boundary.
    sequence: String,
    class: &'static str,
}

#[derive(Clone, Debug, Serialize)]
pub struct CompletionOperationSnapshot {
    request_id: String,
    attempt_id: String,
    /// Decimal u64, preserved as text across the JavaScript boundary.
    operation_sequence: String,
    phase: &'static str,
    cancellation_requested: bool,
    authoritative_terminal: Option<CompletionTerminalSnapshot>,
    final_projection: Option<CompletionTerminalSnapshot>,
    /// Decimal u64 values, preserved as text across the JavaScript boundary.
    progress_sequences: Vec<String>,
    branches: Vec<CompletionOperationBranchSnapshot>,
}

/// One identity-scoped, read-only join over the process-local supervisor and
/// durable store projections. It creates no lifecycle or persistence state.
#[derive(Clone, Debug, Serialize)]
pub struct CompletionSnapshot {
    project_id: String,
    session_id: String,
    document_id: String,
    active_operations: Vec<CompletionOperationSnapshot>,
    branches: Vec<BranchSummarySnapshot>,
    next_cursor: Option<BranchCursorSnapshot>,
    has_more: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct BranchBodySnapshot {
    run_id: String,
    branch_id: String,
    document_id: String,
    candidate_id: String,
    source_revision_id: String,
    target_start_byte: u64,
    target_end_byte: u64,
    seed: String,
    model_id: String,
    created_at_unix_ms: i64,
    output_blob_id: String,
    byte_len: u64,
    text: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct WeaveStarted {
    command_id: String,
    request_id: String,
    project_id: String,
    session_id: String,
    document_id: String,
    source_revision_id: String,
    exact_prompt_blob_id: String,
    speculation: Option<LoompadBatch>,
    branches: Vec<BranchSnapshot>,
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum WeavePolicySnapshot {
    AutomaticV2 {},
    AutomaticV3 {},
    AutomaticVisualV4 {},
    AutomaticVisualV5 {},
    LoompadV2 {
        sample_target: u32,
        batch_offset: u32,
    },
    LoompadVisualV3 {
        sample_target: u32,
        batch_offset: u32,
    },
    LoompadVisualV4 {
        sample_target: u32,
        batch_offset: u32,
    },
    ManualV2 {
        branch_count: u32,
        max_tokens: u32,
        temperature: f32,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum WeavePreset {
    LoompadV2,
    AutomaticProseV2,
    AutomaticVerseV2,
    ManualV2,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct ResolvedWeavePolicy {
    preset: WeavePreset,
    branch_count: u32,
    max_tokens: u32,
    temperature: f32,
}

#[derive(Debug, PartialEq)]
enum ValidatedWeavePolicy {
    AutomaticV2,
    AutomaticV3,
    AutomaticVisualV4,
    AutomaticVisualV5,
    LoompadV2 {
        sample_target: u32,
        batch_offset: u32,
    },
    LoompadVisualV3 {
        sample_target: u32,
        batch_offset: u32,
    },
    LoompadVisualV4 {
        sample_target: u32,
        batch_offset: u32,
    },
    ManualV2 {
        branch_count: u32,
        max_tokens: u32,
        temperature: f32,
    },
}

const AUTOMATIC_WEAVE_BRANCH_COUNT_V2: u32 = 4;
const AUTOMATIC_WEAVE_MAX_TOKENS_V2: u32 = 48;
const AUTOMATIC_WEAVE_TEMPERATURE_V2: f32 = 0.8;

#[derive(Clone, Debug, Serialize)]
struct DesktopLoomEvent {
    project_id: String,
    session_id: String,
    document_id: String,
    request_id: String,
    event: LoomEvent,
}

/// Opens the app-owned writing folder, creating its first empty manuscript on
/// first launch. The folder is still an ordinary Loom project; this command
/// merely removes file-management ceremony from the default authoring path.
#[tauri::command]
async fn project_open_default<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<ProjectSnapshot, IpcFailure> {
    ensure_application_running(&state, "a project session")?;
    let choice = reserve_project_choice(&state)?;
    let result = {
        let mut session = lock_session_internal(&state)?;
        if session.workspace.is_some() {
            workspace_owner::store_mut(&mut session)?;
            Ok(ProjectChoiceStore::Workspace)
        } else {
            drop(session);
            default_project_path(&state)
                .and_then(|path| open_or_initialize_default_project(&path))
                .map(ProjectChoiceStore::from)
        }
    };
    choice.finish(&app, result)
}

fn default_project_path(state: &PluginState) -> Result<PathBuf, IpcFailure> {
    state
        .app_local_data_root
        .as_deref()
        .map(|root| root.join(DEFAULT_PROJECT_DIRECTORY))
        .ok_or_else(|| {
            IpcFailure::new(
                "default_project_directory_unavailable",
                "the operating system did not provide an application data directory",
                true,
            )
        })
}

/// Hold a validated candidate separately from the live writing session. The
/// renderer closes that session only after the folder picker has succeeded.
#[tauri::command]
async fn project_prepare_open<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<Option<String>, IpcFailure> {
    let picker = reserve_folder_picker(&state)?;
    let path = choose_project_folder(&app)?;
    picker.finish(path)
}

/// A dropped or remembered workspace is prepared through the same lease and
/// shutdown boundary as a native folder choice. Its path is only a hint until
/// the ordinary directory and sidecar have been opened and validated again.
#[tauri::command]
async fn project_prepare_open_path(
    path: String,
    state: State<'_, PluginState>,
) -> Result<Option<String>, IpcFailure> {
    prepare_project_path(&state, &path)
}

/// Classify native drop hints without acquiring a store or reading file contents.
/// The subsequent prepared-open boundary revalidates each selected directory.
#[tauri::command]
async fn project_drop_directories(paths: Vec<String>) -> Result<Vec<String>, IpcFailure> {
    dropped_directories(paths)
}

fn dropped_directories(paths: Vec<String>) -> Result<Vec<String>, IpcFailure> {
    if paths.len() > 32 {
        return Err(IpcFailure::new(
            "workspace_drop_limit",
            "drop at most 32 paths at once",
            false,
        ));
    }
    // Validate the whole batch before filesystem access, including discarded files.
    if paths
        .iter()
        .any(|path| path.len() > 32_768 || path.contains('\0') || !Path::new(path).is_absolute())
    {
        return Err(IpcFailure::new(
            "selected_folder_unavailable",
            "dropped paths must be absolute local paths",
            false,
        ));
    }
    let mut directories = Vec::new();
    for path in paths {
        if !directories.contains(&path)
            && std::fs::metadata(&path).is_ok_and(|metadata| metadata.is_dir())
        {
            directories.push(path);
        }
    }
    Ok(directories)
}

fn prepare_project_path(state: &PluginState, path: &str) -> Result<Option<String>, IpcFailure> {
    if path.len() > 32_768 || path.contains('\0') || !Path::new(path).is_absolute() {
        return Err(IpcFailure::new(
            "selected_folder_unavailable",
            "the workspace needs an absolute local directory path",
            false,
        ));
    }
    reserve_folder_picker(state)?.finish(Some(PathBuf::from(path)))
}

struct FolderPickerReservation<'a> {
    state: &'a PluginState,
}

fn reserve_folder_picker(state: &PluginState) -> Result<FolderPickerReservation<'_>, IpcFailure> {
    let _admission = lock_application_admission(state, "a folder choice")?;
    state
        .folder_picker_open
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .map_err(|_| {
            IpcFailure::new(
                "folder_picker_open",
                "a folder chooser is already open",
                true,
            )
        })?;
    let picker = FolderPickerReservation { state };
    // A fresh choice also releases any candidate left by a renderer reload.
    lock_prepared_project(state)?.take();
    // No mutex crosses the native dialog: AppKit must remain free to service
    // quit/close events while the picker waits for its main-thread callbacks.
    Ok(picker)
}

impl FolderPickerReservation<'_> {
    fn finish(self, path: Option<PathBuf>) -> Result<Option<String>, IpcFailure> {
        if path.is_none() {
            return Ok(None);
        }
        // Shutdown may have started while the dialog was open. Re-establish
        // native admission before acquiring a candidate's store lease.
        let _admission = lock_application_admission(self.state, "a folder choice")?;
        prepare_project_folder(self.state, path)
    }
}

impl Drop for FolderPickerReservation<'_> {
    fn drop(&mut self) {
        self.state
            .folder_picker_open
            .store(false, Ordering::Release);
    }
}

fn prepare_project_folder(
    state: &PluginState,
    path: Option<PathBuf>,
) -> Result<Option<String>, IpcFailure> {
    let Some(path) = path else { return Ok(None) };
    let path = path
        .canonicalize()
        .map_err(|error| IpcFailure::new("selected_folder_unavailable", error.to_string(), true))?;
    let (workspace_session, workspace_revision) = {
        let mut session = lock_session(state)?;
        if let Some(current) = &session.store
            && current.root() == path
        {
            return Ok(None);
        }
        let owner_session = session.workspace.as_ref().map(|owner| owner.session_id);
        let revision = if owner_session.is_some() {
            let owner = workspace_owner::store_mut(&mut session)?;
            workspace_template::load_template(owner)?;
            workspace_roots::current_revision(owner)?
        } else {
            None
        };
        if session
            .workspace
            .as_ref()
            .is_some_and(|owner| owner.root == path)
        {
            let id = CommandId::new();
            snapshot_for(workspace_owner::store(&session)?, id)?;
            *lock_prepared_project(state)? = Some(PreparedProject {
                id,
                store: None,
                workspace_session: owner_session,
                workspace_revision: revision,
                granted_root: Some(workspace_roots::OWNER_ROOT_ID.into()),
            });
            return Ok(Some(id.to_string()));
        }
        (owner_session, revision)
    };
    let mut store = ProjectStore::open_folder(&path).map_err(IpcFailure::store)?;
    store
        .recover_interrupted_generations()
        .map_err(IpcFailure::store)?;
    store.record_open().map_err(IpcFailure::store)?;
    let id = CommandId::new();
    // Surface an unreadable catalogue before asking the renderer to save and
    // close the current writing. The commit reads a fresh handoff snapshot.
    snapshot_for(&store, id)?;
    *lock_prepared_project(state)? = Some(PreparedProject {
        id,
        store: Some(store),
        workspace_session,
        workspace_revision,
        granted_root: None,
    });
    Ok(Some(id.to_string()))
}

fn lock_prepared_project(
    state: &PluginState,
) -> Result<MutexGuard<'_, Option<PreparedProject>>, IpcFailure> {
    state.prepared_project.lock().map_err(|_| {
        IpcFailure::new(
            "prepared_project_poisoned",
            "the folder choice entered an invalid state; restart Loom",
            false,
        )
    })
}

enum ProjectChoiceStore {
    New(Box<ProjectStore>),
    Workspace,
}

impl From<ProjectStore> for ProjectChoiceStore {
    fn from(store: ProjectStore) -> Self {
        Self::New(Box::new(store))
    }
}

fn take_prepared_project(
    state: &PluginState,
    id: CommandId,
) -> Result<ProjectChoiceStore, IpcFailure> {
    let mut prepared = lock_prepared_project(state)?;
    if prepared
        .as_ref()
        .is_some_and(|candidate| candidate.id == id)
    {
        let candidate = prepared.take().expect("matching prepared project");
        drop(prepared);
        let mut session = lock_session_internal(state)?;
        if candidate.workspace_session != session.workspace.as_ref().map(|owner| owner.session_id) {
            return Err(IpcFailure::new(
                "workspace_changed",
                "Choose the folder again in this workspace.",
                false,
            ));
        }
        return if let Some(store) = candidate.store {
            if candidate.workspace_session.is_some() {
                let owner = workspace_owner::store_mut(&mut session)?;
                let private = workspace_owner::private_root(state)?;
                if let Some(id) = candidate.granted_root {
                    workspace_roots::validate_opened(owner, &id, &store, &private)?;
                } else {
                    workspace_roots::mount(owner, &store, &private, candidate.workspace_revision)?;
                }
            }
            Ok(store.into())
        } else {
            workspace_owner::store(&session)?;
            Ok(ProjectChoiceStore::Workspace)
        };
    }
    Err(IpcFailure::new(
        "prepared_project_expired",
        "choose the folder again; this folder choice is no longer available",
        true,
    ))
}

#[tauri::command]
async fn project_commit_open<R: Runtime>(
    preparation_id: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<ProjectSnapshot, IpcFailure> {
    let id = parse_command_id(&preparation_id)?;
    let choice = reserve_project_choice(&state)?;
    choice.finish(&app, take_prepared_project(&state, id))
}

#[tauri::command]
async fn project_discard_open(
    preparation_id: String,
    state: State<'_, PluginState>,
) -> Result<(), IpcFailure> {
    let id = parse_command_id(&preparation_id)?;
    let mut prepared = lock_prepared_project(&state)?;
    if prepared
        .as_ref()
        .is_some_and(|candidate| candidate.id == id)
    {
        prepared.take();
    }
    Ok(())
}

fn reserve_project_choice(state: &PluginState) -> Result<ProjectChoiceReservation<'_>, IpcFailure> {
    let application_admission = lock_application_admission(state, "a project session")?;
    let mut session = lock_session(state)?;
    if session.phase != SessionPhase::Closed {
        return Err(IpcFailure::new(
            "project_session_active",
            "close the current project or folder chooser before opening another",
            false,
        ));
    }
    session.phase = SessionPhase::Choosing;
    drop(session);
    Ok(ProjectChoiceReservation {
        state,
        _application_admission: application_admission,
        committed: false,
        pending_store: None,
    })
}

struct ProjectChoiceReservation<'a> {
    state: &'a PluginState,
    _application_admission: MutexGuard<'a, ApplicationPhase>,
    committed: bool,
    pending_store: Option<ProjectStore>,
}

impl ProjectChoiceReservation<'_> {
    fn finish<R: Runtime>(
        self,
        app: &AppHandle<R>,
        result: Result<impl Into<ProjectChoiceStore>, IpcFailure>,
    ) -> Result<ProjectSnapshot, IpcFailure> {
        self.finish_with_document_filesystem_watcher(result, |store, session_id| {
            DocumentFilesystemWatcher::start(
                app,
                store.root(),
                store.manifest().project_id.to_string(),
                session_id.to_string(),
            )
            .map(Some)
            .map_err(|_| {
                IpcFailure::new(
                    "document_filesystem_watcher_unavailable",
                    "Loom could not observe manuscript filesystem changes for this project",
                    true,
                )
            })
        })
    }

    fn finish_with_document_filesystem_watcher(
        mut self,
        result: Result<impl Into<ProjectChoiceStore>, IpcFailure>,
        start_watcher: impl FnOnce(
            &ProjectStore,
            CommandId,
        ) -> Result<Option<DocumentFilesystemWatcher>, IpcFailure>,
    ) -> Result<ProjectSnapshot, IpcFailure> {
        self.pending_store = Some(match result?.into() {
            ProjectChoiceStore::New(store) => *store,
            ProjectChoiceStore::Workspace => return self.finish_owner_with_watcher(start_watcher),
        });
        let store = self.pending_store.as_ref().expect("prepared store");
        let session_id = CommandId::new();
        let owner_watch_session = {
            let session = lock_session_internal(self.state)?;
            session.workspace.is_none().then(CommandId::new)
        };
        let document_filesystem_watcher =
            start_watcher(store, owner_watch_session.unwrap_or(session_id))?;
        // Establish observation before reading the handoff snapshot. The
        // renderer performs one coalesced refresh after attaching it, closing
        // the small interval in which correctly scoped early hints are still
        // rejected because no renderer session is attached yet.
        let snapshot = snapshot_for(store, session_id)?;
        let mut session = lock_session_internal(self.state)?;
        if session.phase != SessionPhase::Choosing {
            return Err(IpcFailure::new(
                "project_choice_state_changed",
                "the project chooser lost its reserved session",
                false,
            ));
        }
        self.state
            .speech_input
            .bind_scope(
                store.manifest().project_id.to_string(),
                session_id.to_string(),
            )
            .map_err(|error| IpcFailure::speech_input(&error))?;
        workspace_owner::establish(&mut session, store);
        if let Some(owner_session_id) = owner_watch_session {
            let owner = session.workspace.as_mut().expect("established owner");
            owner.session_id = owner_session_id;
            owner.filesystem_watcher = document_filesystem_watcher;
            session.document_filesystem_watcher = None;
        } else {
            session.document_filesystem_watcher = document_filesystem_watcher;
        }
        session.store = self.pending_store.take();
        session.active_session_id = Some(session_id);
        session.agency = AgencyGate::default();
        session.phase = SessionPhase::Open;
        drop(session);
        self.committed = true;
        Ok(snapshot)
    }

    #[cfg(test)]
    fn finish_without_document_filesystem_watcher(
        self,
        result: Result<impl Into<ProjectChoiceStore>, IpcFailure>,
    ) -> Result<ProjectSnapshot, IpcFailure> {
        self.finish_with_document_filesystem_watcher(result, |_store, _session_id| Ok(None))
    }

    fn finish_owner_with_watcher(
        mut self,
        start_watcher: impl FnOnce(
            &ProjectStore,
            CommandId,
        ) -> Result<Option<DocumentFilesystemWatcher>, IpcFailure>,
    ) -> Result<ProjectSnapshot, IpcFailure> {
        // Existing pane workers can keep using the parked owner during chooser
        // preparation. Hold the session lock only for this final borrowed read
        // and atomic activation; never move its store through pending_store.
        let mut session = lock_session_internal(self.state)?;
        if session.phase != SessionPhase::Choosing || session.store.is_some() {
            return Err(IpcFailure::new(
                "project_choice_state_changed",
                "The project chooser lost its reserved session.",
                false,
            ));
        }
        let owner = session.workspace.as_ref().ok_or_else(|| {
            IpcFailure::new("workspace_not_open", "Open a workspace first.", false)
        })?;
        let owner_session = owner.session_id;
        let store = workspace_owner::store(&session)?;
        let watcher = if owner.filesystem_watcher.is_none() {
            start_watcher(store, owner_session)?
        } else {
            None
        };
        let session_id = CommandId::new();
        let snapshot = snapshot_for(store, session_id)?;
        self.state
            .speech_input
            .bind_scope(
                store.manifest().project_id.to_string(),
                session_id.to_string(),
            )
            .map_err(|error| IpcFailure::speech_input(&error))?;
        if let Some(watcher) = watcher {
            session
                .workspace
                .as_mut()
                .expect("borrowed owner")
                .filesystem_watcher = Some(watcher);
        }
        session.store = Some(workspace_owner::take_parked(&mut session)?);
        session.document_filesystem_watcher = None;
        session.active_session_id = Some(session_id);
        session.agency = AgencyGate::default();
        session.phase = SessionPhase::Open;
        self.committed = true;
        Ok(snapshot)
    }
}

impl Drop for ProjectChoiceReservation<'_> {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        // Drop is the last line of defence for a cancelled/erroring/panicking
        // native chooser. Never leave a false Choosing latch that makes
        // project_current and close wait forever.
        let mut session = self
            .state
            .session
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(store) = self.pending_store.take() {
            workspace_owner::restore_parked(&mut session, store);
        }
        if session.phase == SessionPhase::Choosing {
            session.phase = SessionPhase::Closed;
        }
    }
}

fn choose_project_folder<R: Runtime>(app: &AppHandle<R>) -> Result<Option<PathBuf>, IpcFailure> {
    app.dialog()
        .file()
        .blocking_pick_folder()
        .map(|selected| {
            selected.into_path().map_err(|error| {
                IpcFailure::new(
                    "selected_folder_unavailable",
                    format!("the selected folder is not a local filesystem path: {error}"),
                    false,
                )
            })
        })
        .transpose()
}

fn choose_model_file<R: Runtime>(app: &AppHandle<R>) -> Result<Option<PathBuf>, IpcFailure> {
    app.dialog()
        .file()
        .add_filter("GGUF model", &["gguf"])
        .blocking_pick_file()
        .map(|selected| {
            selected.into_path().map_err(|error| {
                IpcFailure::new(
                    "selected_model_unavailable",
                    format!("the selected model is not a local filesystem path: {error}"),
                    false,
                )
            })
        })
        .transpose()
}

#[cfg(test)]
fn initialize_project(path: &Path, title: String) -> Result<ProjectStore, IpcFailure> {
    let (mut store, _) = ProjectStore::initialize(path, title).map_err(IpcFailure::store)?;
    ensure_default_document(&mut store)?;
    Ok(store)
}

fn open_or_initialize_default_project(path: &Path) -> Result<ProjectStore, IpcFailure> {
    loom_store::ensure_private_storage_supported().map_err(IpcFailure::store)?;
    if !path.join(".loom").try_exists().map_err(|error| {
        IpcFailure::new("default_project_inspection_failed", error.to_string(), true)
    })? {
        validate_default_document_candidate(path)?;
    }
    std::fs::create_dir_all(path).map_err(|error| {
        IpcFailure::new("default_project_creation_failed", error.to_string(), true)
    })?;
    let mut store = ProjectStore::open_folder(path).map_err(IpcFailure::store)?;

    // Settle an initialization/adoption transaction before deciding whether
    // the default document is absent. A registered document whose visible file
    // was later deleted is an external deletion, never permission to recreate
    // an empty file over the author's history.
    store.recover().map_err(IpcFailure::store)?;
    store
        .recover_interrupted_generations()
        .map_err(IpcFailure::store)?;
    ensure_default_document(&mut store)?;
    store.record_open().map_err(IpcFailure::store)?;
    Ok(store)
}

fn validate_default_document_candidate(path: &Path) -> Result<(), IpcFailure> {
    let visible = path.join(INITIAL_DOCUMENT);
    match std::fs::symlink_metadata(&visible) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(IpcFailure::new(
            "default_document_symlink",
            "Loom will not adopt an app-owned manuscript path that is a symbolic link",
            false,
        )),
        Ok(metadata) if metadata.is_file() => Ok(()),
        Ok(_) => Err(IpcFailure::new(
            "default_document_not_file",
            "the app-owned manuscript path exists but is not a regular file",
            false,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(IpcFailure::new(
            "default_document_inspection_failed",
            format!("the app-owned manuscript path could not be inspected: {error}"),
            true,
        )),
    }
}

fn ensure_default_document(store: &mut ProjectStore) -> Result<(), IpcFailure> {
    if store
        .has_registered_documents()
        .map_err(IpcFailure::store)?
    {
        // Initialization is one-shot. A renamed document stays renamed, and a
        // catalogue containing only tombstones is intentionally empty.
        return Ok(());
    }

    let visible = store.root().join(INITIAL_DOCUMENT);
    match std::fs::symlink_metadata(&visible) {
        Ok(metadata) if metadata.file_type().is_symlink() => Err(IpcFailure::new(
            "default_document_symlink",
            "Loom will not adopt an app-owned manuscript path that is a symbolic link",
            false,
        )),
        Ok(metadata) if metadata.is_file() => {
            store
                .adopt_visible_document_if_absent(
                    INITIAL_DOCUMENT,
                    DocumentKind::Prose,
                    "recover existing app-owned manuscript",
                )
                .map_err(IpcFailure::store)?;
            Ok(())
        }
        Ok(_) => Err(IpcFailure::new(
            "default_document_not_file",
            "the app-owned manuscript path exists but is not a regular file",
            false,
        )),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            store
                .create_document_if_absent(
                    INITIAL_DOCUMENT,
                    DocumentContent::Prose(String::new()),
                    "initial manuscript",
                )
                .map_err(IpcFailure::store)?;
            Ok(())
        }
        Err(error) => Err(IpcFailure::new(
            "default_document_inspection_failed",
            format!("the app-owned manuscript path could not be inspected: {error}"),
            true,
        )),
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn project_close(
    project_id: String,
    session_id: String,
    command_id: String,
    state: State<'_, PluginState>,
) -> Result<ProjectCloseReceipt, IpcFailure> {
    let command_id = command_id.parse::<CommandId>().map_err(|_| {
        IpcFailure::new(
            "invalid_command_id",
            "close command ID is not a valid ULID",
            false,
        )
    })?;
    close_project_with_wait(
        &state,
        project_id,
        session_id,
        command_id,
        PROJECT_CLOSE_GENERATION_WAIT,
    )
}

// Keep the close ordering visible in one routine: revoke authority, cancel,
// drain, repair, close, and only then release the session.
#[allow(clippy::too_many_lines)]
fn close_project_with_wait(
    state: &PluginState,
    project_id: String,
    session_id: String,
    command_id: CommandId,
    generation_wait: Duration,
) -> Result<ProjectCloseReceipt, IpcFailure> {
    let _audio = state.audio_capture.close_guard()?;
    let (typed_project_id, typed_session_id) = {
        let mut session = lock_session_internal(state)?;
        if session.phase == SessionPhase::Closed {
            if let Some(receipt) = &session.last_close
                && receipt.command_id == command_id.to_string()
                && receipt.project_id == project_id
                && receipt.session_id == session_id
            {
                return Ok(receipt.clone());
            }
            return Err(IpcFailure::new(
                "project_not_open",
                "the requested project session is not open",
                false,
            ));
        }
        require_bound_store(&mut session, &project_id, &session_id)?;
        let typed_project_id = session
            .store
            .as_ref()
            .ok_or_else(|| IpcFailure::new("project_not_open", "open a Loom project first", false))?
            .manifest()
            .project_id;
        let typed_session_id = session.active_session_id.ok_or_else(|| {
            IpcFailure::new(
                "corrupt_project_session",
                "the live project session is missing its session ID",
                false,
            )
        })?;
        // Admission and route reservation use this same session mutex. Once
        // these flags change, an admitted family is either already visible to
        // the registry below or it cannot reserve routes at all.
        session.agency.set_automation_enabled(false);
        session.agency.set_focus_mode(true);
        (typed_project_id, typed_session_id)
    };

    archive_friends::drain(state, generation_wait)?;
    state.imports.revoke_session(&session_id);
    state.previews.revoke_session(&session_id);

    tauri::async_runtime::block_on(state.speech_input.cancel_scope(&project_id, &session_id))
        .map_err(|error| IpcFailure::speech_input(&error))?;
    cancel_and_drain_generation_session(
        state,
        typed_project_id,
        typed_session_id,
        generation_wait,
    )?;

    state.imports.drain_session(&session_id)?;
    state.previews.drain_session(&session_id)?;
    let mut session = lock_session_internal(state)?;
    if session.phase == SessionPhase::Closed {
        if let Some(receipt) = &session.last_close
            && receipt.command_id == command_id.to_string()
            && receipt.project_id == project_id
            && receipt.session_id == session_id
        {
            return Ok(receipt.clone());
        }
        return Err(IpcFailure::new(
            "project_not_open",
            "the requested project session is not open",
            false,
        ));
    }
    require_bound_store(&mut session, &project_id, &session_id)?;
    if session.active_session_id != Some(typed_session_id)
        || session
            .store
            .as_ref()
            .is_none_or(|store| store.manifest().project_id != typed_project_id)
    {
        return Err(IpcFailure::new(
            "stale_project_session",
            "the project session changed while Loom cancelled its active strands",
            false,
        ));
    }
    let receipt = ProjectCloseReceipt {
        command_id: command_id.to_string(),
        project_id,
        session_id,
        closed_at_unix_ms: now_unix_ms(),
    };
    let document_filesystem_watcher = session.document_filesystem_watcher.take();
    workspace_owner::park_active(&mut session);
    session.active_session_id = None;
    session.agency = AgencyGate::default();
    session.phase = SessionPhase::Closed;
    session.last_close = Some(receipt.clone());
    drop(session);
    // The callback carries the closed session identity, so even an event
    // already queued by the backend is rejected by the renderer. Drop the OS
    // watcher outside the session mutex in case backend shutdown blocks.
    drop(document_filesystem_watcher);
    Ok(receipt)
}

fn cancel_and_drain_generation_session(
    state: &PluginState,
    project_id: ProjectId,
    session_id: CommandId,
    wait: Duration,
) -> Result<(), IpcFailure> {
    state
        .generations
        .cancel_session(project_id, session_id)
        .map_err(|error| IpcFailure::generation_registry(&error))?;
    let mut generation_idle = state
        .generations
        .wait_for_session_idle(project_id, session_id, wait)
        .map_err(|error| IpcFailure::generation_registry(&error))?;
    if !generation_idle {
        let failures = state
            .generations
            .terminal_persistence_failures(project_id, session_id)
            .map_err(|error| IpcFailure::generation_registry(&error))?;
        for failure in failures {
            terminalize_open_runs(state, &failure.identity, &failure.runs, &failure.error)
                .and_then(|_| {
                    release_family_after_terminal_persistence(
                        state,
                        &failure.identity,
                        &failure.runs,
                        GenerationTerminalClass::Cancelled,
                    )
                })
                .map_err(|error| {
                    IpcFailure::new(
                        "generation_terminal_persistence_failed",
                        format!(
                            "Loom could not preserve a terminal record before closing: {}",
                            error.message
                        ),
                        true,
                    )
                })?;
        }
        generation_idle = state
            .generations
            .wait_for_session_idle(project_id, session_id, Duration::ZERO)
            .map_err(|error| IpcFailure::generation_registry(&error))?;
    }
    if !generation_idle {
        return Err(IpcFailure::new(
            "generation_cancellation_in_progress",
            "Loom requested cancellation and is still preserving terminal generation evidence; retry the same close command shortly",
            true,
        ));
    }
    Ok(())
}

#[tauri::command]
async fn project_current(state: State<'_, PluginState>) -> Result<ProjectSnapshot, IpcFailure> {
    let mut session = lock_session(&state)?;
    if session.phase == SessionPhase::Closed {
        return Err(IpcFailure::new(
            "project_not_open",
            "there is no live native project session to reattach",
            false,
        ));
    }
    if session.phase != SessionPhase::Open {
        return Err(IpcFailure::new(
            "project_transition_in_progress",
            "the native project chooser or close transition is still settling",
            true,
        ));
    }
    let session_id = session.active_session_id.ok_or_else(|| {
        IpcFailure::new(
            "corrupt_project_session",
            "the live project session is missing its session ID",
            false,
        )
    })?;
    let store = session.store.as_mut().ok_or_else(|| {
        IpcFailure::new(
            "corrupt_project_session",
            "the live project session is missing its store",
            false,
        )
    })?;
    store
        .reconcile_document_lifecycle()
        .map_err(IpcFailure::store)?;
    store.discover_documents().map_err(IpcFailure::store)?;
    snapshot_for(store, session_id)
}

#[tauri::command]
async fn project_recover(
    project_id: String,
    session_id: String,
    state: State<'_, PluginState>,
) -> Result<RecoveryReport, IpcFailure> {
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let report = store.recover().map_err(IpcFailure::store)?;
    Ok(RecoveryReport {
        recovered: report.applied + report.already_applied,
        conflicts: report
            .conflicts
            .into_iter()
            .map(|conflict| conflict.relative_path)
            .collect(),
    })
}

#[tauri::command]
async fn document_create(
    project_id: String,
    session_id: String,
    state: State<'_, PluginState>,
) -> Result<ProjectSnapshot, IpcFailure> {
    let mut session = lock_session(&state)?;
    let active_session_id = session.active_session_id.ok_or_else(|| {
        IpcFailure::new(
            "corrupt_project_session",
            "the live project session is missing its session ID",
            false,
        )
    })?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    create_untitled_document(store)?;
    snapshot_for(store, active_session_id)
}

#[tauri::command]
async fn document_rename(
    project_id: String,
    session_id: String,
    document_id: String,
    expected_revision_id: String,
    expected_blob_id: String,
    title: String,
    state: State<'_, PluginState>,
) -> Result<DocumentSummary, IpcFailure> {
    let _application_admission = lock_application_admission(&state, "a document rename")?;
    let identity =
        parse_document_action_identity(&document_id, &expected_revision_id, &expected_blob_id)?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    rename_registered_document(store, identity, &title)
}

#[tauri::command]
async fn document_delete(
    project_id: String,
    session_id: String,
    document_id: String,
    expected_revision_id: String,
    expected_blob_id: String,
    command_id: String,
    state: State<'_, PluginState>,
) -> Result<ProjectSnapshot, IpcFailure> {
    let _application_admission = lock_application_admission(&state, "a document deletion")?;
    let identity =
        parse_document_action_identity(&document_id, &expected_revision_id, &expected_blob_id)?;
    let command_id = command_id.parse::<CommandId>().map_err(|_| {
        IpcFailure::new(
            "invalid_command_id",
            "the document deletion command ID is invalid",
            false,
        )
    })?;
    let mut session = lock_session(&state)?;
    let active_session_id = session.active_session_id.ok_or_else(|| {
        IpcFailure::new(
            "corrupt_project_session",
            "the live project session is missing its session ID",
            false,
        )
    })?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    delete_registered_document(store, active_session_id, command_id, identity)
}

#[tauri::command]
async fn attachment_ingest(
    project_id: String,
    session_id: String,
    media_type: String,
    encoded: String,
    state: State<'_, PluginState>,
) -> Result<StoredImageAsset, IpcFailure> {
    ingest_image_attachment_for_session(&state, &project_id, &session_id, &media_type, &encoded)
}

#[tauri::command]
async fn attachment_import_paths(
    project_id: String,
    session_id: String,
    operation_id: String,
    paths: Vec<String>,
    state: State<'_, PluginState>,
) -> Result<import_batch::ImportBatch, IpcFailure> {
    let operation =
        import_jobs::ImportOperation::reserve(&state, &project_id, &session_id, &operation_id)?;
    import_batch::import_paths(&operation, &state, paths).await
}

#[tauri::command]
async fn attachment_import_choose<R: Runtime>(
    project_id: String,
    session_id: String,
    operation_id: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<import_batch::ImportBatch, IpcFailure> {
    let operation =
        import_jobs::ImportOperation::reserve(&state, &project_id, &session_id, &operation_id)?;
    let selected = app
        .dialog()
        .file()
        .blocking_pick_files()
        .unwrap_or_default();
    let paths = selected
        .into_iter()
        .map(|selected| {
            selected
                .into_path()
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(|error| {
                    IpcFailure::new("selected_attachment_unavailable", error.to_string(), false)
                })
        })
        .collect::<Result<Vec<_>, _>>()?;
    import_batch::import_paths(&operation, &state, paths).await
}

fn bind_context_media_tokens(
    mut snapshot: DocumentContextSnapshot,
    project_id: &str,
    session_id: &str,
    document_id: &str,
) -> Result<DocumentContextSnapshot, IpcFailure> {
    let project_id = project_id
        .parse::<ProjectId>()
        .map_err(|_| IpcFailure::new("invalid_project_id", "the project ID is invalid", false))?;
    let session_id = session_id.parse::<CommandId>().map_err(|_| {
        IpcFailure::new(
            "invalid_session_id",
            "the project session ID is invalid",
            false,
        )
    })?;
    let document_id = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    for attachment in &mut snapshot.attachments {
        for media in &mut attachment.media {
            media.preview_token = loom_context_media_token(
                project_id,
                session_id,
                document_id,
                &attachment.id,
                &media.sha256,
            );
            if media.preview_token.is_none() {
                return Err(IpcFailure::new(
                    "attachment_context_invalid",
                    "the selected context media identity is invalid",
                    false,
                ));
            }
        }
    }
    Ok(snapshot)
}

#[tauri::command]
async fn document_context_list(
    project_id: String,
    session_id: String,
    document_id: String,
    state: State<'_, PluginState>,
) -> Result<DocumentContextSnapshot, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let snapshot = document_context_snapshot(store.root(), &document_id)
        .map_err(|error| IpcFailure::context_attachment(&error))?;
    bind_context_media_tokens(snapshot, &project_id, &session_id, &document_id)
}

#[tauri::command]
async fn document_context_add(
    project_id: String,
    session_id: String,
    document_id: String,
    attachment_id: String,
    state: State<'_, PluginState>,
) -> Result<DocumentContextSnapshot, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    let _application_admission = lock_application_admission(&state, "document context update")?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let snapshot = add_document_context_snapshot(store.root(), &document_id, &[attachment_id])
        .map_err(|error| IpcFailure::context_attachment(&error))?;
    bind_context_media_tokens(snapshot, &project_id, &session_id, &document_id)
}

#[tauri::command]
async fn document_context_add_many(
    project_id: String,
    session_id: String,
    document_id: String,
    attachment_ids: Vec<String>,
    state: State<'_, PluginState>,
) -> Result<DocumentContextSnapshot, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    if attachment_ids.len() > 16 {
        return Err(IpcFailure::new(
            "attachment_transfer_limit",
            "attach at most 16 files at once",
            false,
        ));
    }
    let _application_admission = lock_application_admission(&state, "document context update")?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let snapshot = add_document_context_snapshot(store.root(), &document_id, &attachment_ids)
        .map_err(|error| IpcFailure::context_attachment(&error))?;
    bind_context_media_tokens(snapshot, &project_id, &session_id, &document_id)
}

#[tauri::command]
async fn document_context_remove(
    project_id: String,
    session_id: String,
    document_id: String,
    attachment_id: String,
    state: State<'_, PluginState>,
) -> Result<DocumentContextSnapshot, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    let _application_admission = lock_application_admission(&state, "document context update")?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let snapshot = remove_document_context_snapshot(store.root(), &document_id, &attachment_id)
        .map_err(|error| IpcFailure::context_attachment(&error))?;
    bind_context_media_tokens(snapshot, &project_id, &session_id, &document_id)
}

#[tauri::command]
async fn document_context_text_get(
    project_id: String,
    session_id: String,
    document_id: String,
    state: State<'_, PluginState>,
) -> Result<String, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    document_context_snapshot(store.root(), &document_id)
        .map(|snapshot| snapshot.markdown)
        .map_err(|error| IpcFailure::context_attachment(&error))
}

#[tauri::command]
async fn document_context_text_set(
    project_id: String,
    session_id: String,
    document_id: String,
    text: String,
    state: State<'_, PluginState>,
) -> Result<String, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    let _application_admission = lock_application_admission(&state, "document context update")?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let attachment_ids = document_context_snapshot(store.root(), &document_id)
        .map_err(|error| IpcFailure::context_attachment(&error))?
        .attachments
        .into_iter()
        .map(|attachment| attachment.id)
        .collect::<Vec<_>>();
    set_document_context_snapshot(store.root(), &document_id, &text, &attachment_ids)
        .map(|snapshot| snapshot.markdown)
        .map_err(|error| IpcFailure::context_attachment(&error))
}

#[tauri::command]
async fn document_context_snapshot_set(
    project_id: String,
    session_id: String,
    document_id: String,
    markdown: String,
    attachment_ids: Vec<String>,
    materials: Option<Vec<context_attachments::ContextMaterial>>,
    state: State<'_, PluginState>,
) -> Result<DocumentContextSnapshot, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    let _application_admission = lock_application_admission(&state, "document context update")?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let snapshot = context_attachments::set_document_context_snapshot_with_materials(
        store.root(),
        &document_id,
        &markdown,
        &attachment_ids,
        materials.as_deref(),
    )
    .map_err(|error| IpcFailure::context_attachment(&error))?;
    bind_context_media_tokens(snapshot, &project_id, &session_id, &document_id)
}

#[tauri::command]
async fn co_writer_list(
    project_id: String,
    session_id: String,
    state: State<'_, PluginState>,
) -> Result<Vec<CoWriterSummary>, IpcFailure> {
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    list_co_writers(store.root()).map_err(|error| IpcFailure::co_writer(&error))
}

#[tauri::command]
async fn co_writer_save(
    project_id: String,
    session_id: String,
    document_id: String,
    name: String,
    state: State<'_, PluginState>,
) -> Result<CoWriterSummary, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    let _application_admission = lock_application_admission(&state, "co-writer update")?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    save_co_writer(store.root(), &document_id, &name, now_unix_ms())
        .map_err(|error| IpcFailure::co_writer(&error))
}

#[tauri::command]
async fn co_writer_apply(
    project_id: String,
    session_id: String,
    document_id: String,
    profile_id: String,
    state: State<'_, PluginState>,
) -> Result<DocumentContextSnapshot, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    let _application_admission = lock_application_admission(&state, "co-writer selection")?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let snapshot = apply_co_writer(store.root(), &document_id, &profile_id)
        .map_err(|error| IpcFailure::co_writer(&error))?;
    bind_context_media_tokens(snapshot, &project_id, &session_id, &document_id)
}

#[tauri::command]
async fn co_writer_delete(
    project_id: String,
    session_id: String,
    profile_id: String,
    state: State<'_, PluginState>,
) -> Result<Vec<CoWriterSummary>, IpcFailure> {
    let _application_admission = lock_application_admission(&state, "co-writer update")?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    delete_co_writer(store.root(), &profile_id).map_err(|error| IpcFailure::co_writer(&error))
}

#[tauri::command]
async fn speech_input_capabilities(
    project_id: String,
    session_id: String,
    state: State<'_, PluginState>,
) -> Result<SpeechHostStatus, IpcFailure> {
    {
        let mut session = lock_session(&state)?;
        let _ = require_bound_store(&mut session, &project_id, &session_id)?;
    }
    state
        .speech_input
        .capability_status()
        .await
        .map_err(|error| IpcFailure::speech_input(&error))
}

#[tauri::command]
async fn speech_input_record_start(
    project_id: String,
    session_id: String,
    document_id: String,
    target: SpeechInputTarget,
    state: State<'_, PluginState>,
) -> Result<SpeechRecordingSnapshot, IpcFailure> {
    let _ = document_id
        .parse::<DocumentId>()
        .map_err(|_| IpcFailure::new("invalid_document_id", "the document ID is invalid", false))?;
    {
        let _application_admission = lock_application_admission(&state, "speech input")?;
        let mut session = lock_session(&state)?;
        let _ = require_bound_store(&mut session, &project_id, &session_id)?;
    }
    let recording = state
        .speech_input
        .record_start(project_id.clone(), session_id.clone(), document_id, target)
        .await
        .map_err(|error| IpcFailure::speech_input(&error))?;
    let authority = (|| {
        let _application_admission = lock_application_admission(&state, "speech input")?;
        let mut session = lock_session(&state)?;
        let _ = require_bound_store(&mut session, &project_id, &session_id)?;
        Ok::<(), IpcFailure>(())
    })();
    if let Err(error) = authority {
        let _ = state
            .speech_input
            .record_cancel(&project_id, &session_id, &recording.recording_id)
            .await;
        return Err(error);
    }
    Ok(recording)
}

#[tauri::command]
async fn speech_input_record_stop(
    project_id: String,
    session_id: String,
    recording_id: String,
    state: State<'_, PluginState>,
) -> Result<SpeechInputSnapshot, IpcFailure> {
    {
        let _application_admission = lock_application_admission(&state, "speech input")?;
        let mut session = lock_session(&state)?;
        let _ = require_bound_store(&mut session, &project_id, &session_id)?;
    }
    state
        .speech_input
        .record_stop(&project_id, &session_id, &recording_id)
        .await
        .map_err(|error| IpcFailure::speech_input(&error))
}

#[tauri::command]
async fn speech_input_record_cancel(
    project_id: String,
    session_id: String,
    recording_id: String,
    state: State<'_, PluginState>,
) -> Result<SpeechRecordingSnapshot, IpcFailure> {
    {
        let mut session = lock_session(&state)?;
        let _ = require_bound_store(&mut session, &project_id, &session_id)?;
    }
    state
        .speech_input
        .record_cancel(&project_id, &session_id, &recording_id)
        .await
        .map_err(|error| IpcFailure::speech_input(&error))
}

#[tauri::command]
async fn speech_input_status(
    project_id: String,
    session_id: String,
    request_id: String,
    state: State<'_, PluginState>,
) -> Result<SpeechInputSnapshot, IpcFailure> {
    {
        let mut session = lock_session(&state)?;
        let _ = require_bound_store(&mut session, &project_id, &session_id)?;
    }
    state
        .speech_input
        .status(&project_id, &session_id, &request_id)
        .await
        .map_err(|error| IpcFailure::speech_input(&error))
}

#[tauri::command]
async fn speech_input_cancel(
    project_id: String,
    session_id: String,
    request_id: String,
    state: State<'_, PluginState>,
) -> Result<SpeechInputSnapshot, IpcFailure> {
    {
        let mut session = lock_session(&state)?;
        let _ = require_bound_store(&mut session, &project_id, &session_id)?;
    }
    state
        .speech_input
        .cancel(&project_id, &session_id, &request_id)
        .await
        .map_err(|error| IpcFailure::speech_input(&error))
}

fn ingest_image_attachment_for_session(
    state: &PluginState,
    project_id: &str,
    session_id: &str,
    media_type: &str,
    encoded: &str,
) -> Result<StoredImageAsset, IpcFailure> {
    ingest_image_attachment_for_session_with(
        state,
        project_id,
        session_id,
        media_type,
        encoded,
        store_image_asset,
    )
}

fn ingest_image_attachment_for_session_with(
    state: &PluginState,
    project_id: &str,
    session_id: &str,
    media_type: &str,
    encoded: &str,
    store: impl FnOnce(&Path, &str, &str) -> Result<StoredImageAsset, AttachmentStoreError>,
) -> Result<StoredImageAsset, IpcFailure> {
    // Closing must wait for the synchronous storage operation, but ordinary
    // document/session commands need not wait for bounded decode and I/O.
    let _application_admission = lock_application_admission(state, "an image attachment")?;
    let project_root = {
        let mut session = lock_session(state)?;
        require_bound_store(&mut session, project_id, session_id)?
            .root()
            .to_path_buf()
    };
    let stored = store(&project_root, media_type, encoded)
        .map_err(|error| IpcFailure::attachment(&error))?;
    let mut session = lock_session(state)?;
    let rebound = require_bound_store(&mut session, project_id, session_id)?;
    if rebound.root() != project_root {
        return Err(IpcFailure::new(
            "project_identity_mismatch",
            "the image attachment target changed while its bytes were being stored",
            true,
        ));
    }
    Ok(stored)
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LoomAssetRequest {
    project_id: ProjectId,
    session_id: CommandId,
    document_id: DocumentId,
    file_name: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LoomAssetAuthority {
    project_id: ProjectId,
    session_id: CommandId,
    project_root: PathBuf,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LoomContextMediaRequest {
    project_id: ProjectId,
    session_id: CommandId,
    document_id: DocumentId,
    attachment_id: String,
    media_sha256: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct LoadedProtocolAsset {
    bytes: Vec<u8>,
    media_type: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LoomAssetReadFailure {
    NotFound,
    Unavailable,
}

fn loom_asset_token(
    project_id: ProjectId,
    session_id: CommandId,
    document_id: DocumentId,
    file_name: &str,
) -> Option<String> {
    if !is_canonical_image_asset_file_name(file_name) {
        return None;
    }
    Some(format!(
        "{LOOM_ASSET_TOKEN_VERSION}-{project_id}-{session_id}-{document_id}-{file_name}"
    ))
}

fn loom_context_media_token(
    project_id: ProjectId,
    session_id: CommandId,
    document_id: DocumentId,
    attachment_id: &str,
    media_sha256: &str,
) -> Option<String> {
    let valid_digest = |value: &str| {
        value.len() == 64
            && value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    };
    if !valid_digest(attachment_id) || !valid_digest(media_sha256) {
        return None;
    }
    Some(format!(
        "{LOOM_CONTEXT_MEDIA_TOKEN_VERSION}-{project_id}-{session_id}-{document_id}-{attachment_id}-{media_sha256}"
    ))
}

fn parse_loom_context_media_uri(uri: &http::Uri) -> Option<LoomContextMediaRequest> {
    let canonical_origin = matches!(
        (
            uri.scheme_str(),
            uri.authority().map(http::uri::Authority::as_str)
        ),
        (Some(LOOM_ASSET_SCHEME), Some("localhost")) | (Some("http"), Some("loom-asset.localhost"))
    );
    if !canonical_origin || uri.query().is_some() {
        return None;
    }
    let token = uri.path().strip_prefix('/')?;
    if token.contains('/') || !token.is_ascii() || token.contains('%') {
        return None;
    }
    let mut parts = token.split('-');
    if parts.next()? != LOOM_CONTEXT_MEDIA_TOKEN_VERSION {
        return None;
    }
    let project_id = parts.next()?.parse::<ProjectId>().ok()?;
    let session_id = parts.next()?.parse::<CommandId>().ok()?;
    let document_id = parts.next()?.parse::<DocumentId>().ok()?;
    let attachment_id = parts.next()?.to_owned();
    let media_sha256 = parts.next()?.to_owned();
    if parts.next().is_some()
        || loom_context_media_token(
            project_id,
            session_id,
            document_id,
            &attachment_id,
            &media_sha256,
        )
        .as_deref()
            != Some(token)
    {
        return None;
    }
    Some(LoomContextMediaRequest {
        project_id,
        session_id,
        document_id,
        attachment_id,
        media_sha256,
    })
}

fn parse_loom_asset_uri(uri: &http::Uri) -> Option<LoomAssetRequest> {
    let canonical_origin = matches!(
        (
            uri.scheme_str(),
            uri.authority().map(http::uri::Authority::as_str)
        ),
        (Some(LOOM_ASSET_SCHEME), Some("localhost")) | (Some("http"), Some("loom-asset.localhost"))
    );
    if !canonical_origin || uri.query().is_some() {
        return None;
    }
    let token = uri.path().strip_prefix('/')?;
    if token.is_empty() || token.contains('/') || !token.is_ascii() || token.contains('%') {
        return None;
    }
    let identity = token.strip_prefix("v3-")?;
    let (project_id_text, remainder) = identity.split_once('-')?;
    let (session_id_text, remainder) = remainder.split_once('-')?;
    let (document_id_text, file_name) = remainder.split_once('-')?;
    let document_id = document_id_text.parse::<DocumentId>().ok()?;
    if file_name.contains('-') {
        return None;
    }
    let project_id = project_id_text.parse::<ProjectId>().ok()?;
    let session_id = session_id_text.parse::<CommandId>().ok()?;
    if project_id.to_string() != project_id_text || session_id.to_string() != session_id_text {
        return None;
    }
    let canonical_token = loom_asset_token(project_id, session_id, document_id, file_name)?;
    if canonical_token != token {
        return None;
    }
    Some(LoomAssetRequest {
        project_id,
        session_id,
        document_id,
        file_name: file_name.to_owned(),
    })
}

fn read_authorized_loom_asset(
    state: &PluginState,
    request: &LoomAssetRequest,
) -> Result<LoadedProtocolAsset, LoomAssetReadFailure> {
    read_authorized_loom_asset_with(state, request, context_attachments::shared::read_image).map(
        |asset| LoadedProtocolAsset {
            bytes: asset.bytes,
            media_type: asset.media_type.to_owned(),
        },
    )
}

fn read_authorized_loom_asset_with(
    state: &PluginState,
    request: &LoomAssetRequest,
    reader: impl FnOnce(&Path, &str) -> Result<LoadedImageAsset, ContextAttachmentError>,
) -> Result<LoadedImageAsset, LoomAssetReadFailure> {
    let authority = capture_loom_asset_authority(state, request)?;
    {
        let session = state
            .session
            .lock()
            .map_err(|_| LoomAssetReadFailure::Unavailable)?;
        let store = session
            .store
            .as_ref()
            .ok_or(LoomAssetReadFailure::NotFound)?;
        if session.active_session_id != Some(request.session_id)
            || store.manifest().project_id != request.project_id
        {
            return Err(LoomAssetReadFailure::NotFound);
        }
        let registered = store
            .registered_document(request.document_id)
            .map_err(|_| LoomAssetReadFailure::NotFound)?
            .ok_or(LoomAssetReadFailure::NotFound)?;
        let document = store
            .read_document(&registered.relative_path)
            .map_err(|_| LoomAssetReadFailure::NotFound)?;
        if !crate::attachments::inline_image_assets(&document.text).contains(&request.file_name) {
            return Err(LoomAssetReadFailure::NotFound);
        }
    }
    let root = context_attachments::shared::inline_root(
        &authority.project_root,
        &request.document_id.to_string(),
    )
    .map_err(|_| LoomAssetReadFailure::NotFound)?;
    // Hashing and structural image decode are bounded, but still substantially
    // slower than an in-memory authority check. Never serialize unrelated
    // session work behind that filesystem and decoder latency.
    let asset = reader(&root, &request.file_name).map_err(|_| LoomAssetReadFailure::NotFound)?;
    if !loom_asset_authority_is_current(state, &authority)? {
        return Err(LoomAssetReadFailure::NotFound);
    }
    Ok(asset)
}

fn capture_loom_asset_authority(
    state: &PluginState,
    request: &LoomAssetRequest,
) -> Result<LoomAssetAuthority, LoomAssetReadFailure> {
    capture_loom_asset_authority_for(state, request.project_id, request.session_id)
}

fn capture_loom_asset_authority_for(
    state: &PluginState,
    project_id: ProjectId,
    session_id: CommandId,
) -> Result<LoomAssetAuthority, LoomAssetReadFailure> {
    let session = state
        .session
        .lock()
        .map_err(|_| LoomAssetReadFailure::Unavailable)?;
    if session.phase != SessionPhase::Open || session.active_session_id != Some(session_id) {
        return Err(LoomAssetReadFailure::NotFound);
    }
    let store = session
        .store
        .as_ref()
        .filter(|store| store.manifest().project_id == project_id)
        .ok_or(LoomAssetReadFailure::NotFound)?;
    Ok(LoomAssetAuthority {
        project_id,
        session_id,
        project_root: store.root().to_path_buf(),
    })
}

fn loom_asset_authority_is_current(
    state: &PluginState,
    authority: &LoomAssetAuthority,
) -> Result<bool, LoomAssetReadFailure> {
    let session = state
        .session
        .lock()
        .map_err(|_| LoomAssetReadFailure::Unavailable)?;
    Ok(session.phase == SessionPhase::Open
        && session.active_session_id == Some(authority.session_id)
        && session.store.as_ref().is_some_and(|store| {
            store.manifest().project_id == authority.project_id
                && store.root() == authority.project_root
        }))
}

fn read_authorized_context_media(
    state: &PluginState,
    request: &LoomContextMediaRequest,
) -> Result<LoadedProtocolAsset, LoomAssetReadFailure> {
    let authority =
        capture_loom_asset_authority_for(state, request.project_id, request.session_id)?;
    let snapshot =
        document_context_snapshot(&authority.project_root, &request.document_id.to_string())
            .map_err(|_| LoomAssetReadFailure::NotFound)?;
    let selected = snapshot.attachments.iter().any(|attachment| {
        attachment.id == request.attachment_id
            && attachment
                .media
                .iter()
                .any(|media| media.sha256 == request.media_sha256)
    });
    let selected_inline = if selected {
        false
    } else {
        let session = state
            .session
            .lock()
            .map_err(|_| LoomAssetReadFailure::Unavailable)?;
        let store = session
            .store
            .as_ref()
            .ok_or(LoomAssetReadFailure::NotFound)?;
        if session.active_session_id != Some(request.session_id)
            || store.manifest().project_id != request.project_id
        {
            return Err(LoomAssetReadFailure::NotFound);
        }
        let registered = store
            .registered_document(request.document_id)
            .map_err(|_| LoomAssetReadFailure::NotFound)?
            .ok_or(LoomAssetReadFailure::NotFound)?;
        let loaded = store
            .read_document(&registered.relative_path)
            .map_err(|_| LoomAssetReadFailure::NotFound)?;
        context_attachments::manuscript_selects_attachment(&loaded.text, &request.attachment_id)
    };
    if !selected && !selected_inline {
        return Err(LoomAssetReadFailure::NotFound);
    }
    let media_root = if selected {
        authority.project_root.clone()
    } else {
        context_attachments::shared::inline_root(
            &authority.project_root,
            &request.document_id.to_string(),
        )
        .map_err(|_| LoomAssetReadFailure::NotFound)?
    };
    let media = read_context_media(&media_root, &request.attachment_id, &request.media_sha256)
        .map_err(|_| LoomAssetReadFailure::NotFound)?;
    if !loom_asset_authority_is_current(state, &authority)? {
        return Err(LoomAssetReadFailure::NotFound);
    }
    Ok(LoadedProtocolAsset {
        bytes: media.bytes,
        media_type: media.mime_type,
    })
}

fn loom_asset_protocol_response(
    state: &PluginState,
    webview_label: &str,
    request: &http::Request<Vec<u8>>,
) -> http::Response<Vec<u8>> {
    if webview_label != "main" {
        return empty_loom_asset_response(http::StatusCode::FORBIDDEN);
    }
    let is_head = request.method() == http::Method::HEAD;
    if request.method() != http::Method::GET && !is_head {
        return empty_loom_asset_response_with_header(
            http::StatusCode::METHOD_NOT_ALLOWED,
            http::header::ALLOW,
            "GET, HEAD",
        );
    }
    if !request.body().is_empty() {
        return empty_loom_asset_response(http::StatusCode::BAD_REQUEST);
    }
    let range = match request.headers().get(http::header::RANGE) {
        Some(value) => match value.to_str() {
            Ok(value) => Some(value),
            Err(_) => return empty_loom_asset_response(http::StatusCode::RANGE_NOT_SATISFIABLE),
        },
        None => None,
    };
    let asset = if let Some(asset_request) = parse_loom_asset_uri(request.uri()) {
        read_authorized_loom_asset(state, &asset_request)
    } else if let Some(media_request) = parse_loom_context_media_uri(request.uri()) {
        read_authorized_context_media(state, &media_request)
    } else if let Some(media_request) = material_media::parse(request.uri()) {
        material_media::read(state, &media_request)
    } else {
        return empty_loom_asset_response(http::StatusCode::BAD_REQUEST);
    };
    match asset {
        Ok(asset) => successful_loom_asset_response(asset, is_head, range),
        Err(LoomAssetReadFailure::NotFound) => {
            empty_loom_asset_response(http::StatusCode::NOT_FOUND)
        }
        Err(LoomAssetReadFailure::Unavailable) => {
            empty_loom_asset_response(http::StatusCode::SERVICE_UNAVAILABLE)
        }
    }
}

fn successful_loom_asset_response(
    asset: LoadedProtocolAsset,
    is_head: bool,
    range: Option<&str>,
) -> http::Response<Vec<u8>> {
    let total = asset.bytes.len();
    let Some((start, end)) = range.map_or(Some((0, total.saturating_sub(1))), |value| {
        parse_single_byte_range(value, total)
    }) else {
        return http::Response::builder()
            .status(http::StatusCode::RANGE_NOT_SATISFIABLE)
            .header(http::header::CONTENT_LENGTH, "0")
            .header(http::header::CONTENT_RANGE, format!("bytes */{total}"))
            .header(http::header::ACCEPT_RANGES, "bytes")
            .header(http::header::CACHE_CONTROL, "no-store")
            .header("x-content-type-options", "nosniff")
            .body(Vec::new())
            .expect("static Loom range rejection headers are valid");
    };
    let ranged = range.is_some();
    let content_length = if total == 0 { 0 } else { end - start + 1 };
    let body = if is_head || total == 0 {
        Vec::new()
    } else {
        asset.bytes[start..=end].to_vec()
    };
    let mut response = http::Response::builder()
        .status(if ranged {
            http::StatusCode::PARTIAL_CONTENT
        } else {
            http::StatusCode::OK
        })
        .header(http::header::CONTENT_TYPE, asset.media_type)
        .header(http::header::CONTENT_LENGTH, content_length.to_string())
        .header(http::header::ACCEPT_RANGES, "bytes")
        .header(http::header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff");
    if ranged {
        response = response.header(
            http::header::CONTENT_RANGE,
            format!("bytes {start}-{end}/{total}"),
        );
    }
    response
        .body(body)
        .unwrap_or_else(|_| empty_loom_asset_response(http::StatusCode::INTERNAL_SERVER_ERROR))
}

fn parse_single_byte_range(value: &str, total: usize) -> Option<(usize, usize)> {
    if total == 0 || value.contains(',') {
        return None;
    }
    let value = value.strip_prefix("bytes=")?;
    let (start, end) = value.split_once('-')?;
    match (start.is_empty(), end.is_empty()) {
        (false, false) => {
            let start = start.parse::<usize>().ok()?;
            let end = end.parse::<usize>().ok()?.min(total - 1);
            (start <= end && start < total).then_some((start, end))
        }
        (false, true) => {
            let start = start.parse::<usize>().ok()?;
            (start < total).then_some((start, total - 1))
        }
        (true, false) => {
            let suffix = end.parse::<usize>().ok()?;
            (suffix > 0).then_some((total.saturating_sub(suffix.min(total)), total - 1))
        }
        (true, true) => None,
    }
}

fn empty_loom_asset_response(status: http::StatusCode) -> http::Response<Vec<u8>> {
    http::Response::builder()
        .status(status)
        .header(http::header::CONTENT_LENGTH, "0")
        .header(http::header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Vec::new())
        .expect("static Loom asset response headers are valid")
}

fn empty_loom_asset_response_with_header(
    status: http::StatusCode,
    header: http::header::HeaderName,
    value: &'static str,
) -> http::Response<Vec<u8>> {
    http::Response::builder()
        .status(status)
        .header(http::header::CONTENT_LENGTH, "0")
        .header(http::header::CACHE_CONTROL, "no-store")
        .header("x-content-type-options", "nosniff")
        .header(header, value)
        .body(Vec::new())
        .expect("static Loom asset response headers are valid")
}

fn create_untitled_document(store: &mut ProjectStore) -> Result<String, IpcFailure> {
    for ordinal in 1..=MAX_UNTITLED_DOCUMENT_CANDIDATES {
        let relative_path = if ordinal == 1 {
            INITIAL_DOCUMENT.to_owned()
        } else {
            format!("Untitled-{ordinal}.md")
        };
        if store
            .document_path_is_reserved(&relative_path)
            .map_err(IpcFailure::store)?
            || !document_path_is_absent(store.root(), &relative_path)?
        {
            continue;
        }
        store
            .create_document_if_absent(
                &relative_path,
                DocumentContent::Prose(String::new()),
                "new document",
            )
            .map_err(IpcFailure::store)?;
        return Ok(relative_path);
    }

    Err(IpcFailure::new(
        "untitled_document_capacity_exhausted",
        "Loom could not allocate another Untitled manuscript name",
        false,
    ))
}

fn document_path_is_absent(root: &Path, relative_path: &str) -> Result<bool, IpcFailure> {
    match std::fs::symlink_metadata(root.join(relative_path)) {
        Ok(_) => Ok(false),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(IpcFailure::new(
            "document_path_inspection_failed",
            format!("the candidate manuscript path could not be inspected: {error}"),
            true,
        )),
    }
}

#[tauri::command]
async fn document_open(
    project_id: String,
    session_id: String,
    document_id: String,
    expected_revision_id: String,
    expected_blob_id: String,
    state: State<'_, PluginState>,
) -> Result<OpenDocument, IpcFailure> {
    let _application_admission = lock_application_admission(&state, "a document open")?;
    let identity =
        parse_document_action_identity(&document_id, &expected_revision_id, &expected_blob_id)?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let authority = resolve_document_action_file(store, identity)?;
    let document = finish_document_open(authority)?;
    let display_title = store
        .registered_document(document.document_id)
        .map_err(IpcFailure::store)?
        .ok_or_else(stale_document_action_failure)?
        .display_title;
    let mut draft = store
        .load_transient_draft(&document.relative_path)
        .map_err(IpcFailure::store)?;
    if let Some(existing) = &draft
        && existing.document_id == document.document_id
        && existing.kind == document.kind
        && existing.blob_id == document.blob_id
    {
        store
            .clear_transient_draft(&document.relative_path, existing.version)
            .map_err(IpcFailure::store)?;
        draft = None;
    }
    Ok(open_document_from(document, draft, display_title))
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
async fn document_export_choose<R: Runtime>(
    project_id: String,
    session_id: String,
    document_id: String,
    expected_revision_id: String,
    expected_blob_id: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<Option<Receipt>, IpcFailure> {
    let identity =
        parse_document_action_identity(&document_id, &expected_revision_id, &expected_blob_id)?;
    let reservation = reserve_document_export(&state, project_id, session_id, identity)?;
    let suggested_name = Path::new(reservation.suggested_relative_path())
        .file_name()
        .and_then(std::ffi::OsStr::to_str)
        .unwrap_or("Loom-export.md")
        .to_owned();
    let Some(destination) = app
        .dialog()
        .file()
        .set_title("Export Text")
        .set_file_name(&suggested_name)
        .add_filter("Markdown or plain text", &["md", "markdown", "txt"])
        .blocking_save_file()
    else {
        return Ok(None);
    };
    let destination = destination.into_path().map_err(|error| {
        IpcFailure::new(
            "export_destination_unavailable",
            format!("the export destination is not a local filesystem path: {error}"),
            false,
        )
    })?;

    reservation.export(&destination).map(Some)
}

/// Export verified original bytes only after an explicit native Save choice.
/// The IPC name is retained for existing attachment actions.
#[tauri::command]
async fn attachment_reveal_original<R: Runtime>(
    project_id: String,
    session_id: String,
    document_id: Option<String>,
    attachment_id: Option<String>,
    material_id: Option<String>,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<(), IpcFailure> {
    let (file_name, bytes) = {
        let _admission = lock_application_admission(&state, "an original attachment export")?;
        let mut session = lock_session(&state)?;
        let store =
            material_commands::require_source_store(&mut session, &project_id, &session_id)?;
        match (&document_id, &attachment_id, &material_id) {
            (None, None, Some(material_id)) => {
                materials::original_for_export(store, material_id).map_err(IpcFailure::from)?
            }
            (None, Some(attachment_id), None) => {
                context_attachments::original_for_export(store.root(), attachment_id)
                    .map_err(|error| IpcFailure::context_attachment(&error))?
            }
            (Some(document_id), Some(attachment_id), None) => {
                let id = document_id
                    .parse::<DocumentId>()
                    .map_err(|_| stale_document_action_failure())?;
                let registered = store
                    .registered_document(id)
                    .map_err(IpcFailure::store)?
                    .ok_or_else(stale_document_action_failure)?;
                let document = store
                    .read_document(&registered.relative_path)
                    .map_err(IpcFailure::store)?;
                context_attachments::shared::original_for_document(
                    store.root(),
                    document_id,
                    &document.text,
                    attachment_id,
                )
                .map_err(|error| IpcFailure::context_attachment(&error))?
            }
            _ => return Err(stale_document_action_failure()),
        }
    };
    // Neither application nor project locks remain held across the OS dialog.
    let Some(destination) = app
        .dialog()
        .file()
        .set_title("Save Original")
        .set_file_name(export_original::suggested_file_name(&file_name))
        .blocking_save_file()
    else {
        return Ok(());
    };
    let destination = destination
        .into_path()
        .map_err(|error| IpcFailure::new("attachment_export_failed", error.to_string(), false))?;
    let _admission = lock_application_admission(&state, "an original attachment export")?;
    let mut session = lock_session(&state)?;
    material_commands::require_source_store(&mut session, &project_id, &session_id)?;
    export_original::write_new(&destination, &bytes).map_err(|error| {
        IpcFailure::new(
            "attachment_export_failed",
            format!("The original could not be saved: {error}"),
            false,
        )
    })
}

#[tauri::command]
async fn document_reveal(
    project_id: String,
    session_id: String,
    document_id: String,
    expected_revision_id: String,
    expected_blob_id: String,
    state: State<'_, PluginState>,
) -> Result<(), IpcFailure> {
    let _application_admission = lock_application_admission(&state, "a document reveal")?;
    let identity =
        parse_document_action_identity(&document_id, &expected_revision_id, &expected_blob_id)?;
    let mut authority = {
        let mut session = lock_session(&state)?;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        resolve_document_action_file(store, identity)?
    };
    let path = validated_document_reveal_path(&mut authority)?;
    let reveal_result = tauri_plugin_opener::reveal_item_in_dir(&path);
    authority
        .reveal_path()
        .map_err(document_reveal_store_failure)?;
    reveal_result.map_err(|error| match error {
        tauri_plugin_opener::Error::UnsupportedPlatform => IpcFailure::new(
            "document_reveal_unsupported",
            "revealing a document is not available on this platform",
            false,
        ),
        tauri_plugin_opener::Error::Io(error) => IpcFailure::new(
            "document_reveal_path_changed",
            format!("the validated document path changed before reveal: {error}"),
            false,
        ),
        other => IpcFailure::new(
            "document_reveal_failed",
            format!("the operating system could not reveal the validated document: {other}"),
            true,
        ),
    })
}

#[derive(Clone, Copy, Debug)]
struct DocumentActionIdentity {
    document: DocumentId,
    revision: RevisionId,
    blob: BlobId,
}

fn parse_document_action_identity(
    document_id: &str,
    expected_revision_id: &str,
    expected_blob_id: &str,
) -> Result<DocumentActionIdentity, IpcFailure> {
    let document_id = document_id.parse::<DocumentId>().map_err(|_| {
        IpcFailure::new(
            "invalid_document_id",
            "the captured document ID is invalid",
            false,
        )
    })?;
    let expected_revision_id = expected_revision_id.parse::<RevisionId>().map_err(|_| {
        IpcFailure::new(
            "invalid_revision_id",
            "the captured document revision ID is invalid",
            false,
        )
    })?;
    let expected_blob_id = expected_blob_id.parse::<BlobId>().map_err(|_| {
        IpcFailure::new(
            "invalid_blob_id",
            "the captured document blob ID is invalid",
            false,
        )
    })?;
    Ok(DocumentActionIdentity {
        document: document_id,
        revision: expected_revision_id,
        blob: expected_blob_id,
    })
}

fn resolve_document_action_file(
    store: &ProjectStore,
    identity: DocumentActionIdentity,
) -> Result<DocumentFileAuthority, IpcFailure> {
    store
        .reconcile_document_lifecycle()
        .map_err(IpcFailure::store)?;
    let relative_path = registered_document_action_path(store, identity)?;
    let authority = store
        .open_document_file(&relative_path)
        .map_err(IpcFailure::store)?;
    let loaded = authority.document();
    if loaded.document_id != identity.document
        || loaded.revision_id != identity.revision
        || loaded.blob_id != identity.blob
    {
        return Err(stale_document_action_failure());
    }
    Ok(authority)
}

fn finish_document_open(authority: DocumentFileAuthority) -> Result<LoadedDocument, IpcFailure> {
    authority.into_document().map_err(IpcFailure::store)
}

fn rename_registered_document(
    store: &mut ProjectStore,
    identity: DocumentActionIdentity,
    title: &str,
) -> Result<DocumentSummary, IpcFailure> {
    let mut authority = resolve_document_action_file(store, identity)?;
    let renamed = store
        .rename_document(&mut authority, title)
        .map_err(IpcFailure::store)?;
    Ok(DocumentSummary {
        document_id: renamed.document_id.to_string(),
        relative_path: renamed.relative_path.clone(),
        title: renamed
            .display_title
            .unwrap_or_else(|| title_for_path(&renamed.relative_path)),
        kind: renamed.kind,
        revision_id: renamed.active_revision_id.map(|id| id.to_string()),
        active_blob_id: Some(identity.blob.to_string()),
        word_count: count_words(&authority.document().text),
        externally_modified: false,
    })
}

fn delete_registered_document(
    store: &mut ProjectStore,
    session_id: CommandId,
    command_id: CommandId,
    identity: DocumentActionIdentity,
) -> Result<ProjectSnapshot, IpcFailure> {
    store
        .delete_document_file_idempotent(
            command_id,
            identity.document,
            identity.revision,
            identity.blob,
        )
        .map_err(IpcFailure::store)?;
    snapshot_for(store, session_id).map_err(|mut failure| {
        // The immutable deletion receipt may already be committed. Retaining
        // the exact command ID lets the renderer replay and recover the
        // authoritative snapshot without issuing a second deletion.
        failure.retryable = true;
        failure
    })
}

fn registered_document_action_path(
    store: &ProjectStore,
    identity: DocumentActionIdentity,
) -> Result<String, IpcFailure> {
    let registered = store
        .registered_document(identity.document)
        .map_err(IpcFailure::store)?
        .ok_or_else(|| {
            IpcFailure::new(
                "document_not_found",
                "the captured document is not registered in this project",
                false,
            )
        })?;
    if registered.active_revision_id != Some(identity.revision) {
        return Err(stale_document_action_failure());
    }
    Ok(registered.relative_path)
}

fn stale_document_action_failure() -> IpcFailure {
    IpcFailure::new(
        "stale_document_action",
        "the captured document revision is no longer the active store identity",
        false,
    )
}

fn validated_document_reveal_path(
    authority: &mut DocumentFileAuthority,
) -> Result<PathBuf, IpcFailure> {
    authority
        .reveal_path()
        .map_err(document_reveal_store_failure)
}

fn document_reveal_store_failure(error: loom_store::StoreError) -> IpcFailure {
    match error {
        loom_store::StoreError::SymbolicLink(_) | loom_store::StoreError::NotRegularFile(_) => {
            IpcFailure::new(
                "document_reveal_path_refused",
                "the registered document path is not a regular non-symbolic file",
                false,
            )
        }
        loom_store::StoreError::VisibleFileIdentityChanged(_) => IpcFailure::new(
            "document_reveal_path_changed",
            "the document path changed while Loom prepared the reveal",
            false,
        ),
        error => IpcFailure::store(error),
    }
}

struct DocumentExportReservation<'a> {
    state: &'a PluginState,
    project_id: String,
    session_id: String,
    identity: DocumentActionIdentity,
    suggested_relative_path: String,
    _application_admission: MutexGuard<'a, ApplicationPhase>,
}

fn reserve_document_export(
    state: &PluginState,
    project_id: String,
    session_id: String,
    identity: DocumentActionIdentity,
) -> Result<DocumentExportReservation<'_>, IpcFailure> {
    let application_admission = lock_application_admission(state, "a document export")?;
    let suggested_relative_path = {
        let mut session = lock_session_internal(state)?;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        resolve_document_action_file(store, identity)?
            .document()
            .relative_path
            .clone()
    };
    Ok(DocumentExportReservation {
        state,
        project_id,
        session_id,
        identity,
        suggested_relative_path,
        _application_admission: application_admission,
    })
}

impl DocumentExportReservation<'_> {
    fn suggested_relative_path(&self) -> &str {
        &self.suggested_relative_path
    }

    fn export(self, destination: &Path) -> Result<Receipt, IpcFailure> {
        let mut session = lock_session_internal(self.state)?;
        let store = require_bound_store(&mut session, &self.project_id, &self.session_id)?;
        export_registered_document(store, self.identity, destination)
    }
}

fn export_registered_document(
    store: &mut ProjectStore,
    identity: DocumentActionIdentity,
    destination: &Path,
) -> Result<Receipt, IpcFailure> {
    let mut authority = resolve_document_action_file(store, identity)?;
    store
        .export_document_file(&mut authority, destination)
        .map(Receipt::from)
        .map_err(IpcFailure::store)
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
async fn document_checkpoint(
    project_id: String,
    session_id: String,
    document_id: String,
    relative_path: String,
    text: String,
    kind: DocumentKind,
    expected_revision_id: Option<String>,
    expected_visible_blob_id: String,
    command_id: String,
    draft_version: Option<String>,
    state: State<'_, PluginState>,
) -> Result<Receipt, IpcFailure> {
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let stored_document = store
        .list_documents()
        .map_err(IpcFailure::store)?
        .into_iter()
        .find(|candidate| candidate.relative_path == relative_path)
        .ok_or_else(|| {
            IpcFailure::new(
                "document_not_found",
                "the requested document is not registered in this project",
                false,
            )
        })?;
    ensure_document_identity(&stored_document.document_id.to_string(), &document_id)?;
    if kind == DocumentKind::Hybrid {
        return Err(IpcFailure::new(
            "hybrid_edit_unsupported",
            "hybrid editing is locked until block metadata can be preserved losslessly",
            false,
        ));
    }
    let expected_revision_id = expected_revision_id
        .ok_or_else(|| {
            IpcFailure::new(
                "revision_required",
                "checkpoint refused because the editor did not name its source revision",
                false,
            )
        })?
        .parse()
        .map_err(|_| {
            IpcFailure::new(
                "invalid_revision_id",
                "source revision ID is invalid",
                false,
            )
        })?;
    let expected_visible_blob_id = expected_visible_blob_id.parse::<BlobId>().map_err(|_| {
        IpcFailure::new(
            "invalid_blob_id",
            "source visible-blob ID is invalid",
            false,
        )
    })?;
    let command_id = command_id.parse::<CommandId>().map_err(|_| {
        IpcFailure::new(
            "invalid_command_id",
            "checkpoint command ID is not a valid ULID",
            false,
        )
    })?;
    let content = DocumentContent::from_visible(kind, text.into_bytes())
        .map_err(|error| IpcFailure::new("invalid_document", error.to_string(), false))?;
    let draft_version = parse_checkpoint_draft_version(draft_version)?;
    let outcome = if let Some(draft_version) = draft_version {
        store.save_document_if_source_idempotent_consuming_draft(
            command_id,
            relative_path,
            content,
            "editor idle checkpoint",
            expected_revision_id,
            expected_visible_blob_id,
            draft_version,
        )
    } else {
        store.save_document_if_source_idempotent(
            command_id,
            relative_path,
            content,
            "editor idle checkpoint",
            expected_revision_id,
            expected_visible_blob_id,
        )
    }
    .map_err(IpcFailure::store)?;
    Ok(Receipt::from(outcome))
}

fn parse_checkpoint_draft_version(
    draft_version: Option<String>,
) -> Result<Option<u64>, IpcFailure> {
    draft_version
        .map(|version| {
            version.parse::<u64>().map_err(|_| {
                IpcFailure::new(
                    "invalid_draft_version",
                    "draft version is not an unsigned decimal integer",
                    false,
                )
            })
        })
        .transpose()
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
async fn document_draft_upsert(
    project_id: String,
    session_id: String,
    document_id: String,
    relative_path: String,
    text: String,
    kind: DocumentKind,
    source_revision_id: String,
    expected_version: String,
    state: State<'_, PluginState>,
) -> Result<TransientDraftWriteReceipt, IpcFailure> {
    if kind == DocumentKind::Hybrid {
        return Err(IpcFailure::new(
            "hybrid_edit_unsupported",
            "hybrid drafts are locked until block metadata can be preserved losslessly",
            false,
        ));
    }
    let source_revision_id = source_revision_id.parse::<RevisionId>().map_err(|_| {
        IpcFailure::new(
            "invalid_revision_id",
            "draft source revision ID is invalid",
            false,
        )
    })?;
    let expected_version = expected_version.parse::<u64>().map_err(|_| {
        IpcFailure::new(
            "invalid_draft_version",
            "draft version is not an unsigned decimal integer",
            false,
        )
    })?;
    let content = DocumentContent::from_visible(kind, text.into_bytes())
        .map_err(|error| IpcFailure::new("invalid_document", error.to_string(), false))?;
    let canonical_text = String::from_utf8(
        content
            .project_visible()
            .map_err(|error| IpcFailure::new("invalid_document", error.to_string(), false))?
            .bytes,
    )
    .map_err(|error| IpcFailure::new("invalid_document", error.to_string(), false))?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    ensure_registered_document(store, &relative_path, &document_id)?;
    archive_friends::cancel_document(&state, &session, &project_id, &session_id, &document_id);
    let store = require_bound_store(&mut session, &project_id, &session_id)?;

    match store.upsert_transient_draft(
        &relative_path,
        source_revision_id,
        expected_version,
        content,
    ) {
        Ok(outcome) => Ok(transient_draft_write_receipt(
            &outcome.draft,
            outcome.replayed,
        )),
        Err(loom_store::StoreError::TransientDraftVersionConflict { .. }) => {
            let existing = store
                .load_transient_draft(&relative_path)
                .map_err(IpcFailure::store)?;
            match existing {
                Some(draft)
                    if draft.document_id.to_string() == document_id
                        && draft.source_revision_id == source_revision_id
                        && draft.kind == kind
                        && draft.text == canonical_text =>
                {
                    Ok(transient_draft_write_receipt(&draft, true))
                }
                _ => Err(IpcFailure::new(
                    "transient_draft_version_conflict",
                    "a newer transient draft exists; reload it before writing",
                    false,
                )),
            }
        }
        Err(error) => Err(IpcFailure::store(error)),
    }
}

#[tauri::command]
async fn document_draft_clear(
    project_id: String,
    session_id: String,
    document_id: String,
    relative_path: String,
    expected_version: String,
    state: State<'_, PluginState>,
) -> Result<bool, IpcFailure> {
    let expected_version = expected_version.parse::<u64>().map_err(|_| {
        IpcFailure::new(
            "invalid_draft_version",
            "draft version is not an unsigned decimal integer",
            false,
        )
    })?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    ensure_registered_document(store, &relative_path, &document_id)?;
    match store.clear_transient_draft(&relative_path, expected_version) {
        Ok(cleared) => Ok(cleared),
        Err(loom_store::StoreError::TransientDraftVersionConflict { .. }) => {
            if store
                .load_transient_draft(&relative_path)
                .map_err(IpcFailure::store)?
                .is_none()
            {
                Ok(true)
            } else {
                Err(IpcFailure::new(
                    "transient_draft_version_conflict",
                    "a newer transient draft exists and was not cleared",
                    false,
                ))
            }
        }
        Err(error) => Err(IpcFailure::store(error)),
    }
}

#[derive(Debug)]
struct PreviewRequest {
    project_id: String,
    session_id: String,
    document_id: String,
    relative_path: String,
    expected_revision_id: RevisionId,
    expected_base_blob_id: BlobId,
    app_text: Option<String>,
}

#[derive(Debug)]
struct ApplyRequest {
    document_id: String,
    relative_path: String,
    expected_revision_id: RevisionId,
    expected_base_blob_id: BlobId,
    expected_visible_blob_id: BlobId,
    resolved_content: DocumentContent,
    reason: String,
    command_id: CommandId,
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn document_reconciliation_preview(
    project_id: String,
    session_id: String,
    document_id: String,
    expected_revision_id: String,
    expected_base_blob_id: String,
    app_text: Option<String>,
    state: State<'_, PluginState>,
) -> Result<ReconciliationPreview, IpcFailure> {
    let _application_admission =
        lock_application_admission(&state, "a document reconciliation preview")?;
    let identity = parse_document_action_identity(
        &document_id,
        &expected_revision_id,
        &expected_base_blob_id,
    )?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let relative_path = registered_document_action_path(store, identity)?;
    reconciliation_preview_for_store(
        store,
        PreviewRequest {
            project_id,
            session_id,
            document_id,
            relative_path,
            expected_revision_id: identity.revision,
            expected_base_blob_id: identity.blob,
            app_text,
        },
    )
}

fn reconciliation_preview_for_store(
    store: &ProjectStore,
    request: PreviewRequest,
) -> Result<ReconciliationPreview, IpcFailure> {
    if store.manifest().project_id.to_string() != request.project_id {
        return Err(IpcFailure::new(
            "project_identity_mismatch",
            "this reconciliation preview does not belong to the open project",
            false,
        ));
    }
    let snapshot = store
        .reconciliation_snapshot(&request.relative_path)
        .map_err(IpcFailure::store)?;
    validate_preview_identity(&snapshot, &request)?;
    if snapshot.kind == DocumentKind::Hybrid {
        return Err(IpcFailure::new(
            "hybrid_reconciliation_unsupported",
            "hybrid reconciliation requires lossless block metadata and is not available yet",
            false,
        ));
    }
    let visible = snapshot.visible.as_ref().ok_or_else(|| {
        IpcFailure::new(
            "external_file_deleted",
            "the externally edited document was deleted; restore or import it before reconciling",
            false,
        )
    })?;
    if snapshot.visible_matches_active {
        return Err(IpcFailure::new(
            "external_file_unchanged",
            "the visible document still matches the active revision",
            false,
        ));
    }
    ensure_text_hash(
        &snapshot.base_text,
        snapshot.active_blob_id,
        "base_blob_identity_mismatch",
        "the immutable reconciliation base does not match its content identity",
    )?;
    ensure_text_hash(
        &visible.text,
        visible.blob_id,
        "external_file_conflict",
        "the external reconciliation snapshot changed while it was being read",
    )?;

    let draft = store
        .load_transient_draft(&request.relative_path)
        .map_err(IpcFailure::store)?;
    if let Some(draft) = &draft {
        validate_current_draft(draft, &snapshot)?;
    }
    let draft_version = draft.as_ref().map(|draft| draft.version.to_string());
    let (app_candidate, app_source) = match request.app_text {
        Some(text) => (text, ReconciliationAppSource::Caller),
        None => match &draft {
            Some(draft) => (draft.text.clone(), ReconciliationAppSource::TransientDraft),
            None => (snapshot.base_text.clone(), ReconciliationAppSource::Base),
        },
    };

    let base_text = canonical_visible_text(snapshot.kind, &snapshot.base_text)?;
    if base_text != snapshot.base_text {
        return Err(IpcFailure::new(
            "noncanonical_base_document",
            "the immutable base is not canonical for its registered document kind",
            false,
        ));
    }
    let app_text = canonical_visible_text(snapshot.kind, &app_candidate)?;
    let external_visible_text = visible.text.clone();
    let external_text = canonical_visible_text(snapshot.kind, &external_visible_text)?;
    let outcome = three_way_merge(snapshot.kind, &base_text, &app_text, &external_text)
        .map_err(|error| IpcFailure::merge(&error))?;

    Ok(ReconciliationPreview {
        project_id: request.project_id,
        session_id: request.session_id,
        document_id: snapshot.document_id.to_string(),
        relative_path: snapshot.relative_path,
        kind: snapshot.kind,
        active_revision_id: snapshot.active_revision_id.to_string(),
        active_artifact_id: snapshot.active_artifact_id.to_string(),
        base_blob_id: snapshot.active_blob_id.to_string(),
        app_blob_id: BlobId::digest(app_text.as_bytes()).to_string(),
        external_blob_id: BlobId::digest(external_text.as_bytes()).to_string(),
        external_visible_blob_id: visible.blob_id.to_string(),
        base_text,
        app_text,
        external_text,
        external_visible_text,
        app_source,
        draft_version,
        outcome,
    })
}

fn validate_preview_identity(
    snapshot: &DocumentReconciliationSnapshot,
    request: &PreviewRequest,
) -> Result<(), IpcFailure> {
    ensure_document_identity(&snapshot.document_id.to_string(), &request.document_id)?;
    if snapshot.relative_path != request.relative_path {
        return Err(IpcFailure::new(
            "document_path_identity_mismatch",
            "the requested path is not the registered document path",
            false,
        ));
    }
    if snapshot.active_revision_id != request.expected_revision_id {
        return Err(IpcFailure::new(
            "source_revision_conflict",
            "the active revision changed before reconciliation preview",
            false,
        ));
    }
    if snapshot.active_blob_id != request.expected_base_blob_id {
        return Err(IpcFailure::new(
            "source_blob_conflict",
            "the active base blob changed before reconciliation preview",
            false,
        ));
    }
    Ok(())
}

fn validate_current_draft(
    draft: &TransientDraft,
    snapshot: &DocumentReconciliationSnapshot,
) -> Result<(), IpcFailure> {
    if draft.document_id != snapshot.document_id
        || draft.source_revision_id != snapshot.active_revision_id
        || draft.kind != snapshot.kind
        || draft.blob_id != BlobId::digest(draft.text.as_bytes())
    {
        return Err(IpcFailure::new(
            "stale_transient_draft",
            "the recoverable draft is not based on the active reconciliation source",
            false,
        ));
    }
    Ok(())
}

fn ensure_text_hash(
    text: &str,
    expected: BlobId,
    code: &'static str,
    message: &'static str,
) -> Result<(), IpcFailure> {
    if BlobId::digest(text.as_bytes()) != expected {
        return Err(IpcFailure::new(code, message, false));
    }
    Ok(())
}

fn canonical_visible_text(kind: DocumentKind, text: &str) -> Result<String, IpcFailure> {
    if kind == DocumentKind::Hybrid {
        return Err(IpcFailure::new(
            "hybrid_reconciliation_unsupported",
            "hybrid reconciliation requires lossless block metadata and is not available yet",
            false,
        ));
    }
    let content = DocumentContent::from_visible(kind, text.as_bytes().to_vec())
        .map_err(|error| IpcFailure::new("invalid_document", error.to_string(), false))?;
    let bytes = content
        .project_visible()
        .map_err(|error| IpcFailure::new("invalid_document", error.to_string(), false))?
        .bytes;
    String::from_utf8(bytes)
        .map_err(|error| IpcFailure::new("invalid_document", error.to_string(), false))
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn document_reconcile_apply(
    project_id: String,
    session_id: String,
    document_id: String,
    relative_path: String,
    expected_revision_id: String,
    expected_base_blob_id: String,
    expected_external_visible_blob_id: String,
    resolved_text: String,
    kind: DocumentKind,
    reason: String,
    command_id: String,
    state: State<'_, PluginState>,
) -> Result<Receipt, IpcFailure> {
    if kind == DocumentKind::Hybrid {
        return Err(IpcFailure::new(
            "hybrid_reconciliation_unsupported",
            "hybrid reconciliation requires lossless block metadata and is not available yet",
            false,
        ));
    }
    let expected_revision_id = expected_revision_id.parse::<RevisionId>().map_err(|_| {
        IpcFailure::new(
            "invalid_revision_id",
            "reconciliation source revision ID is invalid",
            false,
        )
    })?;
    let expected_base_blob_id = expected_base_blob_id.parse::<BlobId>().map_err(|_| {
        IpcFailure::new(
            "invalid_blob_id",
            "reconciliation base-blob ID is invalid",
            false,
        )
    })?;
    let expected_visible_blob_id = expected_external_visible_blob_id
        .parse::<BlobId>()
        .map_err(|_| {
            IpcFailure::new(
                "invalid_blob_id",
                "external visible-blob ID is invalid",
                false,
            )
        })?;
    let command_id = command_id.parse::<CommandId>().map_err(|_| {
        IpcFailure::new(
            "invalid_command_id",
            "reconciliation command ID is not a valid ULID",
            false,
        )
    })?;
    let content = DocumentContent::from_visible(kind, resolved_text.into_bytes())
        .map_err(|error| IpcFailure::new("invalid_document", error.to_string(), false))?;

    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    reconcile_apply_for_store(
        store,
        ApplyRequest {
            document_id,
            relative_path,
            expected_revision_id,
            expected_base_blob_id,
            expected_visible_blob_id,
            resolved_content: content,
            reason,
            command_id,
        },
    )
}

fn reconcile_apply_for_store(
    store: &mut ProjectStore,
    request: ApplyRequest,
) -> Result<Receipt, IpcFailure> {
    if request.resolved_content.kind() == DocumentKind::Hybrid {
        return Err(IpcFailure::new(
            "hybrid_reconciliation_unsupported",
            "hybrid reconciliation requires lossless block metadata and is not available yet",
            false,
        ));
    }
    let registered_kind =
        registered_document_kind(store, &request.relative_path, &request.document_id)?;
    if registered_kind != request.resolved_content.kind() {
        return Err(IpcFailure::new(
            "document_kind_mismatch",
            "the reconciliation kind does not match the registered document",
            false,
        ));
    }
    let outcome = store
        .reconcile_external_idempotent(
            request.command_id,
            ExternalReconciliationRequest {
                relative_path: request.relative_path,
                expected_active_revision_id: request.expected_revision_id,
                expected_base_blob_id: request.expected_base_blob_id,
                expected_visible_blob_id: request.expected_visible_blob_id,
                resolved_content: request.resolved_content,
                reason: request.reason,
            },
        )
        .map_err(IpcFailure::store)?;
    Ok(Receipt::from(outcome))
}

// Tauri's command ABI extracts `State` by value; the identity itself is still
// returned directly and cannot fail at runtime.
#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn build_model_policy_get(state: State<'_, PluginState>) -> BuildModelPolicyIdentity {
    state.build_model_policy.identity()
}

#[tauri::command]
fn model_catalog_list() -> ModelCatalogSnapshot {
    embedded_model_catalog()
}

#[tauri::command]
async fn model_list(
    state: State<'_, PluginState>,
) -> Result<Vec<ModelCapabilitySummary>, IpcFailure> {
    let loaded = {
        let registry = lock_model_registry(&state)?;
        match &*registry {
            ModelRegistry::Loaded(model) | ModelRegistry::Unloading(model) => Some(model.clone()),
            ModelRegistry::Loading { previous, .. } => previous.clone(),
            ModelRegistry::ResidencyUnknown { .. } | ModelRegistry::Empty => None,
        }
    };
    let options = desktop_model_discovery_options(&state)?;
    let report = discover_gguf_models(&options)
        .map_err(|error| IpcFailure::new("model_discovery_error", error.to_string(), false))?;
    let mut models = report
        .models
        .into_iter()
        .map(|model| {
            let model_path = model.selected_path.to_string_lossy().into_owned();
            let display_name = model
                .selected_path
                .file_name()
                .and_then(std::ffi::OsStr::to_str)
                .unwrap_or("Local GGUF")
                .to_owned();
            if let Some(loaded) = loaded
                .as_ref()
                .filter(|loaded| loaded.profile.model_path == model.resolved_path)
            {
                return model_summary(loaded, true, &state.build_model_policy);
            }
            ModelCapabilitySummary {
                model_id: format!("discovered:{}", BlobId::digest(model_path.as_bytes())),
                display_name,
                local: true,
                loaded: false,
                chat: false,
                // A GGUF header proves only the container. Completion and
                // token capabilities stay unavailable until native inspection.
                completion: false,
                fill_in_middle: false,
                output_tokens: false,
                logprobs: false,
                model_path,
                file_bytes: model.file_bytes,
                header_verified: matches!(model.header, GgufHeaderStatus::Verified),
                architecture: None,
                context_tokens: None,
                model_sha256: None,
                projector_present: None,
                projector_sha256: None,
                media_kinds: Vec::new(),
                policy_candidate: policy_candidate_summary(
                    &state.build_model_policy,
                    model.file_bytes,
                ),
                policy_verified: None,
                tested_profile: None,
            }
        })
        .collect::<Vec<_>>();
    if let Some(loaded) = &loaded
        && !models.iter().any(|model| model.loaded)
    {
        models.push(model_summary(loaded, true, &state.build_model_policy));
    }
    models.sort_by(|left, right| {
        right
            .loaded
            .cmp(&left.loaded)
            .then_with(|| {
                left.policy_candidate
                    .as_ref()
                    .map_or(u32::MAX, |candidate| candidate.rank)
                    .cmp(
                        &right
                            .policy_candidate
                            .as_ref()
                            .map_or(u32::MAX, |candidate| candidate.rank),
                    )
            })
            .then_with(|| left.display_name.cmp(&right.display_name))
            .then_with(|| left.model_path.cmp(&right.model_path))
    });
    Ok(models)
}

#[tauri::command]
async fn model_choose<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<Option<ModelCapabilitySummary>, IpcFailure> {
    // A file chooser is bounded user-owned work, but it is not a detached
    // worker that shutdown can join. Hold application admission through every
    // path mutation so close waits for this already-admitted operation and no
    // model-library write can race authorized process exit.
    let application_admission = lock_application_admission(&state, "a local model choice")?;
    let Some(selected_path) = choose_model_file(&app)? else {
        return Ok(None);
    };
    let report = discover_gguf_models(&ModelDiscoveryOptions {
        hugging_face_cache_roots: Vec::new(),
        user_paths: vec![selected_path],
        max_entries: 1,
        max_depth: 1,
    })
    .map_err(|error| IpcFailure::new("model_discovery_error", error.to_string(), false))?;
    let selected = report.models.into_iter().next().ok_or_else(|| {
        IpcFailure::new(
            "selected_model_not_gguf",
            "the selected file is not a readable GGUF model",
            false,
        )
    })?;
    if !matches!(selected.header, GgufHeaderStatus::Verified) {
        return Err(IpcFailure::new(
            "model_header_unverified",
            "the selected file does not have a verified GGUF container header",
            false,
        ));
    }
    remember_user_model_path(&state, selected.selected_path.clone())?;
    let selected_path = selected.selected_path.to_string_lossy().into_owned();
    drop(application_admission);
    model_list(state)
        .await?
        .into_iter()
        .find(|model| model.model_path == selected_path)
        .map(Some)
        .ok_or_else(|| {
            IpcFailure::new(
                "selected_model_disappeared",
                "the selected model changed before Loom could add it to the local library",
                true,
            )
        })
}

#[tauri::command]
async fn model_load<R: Runtime>(
    model_path: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<ModelCapabilitySummary, IpcFailure> {
    let (model_load, plan) = {
        let application_admission = lock_application_admission(&state, "local model verification")?;
        let model_load = state.model_loads.reserve(&application_admission)?;
        let plan = prepare_model_load(&model_path, &state)?;
        (model_load, plan)
    };
    let (selected_path, canonical_path, profile) = match plan {
        ModelLoadPlan::Ready(summary) => return Ok(summary),
        ModelLoadPlan::Inspect {
            selected_path,
            canonical_path,
            profile,
        } => (selected_path, canonical_path, profile),
    };
    let worker_app = app.clone();
    let worker_path = canonical_path.clone();
    let worker_selected_path = selected_path;
    let worker_profile = profile.clone();
    let cleanup_profile = profile;
    let backend = Arc::clone(&state.backend);
    let worker_guard = model_load.worker_guard();
    tauri::async_runtime::spawn_blocking(move || {
        let _worker_guard = worker_guard;
        let worker_state = worker_app.state::<PluginState>();
        let operation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let inspected = Ok(backend.inspect_model(&worker_profile));
            let descriptor =
                resolve_model_inspection(&worker_state, &worker_path, &worker_profile, inspected)?;
            commit_model_load(
                &worker_state,
                &worker_path,
                LoadedModel {
                    selected_path: worker_selected_path,
                    profile: worker_profile,
                    descriptor,
                },
            )
        }));
        match operation {
            Ok(result) => result,
            Err(panic) => {
                let _ = release_staged_model(&worker_state, &worker_path, &cleanup_profile);
                std::panic::resume_unwind(panic);
            }
        }
    })
    .await
    .map_err(|error| {
        IpcFailure::new(
            "model_worker_failed",
            format!("the local model verification worker stopped: {error}"),
            true,
        )
    })?
}

/// Automatically loads only a writer named by the embedded build policy.
///
/// This command hashes the canonical local file through an open identity
/// handle before llama.cpp sees the path. It rechecks that the path still
/// names the same file before and after native inspection, and it requires the
/// native descriptor to report the same digest and size. See
/// `docs/model-policy-loading.md` for the remaining cross-process mutation
/// limit of a path-based native loader.
#[tauri::command]
async fn model_load_policy_candidate<R: Runtime>(
    profile_id: String,
    model_path: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<ModelCapabilitySummary, IpcFailure> {
    // Resolve authority before touching the renderer-supplied path. Unknown
    // identities therefore cannot be used as filesystem-probing oracles.
    let expectation = policy_writer_expectation(&state.build_model_policy, &profile_id)?;
    model_load_exact_writer(expectation, model_path, app, state).await
}

/// Loads one local artifact through the exact identity embedded in the model
/// catalog. A legacy filename/size discovery hint cannot reach generic model
/// admission through this command.
#[tauri::command]
async fn model_load_catalog_candidate<R: Runtime>(
    catalog_id: String,
    model_path: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<ModelCapabilitySummary, IpcFailure> {
    // Resolve catalog authority before touching the renderer-supplied path.
    let expectation = catalog_writer_expectation(&catalog_id)?;
    model_load_exact_writer(expectation, model_path, app, state).await
}

async fn model_load_exact_writer<R: Runtime>(
    expectation: PolicyWriterExpectation,
    model_path: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<ModelCapabilitySummary, IpcFailure> {
    state.emit_timing("model_load_requested");
    let (model_load, plan) = {
        let application_admission = lock_application_admission(&state, "local model verification")?;
        let model_load = state.model_loads.reserve(&application_admission)?;
        let plan = prepare_exact_model_load(expectation, &model_path, &state)?;
        (model_load, plan)
    };
    let (selected_path, canonical_path, profile, expectation) = match plan {
        PolicyModelLoadPlan::Ready(summary) => return Ok(summary),
        PolicyModelLoadPlan::Inspect {
            selected_path,
            canonical_path,
            profile,
            expectation,
        } => (selected_path, canonical_path, profile, expectation),
    };
    let worker_app = app.clone();
    let worker_path = canonical_path.clone();
    let worker_selected_path = selected_path;
    let worker_profile = profile.clone();
    let cleanup_profile = profile;
    let worker_expectation = expectation.clone();
    let backend = Arc::clone(&state.backend);
    let worker_guard = model_load.worker_guard();
    tauri::async_runtime::spawn_blocking(move || {
        let _worker_guard = worker_guard;
        let worker_state = worker_app.state::<PluginState>();
        worker_state.emit_timing("model_load_native_begin");
        let operation = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let inspected =
                inspect_preverified_policy_file(&worker_path, &worker_expectation, || {
                    // Outer phases include file hashing and path-binding checks.
                    worker_state.emit_timing("model_backend_inspect_begin");
                    let descriptor = backend
                        .inspect_model(&worker_profile)
                        .map_err(|error| IpcFailure::backend(&error))?;
                    worker_state.emit_timing("model_backend_inspect_returned");
                    validate_policy_model_descriptor(
                        &descriptor,
                        &worker_path,
                        &worker_expectation,
                    )?;
                    Ok(descriptor)
                });
            let descriptor = resolve_policy_model_inspection(
                &worker_state,
                &worker_path,
                &worker_profile,
                inspected,
            )?;
            worker_state.emit_timing("model_load_native_ready");
            commit_model_load(
                &worker_state,
                &worker_path,
                LoadedModel {
                    selected_path: worker_selected_path,
                    profile: worker_profile,
                    descriptor,
                },
            )
        }));
        match operation {
            Ok(result) => result,
            Err(panic) => {
                let _ = release_staged_model(&worker_state, &worker_path, &cleanup_profile);
                std::panic::resume_unwind(panic);
            }
        }
    })
    .await
    .map_err(|error| {
        IpcFailure::new(
            "model_worker_failed",
            format!("the exact model verification worker stopped: {error}"),
            true,
        )
    })?
}

// Keep the path, artifact, projector, and residency checks in one ordered
// admission boundary so no partially verified load plan can escape.
#[allow(clippy::too_many_lines)]
fn prepare_exact_model_load(
    expectation: PolicyWriterExpectation,
    model_path: &str,
    state: &State<'_, PluginState>,
) -> Result<PolicyModelLoadPlan, IpcFailure> {
    let requested = PathBuf::from(model_path);
    let canonical_path = requested.canonicalize().map_err(|error| {
        IpcFailure::new(
            "policy_model_path_error",
            format!("the policy model path cannot be opened: {error}"),
            false,
        )
    })?;
    ensure_model_path_in_isolated_library(state, &canonical_path)?;
    // Exact identity is enforced against the canonical target below, but the
    // selected path is intentionally retained. Hugging Face snapshots expose
    // named GGUF symlinks whose canonical targets are extensionless blobs, and
    // the matching projector lives beside the named snapshot entry.
    let discovered = discover_strict_policy_candidate(&requested).or_else(|direct_error| {
        discover_loadable_model(state, &canonical_path).map_err(|_| direct_error)
    })?;
    if discovered.resolved_path != canonical_path {
        return Err(IpcFailure::new(
            "policy_model_file_changed",
            "the selected writing model changed while Loom resolved its local identity",
            true,
        ));
    }
    let selected_path = discovered.selected_path;
    if discovered.file_bytes != expectation.model_file_bytes {
        return Err(IpcFailure::new(
            "policy_model_size_mismatch",
            "the local file size does not match the selected writer policy",
            false,
        ));
    }
    let mut profile = state
        .native_runtime
        .model_profile_for_current_memory(
            canonical_path.clone(),
            expectation.model_file_bytes,
            expectation.projector_file_bytes.unwrap_or(0),
            expectation.maximum_context_tokens,
        )
        .map_err(|error| model_memory_plan_failure(&error))?;
    if let (Some(projector_name), Some(projector_sha256), Some(projector_file_bytes)) = (
        expectation.projector_name.as_deref(),
        expectation.projector_sha256.as_deref(),
        expectation.projector_file_bytes,
    ) {
        let projector_path = sibling_catalog_artifact_path(&selected_path, projector_name)?
            .canonicalize()
            .map_err(|_| {
                IpcFailure::new(
                    "catalog_projector_missing",
                    "the exact Gemma 4 multimodal projector is not installed beside the model",
                    false,
                )
            })?;
        ensure_model_path_in_isolated_library(state, &projector_path)?;
        ensure_regular_policy_path(&projector_path)?;
        if std::fs::metadata(&projector_path)
            .map_err(|error| policy_model_io_failure("inspect the catalog projector", &error))?
            .len()
            != projector_file_bytes
        {
            return Err(IpcFailure::new(
                "catalog_projector_size_mismatch",
                "the installed Gemma 4 projector does not match the pinned catalog size",
                false,
            ));
        }
        profile.projector_path = Some(projector_path);
        profile.expected_mmproj_sha256 = Some(projector_sha256.to_owned());
    }
    let _lifecycle = lock_model_lifecycle(state)?;
    let mut registry = lock_model_registry(state)?;
    match &*registry {
        ModelRegistry::Loaded(loaded) if loaded.profile.model_path == canonical_path => {
            validate_policy_model_descriptor(&loaded.descriptor, &canonical_path, &expectation)?;
            let summary = model_summary(loaded, true, &state.build_model_policy);
            return Ok(PolicyModelLoadPlan::Ready(summary));
        }
        ModelRegistry::Loading { path, .. } => {
            return Err(IpcFailure::new(
                "model_load_in_progress",
                format!("Loom is already verifying {}", path.display()),
                true,
            ));
        }
        ModelRegistry::Unloading(_) => {
            return Err(IpcFailure::new(
                "model_unload_in_progress",
                "wait for the selected local model to finish unloading",
                true,
            ));
        }
        ModelRegistry::ResidencyUnknown { reason } => {
            return Err(model_residency_unknown(reason));
        }
        ModelRegistry::Loaded(_) | ModelRegistry::Empty => {}
    }
    ensure_no_active_generations(state, "switching local models")?;
    let previous = match std::mem::take(&mut *registry) {
        ModelRegistry::Loaded(previous) => Some(previous),
        ModelRegistry::Empty => None,
        ModelRegistry::Loading { .. }
        | ModelRegistry::Unloading(_)
        | ModelRegistry::ResidencyUnknown { .. } => {
            unreachable!("the loading state was rejected while holding the registry lock")
        }
    };
    *registry = ModelRegistry::Loading {
        path: canonical_path.clone(),
        previous,
    };
    Ok(PolicyModelLoadPlan::Inspect {
        selected_path,
        canonical_path: canonical_path.clone(),
        profile,
        expectation,
    })
}

fn sibling_catalog_artifact_path(
    selected_model_path: &Path,
    artifact_name: &str,
) -> Result<PathBuf, IpcFailure> {
    selected_model_path
        .parent()
        .map(|parent| parent.join(artifact_name))
        .ok_or_else(|| {
            IpcFailure::new(
                "catalog_projector_path_invalid",
                "the catalog model has no model-library parent directory",
                false,
            )
        })
}

fn policy_writer_expectation(
    policy: &BuildModelPolicy,
    profile_id: &str,
) -> Result<PolicyWriterExpectation, IpcFailure> {
    let ranked = policy.writer_by_profile_id(profile_id).ok_or_else(|| {
        IpcFailure::new(
            "unknown_policy_model_profile",
            "the requested writer profile is not in this build policy",
            false,
        )
    })?;
    let writer = ranked.writer();
    if writer.role() != ModelRole::Writer || writer.prompt_mode() != PromptMode::Completion {
        return Err(IpcFailure::new(
            "unsupported_policy_model_contract",
            "the selected profile is not an accepted raw-completion writer contract",
            false,
        ));
    }
    Ok(PolicyWriterExpectation {
        profile_id: writer.profile_id().to_owned(),
        rank: ranked.rank(),
        role: writer.role(),
        prompt_mode: writer.prompt_mode(),
        model_sha256: writer.model_sha256(),
        model_file_bytes: writer.model_file_bytes(),
        projector_name: None,
        projector_sha256: None,
        projector_file_bytes: None,
        maximum_context_tokens: Some(AUTOMATIC_WRITER_MAXIMUM_CONTEXT_TOKENS),
    })
}

fn catalog_writer_expectation(catalog_id: &str) -> Result<PolicyWriterExpectation, IpcFailure> {
    let identity = catalog_model_identity(catalog_id).ok_or_else(|| {
        IpcFailure::new(
            "unknown_catalog_model",
            "the requested model is not in this Loom catalog",
            false,
        )
    })?;
    let model_sha256 = identity.model_sha256.parse::<BlobId>().map_err(|_| {
        IpcFailure::new(
            "invalid_embedded_catalog_model",
            "the embedded model catalog contains an invalid SHA-256 identity",
            false,
        )
    })?;
    Ok(PolicyWriterExpectation {
        profile_id: identity.catalog_id.to_owned(),
        rank: 0,
        role: ModelRole::Writer,
        prompt_mode: PromptMode::Completion,
        model_sha256,
        model_file_bytes: identity.model_file_bytes,
        projector_name: Some(identity.projector_name.to_owned()),
        projector_sha256: Some(identity.projector_sha256.to_owned()),
        projector_file_bytes: Some(identity.projector_file_bytes),
        maximum_context_tokens: Some(identity.context_tokens),
    })
}

fn inspect_preverified_policy_file<T>(
    canonical_path: &Path,
    expectation: &PolicyWriterExpectation,
    inspect: impl FnOnce() -> Result<T, IpcFailure>,
) -> Result<T, PolicyInspectionFailure> {
    let verified = VerifiedPolicyFile::open(canonical_path, expectation).map_err(|failure| {
        PolicyInspectionFailure {
            failure,
            native_inspection_started: false,
        }
    })?;
    verified
        .ensure_path_binding()
        .map_err(|failure| PolicyInspectionFailure {
            failure,
            native_inspection_started: false,
        })?;
    let inspected = inspect().map_err(|failure| PolicyInspectionFailure {
        failure,
        native_inspection_started: true,
    })?;
    verified
        .ensure_path_binding()
        .map_err(|failure| PolicyInspectionFailure {
            failure,
            native_inspection_started: true,
        })?;
    Ok(inspected)
}

impl VerifiedPolicyFile {
    fn open(
        canonical_path: &Path,
        expectation: &PolicyWriterExpectation,
    ) -> Result<Self, IpcFailure> {
        ensure_regular_policy_path(canonical_path)?;
        let mut identity = FileIdentityHandle::from_path(canonical_path).map_err(|error| {
            policy_model_io_failure("open the policy model for identity verification", &error)
        })?;
        let stamp =
            policy_file_stamp(&identity.as_file().metadata().map_err(|error| {
                policy_model_io_failure("inspect the opened policy model", &error)
            })?);
        if stamp.len != expectation.model_file_bytes {
            return Err(IpcFailure::new(
                "policy_model_size_mismatch",
                "the opened local file size does not match the selected writer policy",
                false,
            ));
        }
        let digest = hash_policy_model_file(identity.as_file_mut(), expectation.model_file_bytes)?;
        if digest != expectation.model_sha256 {
            return Err(IpcFailure::new(
                "policy_model_digest_mismatch",
                "the local file digest does not match the selected writer policy",
                false,
            ));
        }
        let verified = Self {
            canonical_path: canonical_path.to_path_buf(),
            identity,
            stamp,
        };
        verified.ensure_path_binding()?;
        Ok(verified)
    }

    fn ensure_path_binding(&self) -> Result<(), IpcFailure> {
        ensure_regular_policy_path(&self.canonical_path)?;
        let resolved = self.canonical_path.canonicalize().map_err(|error| {
            policy_model_io_failure("canonicalize the verified policy model", &error)
        })?;
        if resolved != self.canonical_path {
            return Err(policy_model_file_changed());
        }
        let current = FileIdentityHandle::from_path(&self.canonical_path).map_err(|error| {
            policy_model_io_failure("reopen the verified policy model identity", &error)
        })?;
        if current != self.identity {
            return Err(policy_model_file_changed());
        }
        let open_stamp =
            policy_file_stamp(&self.identity.as_file().metadata().map_err(|error| {
                policy_model_io_failure("reinspect the verified open model", &error)
            })?);
        let path_stamp = policy_file_stamp(&current.as_file().metadata().map_err(|error| {
            policy_model_io_failure("reinspect the verified model path", &error)
        })?);
        if open_stamp != self.stamp || path_stamp != self.stamp {
            return Err(policy_model_file_changed());
        }
        Ok(())
    }
}

fn ensure_regular_policy_path(path: &Path) -> Result<(), IpcFailure> {
    let metadata = std::fs::symlink_metadata(path)
        .map_err(|error| policy_model_io_failure("inspect the policy model path", &error))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(IpcFailure::new(
            "policy_model_not_regular_file",
            "the policy model path must name one regular file without a final symlink",
            false,
        ));
    }
    Ok(())
}

fn policy_file_stamp(metadata: &Metadata) -> PolicyFileStamp {
    PolicyFileStamp {
        len: metadata.len(),
        modified: metadata.modified().ok(),
    }
}

fn hash_policy_model_file(file: &mut File, expected_bytes: u64) -> Result<BlobId, IpcFailure> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; POLICY_MODEL_HASH_BUFFER_BYTES];
    let mut observed_bytes = 0_u64;
    loop {
        let read = file
            .read(&mut buffer)
            .map_err(|error| policy_model_io_failure("hash the policy model", &error))?;
        if read == 0 {
            break;
        }
        observed_bytes = observed_bytes
            .checked_add(u64::try_from(read).map_err(|_| {
                IpcFailure::new(
                    "policy_model_size_overflow",
                    "the policy model read size does not fit the platform",
                    false,
                )
            })?)
            .ok_or_else(|| {
                IpcFailure::new(
                    "policy_model_size_overflow",
                    "the policy model byte count overflowed",
                    false,
                )
            })?;
        if observed_bytes > expected_bytes {
            return Err(policy_model_file_changed());
        }
        hasher.update(&buffer[..read]);
    }
    if observed_bytes != expected_bytes {
        return Err(policy_model_file_changed());
    }
    Ok(BlobId::from_bytes(hasher.finalize().into()))
}

fn validate_policy_model_descriptor(
    descriptor: &VerifiedModelDescriptor,
    canonical_path: &Path,
    expectation: &PolicyWriterExpectation,
) -> Result<(), IpcFailure> {
    let descriptor_digest = descriptor.model_sha256.parse::<BlobId>().map_err(|_| {
        IpcFailure::new(
            "policy_model_native_identity_mismatch",
            "native inspection returned an invalid model digest",
            false,
        )
    })?;
    if descriptor.model_path != canonical_path
        || descriptor.model_file_bytes != expectation.model_file_bytes
        || descriptor_digest != expectation.model_sha256
    {
        return Err(IpcFailure::new(
            "policy_model_native_identity_mismatch",
            "native inspection did not return the preverified policy model identity",
            false,
        ));
    }
    match expectation.projector_sha256.as_deref() {
        Some(expected) => {
            let media = &descriptor.capabilities.media;
            if descriptor.projector_sha256.as_deref() != Some(expected)
                || !descriptor.capabilities.chat.is_supported()
                || !media.iter().any(|capability| {
                    capability.kind == loom_backend_llama::VerifiedMediaKind::Image
                })
                || !media.iter().any(|capability| {
                    capability.kind == loom_backend_llama::VerifiedMediaKind::Audio
                })
            {
                return Err(IpcFailure::new(
                    "catalog_projector_identity_mismatch",
                    "native inspection did not prove the pinned Gemma 4 image-and-audio projector",
                    false,
                ));
            }
        }
        None => {
            if descriptor.projector_sha256.is_some() || !descriptor.capabilities.media.is_empty() {
                return Err(IpcFailure::new(
                    "policy_model_unexpected_projector",
                    "this text-only writer policy does not authorize a multimodal projector",
                    false,
                ));
            }
        }
    }
    if expectation.role != ModelRole::Writer
        || expectation.prompt_mode != PromptMode::Completion
        || !descriptor.capabilities.completion_text.is_supported()
        || !descriptor.capabilities.generated_token_ids.is_supported()
    {
        return Err(IpcFailure::new(
            "policy_model_capability_mismatch",
            "native inspection did not prove raw completion and generated-token support required by the writer policy",
            false,
        ));
    }
    // Schema v1 does not encode a chat-support requirement. Do not infer one:
    // a future policy field must be checked here before that contract can be
    // accepted automatically.
    Ok(())
}

fn resolve_policy_model_inspection(
    state: &PluginState,
    canonical_path: &Path,
    profile: &LocalModelProfile,
    inspected: Result<VerifiedModelDescriptor, PolicyInspectionFailure>,
) -> Result<VerifiedModelDescriptor, IpcFailure> {
    match inspected {
        Ok(descriptor) => Ok(descriptor),
        Err(error) => {
            if error.native_inspection_started {
                release_staged_model(state, canonical_path, profile)?;
            } else {
                restore_staged_model(state, canonical_path)?;
            }
            Err(error.failure)
        }
    }
}

fn restore_staged_model(state: &PluginState, path: &Path) -> Result<(), IpcFailure> {
    let mut registry = lock_model_registry(state)?;
    let current = std::mem::take(&mut *registry);
    match current {
        ModelRegistry::Loading {
            path: loading,
            previous,
        } if loading == path => {
            *registry = previous.map_or(ModelRegistry::Empty, ModelRegistry::Loaded);
            Ok(())
        }
        current => {
            *registry = current;
            Err(IpcFailure::new(
                "model_load_state_changed",
                "the selected model changed during policy verification",
                true,
            ))
        }
    }
}

fn policy_model_io_failure(action: &str, error: &std::io::Error) -> IpcFailure {
    IpcFailure::new(
        "policy_model_io_error",
        format!("could not {action}: {error}"),
        true,
    )
}

fn policy_model_file_changed() -> IpcFailure {
    IpcFailure::new(
        "policy_model_file_changed",
        "the policy model changed during identity verification; retry from a stable local file",
        true,
    )
}

fn model_memory_plan_failure(error: &llama_native_types::NativeError) -> IpcFailure {
    let retryable = error.code == llama_native_types::NativeErrorCode::MemoryBudgetExceeded;
    IpcFailure::new("model_memory_plan_refused", error.to_string(), retryable)
}

fn prepare_model_load(model_path: &str, state: &PluginState) -> Result<ModelLoadPlan, IpcFailure> {
    let requested = PathBuf::from(model_path);
    let canonical = requested.canonicalize().map_err(|error| {
        IpcFailure::new(
            "model_path_error",
            format!("the selected model path cannot be opened: {error}"),
            false,
        )
    })?;
    ensure_model_path_in_isolated_library(state, &canonical)?;
    let discovered = discover_loadable_model(state, &canonical)?;
    let selected_path = discovered.selected_path.clone();
    let _lifecycle = lock_model_lifecycle(state)?;
    let mut registry = lock_model_registry(state)?;
    match &*registry {
        ModelRegistry::Loaded(loaded) if loaded.profile.model_path == canonical => {
            return Ok(ModelLoadPlan::Ready(model_summary(
                loaded,
                true,
                &state.build_model_policy,
            )));
        }
        ModelRegistry::Loading { path, .. } => {
            return Err(IpcFailure::new(
                "model_load_in_progress",
                format!("Loom is already verifying {}", path.display()),
                true,
            ));
        }
        ModelRegistry::Unloading(_) => {
            return Err(IpcFailure::new(
                "model_unload_in_progress",
                "wait for the selected local model to finish unloading",
                true,
            ));
        }
        ModelRegistry::ResidencyUnknown { reason } => {
            return Err(model_residency_unknown(reason));
        }
        ModelRegistry::Loaded(_) | ModelRegistry::Empty => {}
    }
    ensure_no_active_generations(state, "switching local models")?;
    let profile = state
        .native_runtime
        .model_profile_for_current_memory(discovered.resolved_path, discovered.file_bytes, 0, None)
        .map_err(|error| model_memory_plan_failure(&error))?;
    let previous = match std::mem::take(&mut *registry) {
        ModelRegistry::Loaded(previous) => Some(previous),
        ModelRegistry::Empty => None,
        ModelRegistry::Loading { .. }
        | ModelRegistry::Unloading(_)
        | ModelRegistry::ResidencyUnknown { .. } => {
            unreachable!("the loading state was rejected while holding the registry lock")
        }
    };
    *registry = ModelRegistry::Loading {
        path: canonical.clone(),
        previous,
    };
    Ok(ModelLoadPlan::Inspect {
        selected_path,
        canonical_path: canonical,
        profile,
    })
}

fn resolve_model_inspection(
    state: &State<'_, PluginState>,
    canonical_path: &Path,
    profile: &LocalModelProfile,
    inspected: Result<Result<VerifiedModelDescriptor, LlamaBackendError>, IpcFailure>,
) -> Result<VerifiedModelDescriptor, IpcFailure> {
    Ok(match inspected {
        Ok(Ok(descriptor)) => descriptor,
        Ok(Err(error)) => {
            release_staged_model(state, canonical_path, profile)?;
            return Err(IpcFailure::backend(&error));
        }
        Err(error) => {
            release_staged_model(state, canonical_path, profile)?;
            return Err(error);
        }
    })
}

fn commit_model_load(
    state: &State<'_, PluginState>,
    canonical_path: &Path,
    loaded: LoadedModel,
) -> Result<ModelCapabilitySummary, IpcFailure> {
    let summary = model_summary(&loaded, true, &state.build_model_policy);
    let mut registry = lock_model_registry(state)?;
    match std::mem::take(&mut *registry) {
        ModelRegistry::Loading { path, previous } if path == canonical_path => {
            if let Some(previous) = previous {
                match state.backend.release_model(&previous.profile) {
                    Ok(ModelRelease::Released { .. }) => {}
                    Ok(ModelRelease::NeverAcquired) => {
                        match state.backend.release_model(&loaded.profile) {
                            Ok(ModelRelease::Released { .. }) => {}
                            Ok(ModelRelease::NeverAcquired) => {
                                let reason = "the previous slot was absent and cleanup could not prove access to the verified staged model's native resident slot".to_owned();
                                *registry = ModelRegistry::ResidencyUnknown {
                                    reason: reason.clone(),
                                };
                                return Err(model_residency_unknown(&reason));
                            }
                            Err(cleanup) => {
                                let reason = format!(
                                    "the previous slot was absent and the verified staged model cleanup failed: {cleanup}"
                                );
                                *registry = ModelRegistry::ResidencyUnknown {
                                    reason: reason.clone(),
                                };
                                return Err(model_residency_unknown(&reason));
                            }
                        }
                        let reason =
                            "the previous selected model had no provably accessible native resident slot"
                                .to_owned();
                        *registry = ModelRegistry::ResidencyUnknown {
                            reason: reason.clone(),
                        };
                        return Err(model_residency_unknown(&reason));
                    }
                    Err(error) => {
                        match state.backend.release_model(&loaded.profile) {
                            Ok(ModelRelease::Released { .. }) => {}
                            Ok(ModelRelease::NeverAcquired) => {
                                let reason = format!(
                                    "the previous model release failed ({error}) and cleanup could not prove access to the verified staged model's native resident slot"
                                );
                                *registry = ModelRegistry::ResidencyUnknown {
                                    reason: reason.clone(),
                                };
                                return Err(model_residency_unknown(&reason));
                            }
                            Err(cleanup) => {
                                let reason = format!(
                                    "the previous model release failed ({error}) and the verified staged model cleanup also failed ({cleanup})"
                                );
                                *registry = ModelRegistry::ResidencyUnknown {
                                    reason: reason.clone(),
                                };
                                return Err(model_residency_unknown(&reason));
                            }
                        }
                        *registry = ModelRegistry::Loaded(previous);
                        return Err(IpcFailure::new(
                            "model_release_failed",
                            format!(
                                "the previous local model could not be released safely: {error}"
                            ),
                            true,
                        ));
                    }
                }
            }
            *registry = ModelRegistry::Loaded(Box::new(loaded));
        }
        current => {
            match state.backend.release_model(&loaded.profile) {
                Ok(ModelRelease::Released { .. }) => {}
                Ok(ModelRelease::NeverAcquired) => {
                    let reason = "the model registry changed during verification and cleanup could not prove access to the verified staged model's native resident slot".to_owned();
                    *registry = ModelRegistry::ResidencyUnknown {
                        reason: reason.clone(),
                    };
                    return Err(model_residency_unknown(&reason));
                }
                Err(cleanup) => {
                    let reason = format!(
                        "the model registry changed during verification and the verified staged model cleanup failed: {cleanup}"
                    );
                    *registry = ModelRegistry::ResidencyUnknown {
                        reason: reason.clone(),
                    };
                    return Err(model_residency_unknown(&reason));
                }
            }
            *registry = current;
            return Err(IpcFailure::new(
                "model_load_state_changed",
                "the selected model changed while native verification was running",
                true,
            ));
        }
    }
    state.emit_timing("model_load_committed");
    Ok(summary)
}

fn model_residency_unknown(reason: &str) -> IpcFailure {
    IpcFailure::new(
        "model_residency_unknown",
        format!(
            "Loom cannot prove that every native model resource was released: {reason}; restart after preserving the manuscript"
        ),
        false,
    )
}

#[tauri::command]
async fn model_unload(state: State<'_, PluginState>) -> Result<ModelUnloadOutcome, IpcFailure> {
    let _application_admission = lock_application_admission(&state, "local model teardown")?;
    let _lifecycle = lock_model_lifecycle(&state)?;
    ensure_no_active_generations(&state, "unloading the local model")?;
    unload_registered_model(&state)
}

fn unload_registered_model(state: &PluginState) -> Result<ModelUnloadOutcome, IpcFailure> {
    let loaded = {
        let mut registry = lock_model_registry(state)?;
        match std::mem::take(&mut *registry) {
            ModelRegistry::Empty => {
                return Ok(ModelUnloadOutcome {
                    model_id: None,
                    resident_slot_released: false,
                });
            }
            loading @ ModelRegistry::Loading { .. } => {
                *registry = loading;
                return Err(IpcFailure::new(
                    "model_load_in_progress",
                    "wait for local model verification to finish before unloading",
                    true,
                ));
            }
            unloading @ ModelRegistry::Unloading(_) => {
                *registry = unloading;
                return Err(IpcFailure::new(
                    "model_unload_in_progress",
                    "wait for the selected local model to finish unloading",
                    true,
                ));
            }
            ModelRegistry::ResidencyUnknown { reason } => {
                let failure = model_residency_unknown(&reason);
                *registry = ModelRegistry::ResidencyUnknown { reason };
                return Err(failure);
            }
            ModelRegistry::Loaded(loaded) => {
                *registry = ModelRegistry::Unloading(loaded.clone());
                loaded
            }
        }
    };
    let release = state.backend.release_model(&loaded.profile);
    let mut registry = lock_model_registry(state)?;
    let current = std::mem::take(&mut *registry);
    let unloading = match current {
        ModelRegistry::Unloading(unloading)
            if unloading.profile.model_path == loaded.profile.model_path =>
        {
            unloading
        }
        current => {
            *registry = current;
            return Err(IpcFailure::new(
                "model_load_state_changed",
                "the selected model changed while native unload was running",
                true,
            ));
        }
    };
    let model_id = unloading.descriptor.stable_model_id.clone();
    match release {
        Ok(ModelRelease::Released { .. }) => {
            *registry = ModelRegistry::Empty;
            Ok(ModelUnloadOutcome {
                model_id: Some(model_id),
                resident_slot_released: true,
            })
        }
        Ok(ModelRelease::NeverAcquired) => {
            let reason =
                "the selected model had no provably accessible native resident slot".to_owned();
            *registry = ModelRegistry::ResidencyUnknown {
                reason: reason.clone(),
            };
            Err(model_residency_unknown(&reason))
        }
        Err(error) => {
            *registry = ModelRegistry::Loaded(unloading);
            Err(IpcFailure::new(
                "model_release_failed",
                format!("the selected local model could not be released safely: {error}"),
                true,
            ))
        }
    }
}

#[allow(clippy::needless_pass_by_value, clippy::too_many_arguments)]
#[tauri::command]
fn model_download_start<R: Runtime>(
    command_id: String,
    url: String,
    file_name: String,
    expected_sha256: String,
    expected_bytes: Option<u64>,
    max_bytes: u64,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<ModelDownloadSnapshot, IpcFailure> {
    ensure_application_running(&state, "a model download")?;
    state.download_workers.reap_finished()?;
    let PreparedModelDownload {
        command_id,
        request,
        spec,
    } = prepare_model_download(
        &state,
        &command_id,
        url,
        file_name,
        &expected_sha256,
        expected_bytes,
        max_bytes,
    )?;
    let application_admission = lock_application_admission(&state, "a model download")?;
    let (reservation, snapshot) = state
        .downloads
        .reserve(spec, now_unix_ms())
        .map_err(|error| IpcFailure::model_download_registry(&error))?;
    match reservation {
        ReservationOutcome::Replayed => {
            drop(application_admission);
            return Ok(snapshot);
        }
        ReservationOutcome::Started => {}
    }
    let worker_reservation = state
        .download_workers
        .reserve(command_id, &application_admission)
        .inspect_err(|failure| {
            let _ = state.downloads.fail(
                command_id,
                failure.message.clone(),
                failure.retryable,
                now_unix_ms(),
            );
        })?;
    emit_model_download_snapshot(
        &app,
        &state.downloads,
        "loom://model-download-progress",
        command_id,
        &snapshot,
    );
    let cancellation = state
        .downloads
        .cancellation(command_id)
        .map_err(|error| IpcFailure::model_download_registry(&error))?;
    start_model_download_worker(
        app,
        &state.downloads,
        command_id,
        request,
        &cancellation,
        worker_reservation,
    )?;
    drop(application_admission);
    Ok(snapshot)
}

fn start_model_download_worker<R: Runtime>(
    app: AppHandle<R>,
    downloads: &Arc<ModelDownloadRegistry>,
    command_id: CommandId,
    request: GgufDownloadRequest,
    cancellation: &DownloadCancellation,
    reservation: DownloadWorkerReservation<'_, '_>,
) -> Result<(), IpcFailure> {
    let worker = spawn_model_download(
        app,
        Arc::clone(downloads),
        command_id,
        request,
        cancellation.clone(),
    )
    .map_err(|error| {
        cancellation.cancel();
        let failure = IpcFailure::new(
            "download_worker_spawn_failed",
            format!("the model download worker could not start: {error}"),
            true,
        );
        let _ = downloads.fail(
            command_id,
            failure.message.clone(),
            failure.retryable,
            now_unix_ms(),
        );
        failure
    })?;
    if let Err(DownloadWorkerAttachError { failure, worker }) =
        reservation.attach(worker, cancellation.clone())
    {
        cancellation.cancel();
        let _ = worker.join();
        let _ = downloads.fail(
            command_id,
            failure.message.clone(),
            failure.retryable,
            now_unix_ms(),
        );
        return Err(failure);
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn prepare_model_download(
    _state: &State<'_, PluginState>,
    command_id: &str,
    url: String,
    file_name: String,
    expected_sha256: &str,
    expected_bytes: Option<u64>,
    max_bytes: u64,
) -> Result<PreparedModelDownload, IpcFailure> {
    let command_id = parse_model_download_command_id(command_id)?;
    if url.is_empty() || url.len() > MAX_MODEL_DOWNLOAD_URL_BYTES {
        return Err(IpcFailure::new(
            "invalid_model_download_url",
            format!(
                "model download URL must contain 1 to {MAX_MODEL_DOWNLOAD_URL_BYTES} UTF-8 bytes"
            ),
            false,
        ));
    }
    if max_bytes == 0 || max_bytes > MAX_MODEL_DOWNLOAD_BYTES {
        return Err(IpcFailure::new(
            "invalid_model_download_limit",
            format!(
                "maximum model download size must be between 1 and {MAX_MODEL_DOWNLOAD_BYTES} bytes"
            ),
            false,
        ));
    }
    if expected_bytes.is_some_and(|bytes| bytes == 0 || bytes > max_bytes) {
        return Err(IpcFailure::new(
            "invalid_model_download_size",
            "expected model size must be positive and no larger than the download limit",
            false,
        ));
    }

    // Validate the display name before it can become a cache path component.
    let _ = model_target_path(Path::new("."), &file_name)
        .map_err(|error| IpcFailure::model_library(&error))?;
    let expected_sha256 = Sha256Digest::from_hex(expected_sha256)
        .map_err(|error| IpcFailure::model_download_request(&error))?;
    let target_path = hf_download::target(&url, &file_name, expected_sha256)
        .map_err(|error| IpcFailure::model_download_request(&error))?;
    let mut request =
        GgufDownloadRequest::new(url, target_path.clone(), expected_sha256, max_bytes);
    request.expected_bytes = expected_bytes;
    validate_gguf_download_request(&request)
        .map_err(|error| IpcFailure::model_download_request(&error))?;
    let request_fingerprint = model_download_fingerprint(&request, &file_name);
    Ok(PreparedModelDownload {
        command_id,
        request,
        spec: ModelDownloadSpec {
            command_id,
            request_fingerprint,
            display_name: file_name,
            target_path,
            expected_sha256: expected_sha256.to_string(),
            expected_bytes,
        },
    })
}

fn spawn_model_download<R: Runtime>(
    app: AppHandle<R>,
    downloads: Arc<ModelDownloadRegistry>,
    command_id: CommandId,
    request: GgufDownloadRequest,
    cancellation: DownloadCancellation,
) -> std::io::Result<JoinHandle<()>> {
    std::thread::Builder::new()
        .name("loom-model-download".to_owned())
        .spawn(move || {
            tauri::async_runtime::block_on(async move {
                let progress_downloads = Arc::clone(&downloads);
                let progress_app = app.clone();
                let result = hf_download::download(&request, &cancellation, move |progress| {
                    match progress_downloads.record_progress(command_id, progress, now_unix_ms()) {
                        Ok(snapshot) => {
                            emit_model_download_snapshot(
                                &progress_app,
                                &progress_downloads,
                                "loom://model-download-progress",
                                command_id,
                                &snapshot,
                            );
                            DownloadControl::Continue
                        }
                        Err(_) => DownloadControl::Cancel,
                    }
                })
                .await;
                let terminal = match result {
                    Ok(result) => downloads.complete(command_id, &result, now_unix_ms()),
                    Err(error) if error.is_cancelled() => {
                        downloads.finish_cancelled(command_id, now_unix_ms())
                    }
                    Err(error) => downloads.fail(
                        command_id,
                        error.to_string(),
                        error.is_retryable(),
                        now_unix_ms(),
                    ),
                };
                match terminal {
                    Ok(snapshot) => emit_model_download_snapshot(
                        &app,
                        &downloads,
                        "loom://model-download-terminal",
                        command_id,
                        &snapshot,
                    ),
                    Err(error) => eprintln!("Loom model download terminal state failed: {error}"),
                }
            });
        })
}

#[tauri::command]
async fn model_download_cancel<R: Runtime>(
    command_id: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<ModelDownloadSnapshot, IpcFailure> {
    let command_id = parse_model_download_command_id(&command_id)?;
    let snapshot = state
        .downloads
        .request_cancel(command_id, now_unix_ms())
        .map_err(|error| IpcFailure::model_download_registry(&error))?;
    if !snapshot.status.is_terminal() {
        emit_model_download_snapshot(
            &app,
            &state.downloads,
            "loom://model-download-progress",
            command_id,
            &snapshot,
        );
    }
    Ok(snapshot)
}

#[tauri::command]
async fn model_download_status(
    command_id: String,
    state: State<'_, PluginState>,
) -> Result<ModelDownloadSnapshot, IpcFailure> {
    let command_id = parse_model_download_command_id(&command_id)?;
    state
        .downloads
        .status(command_id)
        .map_err(|error| IpcFailure::model_download_registry(&error))
}

#[tauri::command]
async fn model_download_list(
    state: State<'_, PluginState>,
) -> Result<Vec<ModelDownloadSnapshot>, IpcFailure> {
    state
        .downloads
        .list()
        .map_err(|error| IpcFailure::model_download_registry(&error))
}

fn parse_model_download_command_id(command_id: &str) -> Result<CommandId, IpcFailure> {
    command_id.parse().map_err(|_| {
        IpcFailure::new(
            "invalid_command_id",
            "model download command ID is not a valid ULID",
            false,
        )
    })
}

fn model_download_fingerprint(request: &GgufDownloadRequest, file_name: &str) -> String {
    let mut bytes = Vec::with_capacity(
        request
            .url
            .len()
            .saturating_add(file_name.len())
            .saturating_add(160),
    );
    append_fingerprint_field(&mut bytes, b"loom-model-download-v1");
    append_fingerprint_field(&mut bytes, request.url.as_bytes());
    append_fingerprint_field(&mut bytes, file_name.as_bytes());
    append_fingerprint_field(&mut bytes, request.expected_sha256.to_string().as_bytes());
    append_fingerprint_field(&mut bytes, &request.max_bytes.to_be_bytes());
    match request.expected_bytes {
        Some(expected) => {
            bytes.push(1);
            bytes.extend_from_slice(&expected.to_be_bytes());
        }
        None => bytes.push(0),
    }
    BlobId::digest(&bytes).to_string()
}

fn append_fingerprint_field(target: &mut Vec<u8>, value: &[u8]) {
    let length = u64::try_from(value.len()).unwrap_or(u64::MAX);
    target.extend_from_slice(&length.to_be_bytes());
    target.extend_from_slice(value);
}

fn emit_model_download_snapshot<R: Runtime>(
    app: &AppHandle<R>,
    registry: &ModelDownloadRegistry,
    event: &str,
    command_id: CommandId,
    snapshot: &ModelDownloadSnapshot,
) {
    if app.emit(event, snapshot.clone()).is_err()
        && let Err(error) = registry.record_delivery_failure(command_id)
    {
        eprintln!("Loom model download event reconciliation failed: {error}");
    }
}

fn discover_loadable_model(
    state: &PluginState,
    canonical: &Path,
) -> Result<loom_backend_llama::DiscoveredGguf, IpcFailure> {
    let options = desktop_model_discovery_options(state)?;
    let report = discover_gguf_models(&options)
        .map_err(|error| IpcFailure::new("model_discovery_error", error.to_string(), false))?;
    let model = report
        .models
        .into_iter()
        .find(|model| model.resolved_path == canonical)
        .ok_or_else(|| {
            IpcFailure::new(
                "model_not_discovered",
                "the selected path is not one of Loom's bounded, local GGUF discoveries",
                false,
            )
        })?;
    if !matches!(model.header, GgufHeaderStatus::Verified) {
        return Err(IpcFailure::new(
            "model_header_unverified",
            "the selected file does not have a verified GGUF container header",
            false,
        ));
    }
    Ok(model)
}

/// Reopens one exact path for the closed build-policy loader.
///
/// Unlike manual loading, this does not depend on the process-local path
/// registry: a verified choice must survive an application restart. The path
/// still cannot become a writer merely by naming a GGUF. The caller binds it
/// to an embedded profile first, then enforces exact file size, a SHA-256 over
/// an open identity handle, unchanged path identity, native inspection, and
/// the required raw-completion capabilities before committing residency.
fn discover_strict_policy_candidate(
    selected_path: &Path,
) -> Result<loom_backend_llama::DiscoveredGguf, IpcFailure> {
    let canonical = selected_path.canonicalize().map_err(|error| {
        IpcFailure::new(
            "policy_model_path_error",
            format!("the policy model path cannot be opened: {error}"),
            false,
        )
    })?;
    let report = discover_gguf_models(&ModelDiscoveryOptions {
        hugging_face_cache_roots: Vec::new(),
        user_paths: vec![selected_path.to_path_buf()],
        max_entries: 1,
        max_depth: 1,
    })
    .map_err(|error| IpcFailure::new("model_discovery_error", error.to_string(), false))?;
    let model = report.models.into_iter().next().ok_or_else(|| {
        IpcFailure::new(
            "policy_model_not_found",
            "the remembered writing model is no longer a readable local GGUF file",
            false,
        )
    })?;
    if model.resolved_path != canonical || !matches!(model.header, GgufHeaderStatus::Verified) {
        return Err(IpcFailure::new(
            "policy_model_header_unverified",
            "the remembered writing model no longer has the expected local GGUF identity",
            false,
        ));
    }
    Ok(model)
}

fn desktop_model_discovery_options(
    state: &PluginState,
) -> Result<ModelDiscoveryOptions, IpcFailure> {
    let mut options = base_desktop_model_discovery_options(state.isolate_model_discovery);
    if !state.isolate_model_discovery
        && let Some(path) = std::env::var_os("LOOM_GGUF_MODEL_PATH")
    {
        options.user_paths.push(PathBuf::from(path));
    }
    if let Some(root) = &state.app_local_data_root {
        options.user_paths.push(root.join("models"));
    }
    if !state.isolate_model_discovery {
        options.user_paths.extend(
            state
                .user_model_paths
                .lock()
                .map_err(|_| {
                    IpcFailure::new(
                        "model_path_registry_poisoned",
                        "the selected-model registry entered an invalid state; restart Loom",
                        false,
                    )
                })?
                .iter()
                .cloned(),
        );
    }
    Ok(options)
}

fn base_desktop_model_discovery_options(isolate: bool) -> ModelDiscoveryOptions {
    let mut options = ModelDiscoveryOptions::default();
    if isolate {
        options.hugging_face_cache_roots.clear();
    }
    options.max_entries = options.max_entries.min(20_000);
    options.max_depth = options.max_depth.min(12);
    options
}

fn ensure_model_path_in_isolated_library(
    state: &PluginState,
    canonical_path: &Path,
) -> Result<(), IpcFailure> {
    ensure_model_path_in_isolated_library_from(
        state.isolate_model_discovery,
        state.app_local_data_root.as_deref(),
        canonical_path,
    )
}

fn ensure_model_path_in_isolated_library_from(
    isolate: bool,
    app_local_data_root: Option<&Path>,
    canonical_path: &Path,
) -> Result<(), IpcFailure> {
    if !isolate {
        return Ok(());
    }
    let model_library = app_local_data_root
        .ok_or_else(|| {
            IpcFailure::new(
                "isolated_model_library_unavailable",
                "acceptance model discovery requires an isolated application data root",
                false,
            )
        })?
        .join("models");
    let metadata = model_library.symlink_metadata().map_err(|_| {
        IpcFailure::new(
            "isolated_model_library_unavailable",
            "acceptance model loading requires an existing isolated models directory",
            false,
        )
    })?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(IpcFailure::new(
            "isolated_model_library_unavailable",
            "acceptance model loading requires a real isolated models directory",
            false,
        ));
    }
    let model_library = model_library.canonicalize().map_err(|_| {
        IpcFailure::new(
            "isolated_model_library_unavailable",
            "acceptance model loading requires an existing isolated models directory",
            false,
        )
    })?;
    if canonical_path.starts_with(&model_library) {
        Ok(())
    } else {
        Err(IpcFailure::new(
            "model_outside_isolated_library",
            "acceptance mode will load models only from its isolated models directory",
            false,
        ))
    }
}

fn remember_user_model_path(
    state: &State<'_, PluginState>,
    path: PathBuf,
) -> Result<(), IpcFailure> {
    state
        .user_model_paths
        .lock()
        .map_err(|_| {
            IpcFailure::new(
                "model_path_registry_poisoned",
                "the selected-model registry entered an invalid state; restart Loom",
                false,
            )
        })?
        .insert(path);
    Ok(())
}

fn release_staged_model(
    state: &PluginState,
    path: &Path,
    profile: &LocalModelProfile,
) -> Result<(), IpcFailure> {
    let release = state.backend.release_model(profile);
    let mut registry = lock_model_registry(state)?;
    let current = std::mem::take(&mut *registry);
    match current {
        ModelRegistry::Loading {
            path: loading,
            previous,
        } if loading == path => match release {
            Ok(ModelRelease::Released { .. }) => {
                *registry = previous.map_or(ModelRegistry::Empty, ModelRegistry::Loaded);
            }
            Ok(ModelRelease::NeverAcquired) => {
                // Native inspection can fail before host acquisition. The
                // runtime's independent ledger proves that this exact staged
                // attempt never became resident, so restoring the previous
                // registry is safe and preserves the useful inspection error.
                *registry = previous.map_or(ModelRegistry::Empty, ModelRegistry::Loaded);
            }
            Err(error) => {
                let reason = format!("rejected staged model cleanup failed: {error}");
                *registry = ModelRegistry::ResidencyUnknown {
                    reason: reason.clone(),
                };
                return Err(model_residency_unknown(&reason));
            }
        },
        current => match release {
            Ok(ModelRelease::Released { .. }) => {
                *registry = current;
                return Err(IpcFailure::new(
                    "model_load_state_changed",
                    "the selected model changed while native verification was running",
                    true,
                ));
            }
            Ok(ModelRelease::NeverAcquired) => {
                let reason = "the model registry changed during rejected-model cleanup and cleanup could not prove access to the staged native resident slot".to_owned();
                *registry = ModelRegistry::ResidencyUnknown {
                    reason: reason.clone(),
                };
                return Err(model_residency_unknown(&reason));
            }
            Err(error) => {
                let reason = format!(
                    "the model registry changed during rejected-model cleanup, which then failed: {error}"
                );
                *registry = ModelRegistry::ResidencyUnknown {
                    reason: reason.clone(),
                };
                return Err(model_residency_unknown(&reason));
            }
        },
    }
    Ok(())
}

fn model_summary(
    model: &LoadedModel,
    header_verified: bool,
    build_model_policy: &BuildModelPolicy,
) -> ModelCapabilitySummary {
    let policy_verified = build_model_policy
        .matching_writer(
            &model.descriptor.model_sha256,
            model.descriptor.model_file_bytes,
        )
        .map(|matched| PolicyProfileSummary {
            profile_id: matched.writer().profile_id().to_owned(),
            rank: matched.rank(),
        });
    ModelCapabilitySummary {
        model_id: model.descriptor.stable_model_id.clone(),
        display_name: model.descriptor.display_name.clone(),
        local: true,
        loaded: true,
        chat: model.descriptor.capabilities.chat.is_supported(),
        completion: model.descriptor.capabilities.completion_text.is_supported(),
        fill_in_middle: model
            .descriptor
            .capabilities
            .fill_in_middle_contract_id
            .is_some(),
        output_tokens: model
            .descriptor
            .capabilities
            .generated_token_ids
            .is_supported(),
        logprobs: !model
            .descriptor
            .capabilities
            .log_probability_stages
            .is_empty(),
        model_path: model.selected_path.to_string_lossy().into_owned(),
        file_bytes: model.descriptor.model_file_bytes,
        header_verified,
        architecture: model.descriptor.architecture.clone(),
        context_tokens: Some(model.descriptor.context_tokens),
        model_sha256: Some(model.descriptor.model_sha256.clone()),
        projector_present: Some(model.descriptor.projector_sha256.is_some()),
        projector_sha256: model.descriptor.projector_sha256.clone(),
        media_kinds: model
            .descriptor
            .capabilities
            .media
            .iter()
            .map(|media| match media.kind {
                loom_backend_llama::VerifiedMediaKind::Image => "image",
                loom_backend_llama::VerifiedMediaKind::Audio => "audio",
            })
            .collect(),
        // Once native inspection has produced an exact digest, a size-only
        // hint has served its purpose and must not survive a mismatch.
        policy_candidate: None,
        tested_profile: policy_verified
            .as_ref()
            .map(|profile| profile.profile_id.clone()),
        policy_verified,
    }
}

fn policy_candidate_summary(
    policy: &BuildModelPolicy,
    model_file_bytes: u64,
) -> Option<PolicyProfileSummary> {
    policy
        .unverified_size_candidate(model_file_bytes)
        .map(|candidate| PolicyProfileSummary {
            profile_id: candidate.writer().profile_id().to_owned(),
            rank: candidate.rank(),
        })
}

fn completion_operation_phase(phase: GenerationOperationPhase) -> &'static str {
    match phase {
        GenerationOperationPhase::Reserved => "reserved",
        GenerationOperationPhase::Queued => "queued",
        GenerationOperationPhase::Running => "running",
        GenerationOperationPhase::Terminal => "terminal",
        GenerationOperationPhase::Released => "released",
    }
}

fn completion_terminal_class(class: GenerationTerminalClass) -> &'static str {
    match class {
        GenerationTerminalClass::Completed => "completed",
        GenerationTerminalClass::Cancelled => "cancelled",
        GenerationTerminalClass::Failed => "failed",
    }
}

fn completion_terminal_snapshot(terminal: GenerationTerminalRecord) -> CompletionTerminalSnapshot {
    CompletionTerminalSnapshot {
        operation_id: terminal.identity.operation_id,
        attempt_id: terminal.identity.attempt_id,
        sequence: terminal.identity.sequence.to_string(),
        class: completion_terminal_class(terminal.class),
    }
}

fn completion_operation_snapshots(
    state: &PluginState,
    routes: &[ActiveGenerationRoute],
    progress_by_run: &BTreeMap<GenerationRunId, StoredGenerationProgressText>,
) -> Result<Option<Vec<CompletionOperationSnapshot>>, IpcFailure> {
    let mut families = BTreeMap::<
        String,
        (
            GenerationFamilyIdentity,
            Vec<CompletionOperationBranchSnapshot>,
        ),
    >::new();
    for route in routes {
        let request_id = route.identity.request_id.clone();
        let family = families
            .entry(request_id)
            .or_insert_with(|| (route.identity.clone(), Vec::new()));
        if family.0 != route.identity {
            return Err(IpcFailure::new(
                "generation_lifecycle_identity_mismatch",
                "active generation routes disagree about their owning family",
                false,
            ));
        }
        let progress = progress_by_run.get(&route.run_id).ok_or_else(|| {
            IpcFailure::new(
                "generation_provenance_missing",
                "an active generation route has no durable progress projection",
                false,
            )
        })?;
        if progress.run_id != route.run_id || progress.branch_id != route.branch_id {
            return Err(IpcFailure::new(
                "generation_lifecycle_identity_mismatch",
                "an active generation route disagrees with its durable progress identity",
                false,
            ));
        }
        let partial_text = match progress.last_text_delta_sequence {
            Some(sequence) => Some(CompletionPartialTextSnapshot {
                sequence: sequence.to_string(),
                utf8_byte_len: u64::try_from(progress.text.len())
                    .map_err(|_| {
                        IpcFailure::new(
                            "generation_progress_size_overflow",
                            "the cumulative generation progress length does not fit u64",
                            false,
                        )
                    })?
                    .to_string(),
                text: progress.text.clone(),
            }),
            None if progress.text.is_empty() => None,
            None => {
                return Err(IpcFailure::new(
                    "generation_provenance_corrupt",
                    "durable generation progress has text without a text-delta sequence",
                    false,
                ));
            }
        };
        family.1.push(CompletionOperationBranchSnapshot {
            run_id: route.run_id.to_string(),
            branch_id: route.branch_id.to_string(),
            partial_text,
        });
    }

    let mut snapshots = Vec::with_capacity(families.len());
    for (request_id, (_identity, branches)) in families {
        let Some(operation) = state
            .generation_lifecycle
            .current_snapshot(&request_id)
            .map_err(|error| {
                IpcFailure::new(
                    "generation_lifecycle_observation_failed",
                    error.to_string(),
                    false,
                )
            })?
        else {
            return Ok(None);
        };
        snapshots.push(completion_operation_snapshot(
            request_id, operation, branches,
        )?);
    }
    Ok(Some(snapshots))
}

fn completion_operation_snapshot(
    request_id: String,
    operation: GenerationOperationSnapshot,
    branches: Vec<CompletionOperationBranchSnapshot>,
) -> Result<CompletionOperationSnapshot, IpcFailure> {
    if operation.identity.operation_id != request_id
        || operation.authoritative_terminal != operation.final_projection
        || operation
            .authoritative_terminal
            .as_ref()
            .is_some_and(|terminal| terminal.identity != operation.identity)
        || operation
            .final_projection
            .as_ref()
            .is_some_and(|terminal| terminal.identity != operation.identity)
    {
        return Err(IpcFailure::new(
            "generation_lifecycle_identity_mismatch",
            "the generation supervisor returned facts for another operation attempt",
            false,
        ));
    }
    Ok(CompletionOperationSnapshot {
        request_id,
        attempt_id: operation.identity.attempt_id,
        operation_sequence: operation.identity.sequence.to_string(),
        phase: completion_operation_phase(operation.phase),
        cancellation_requested: operation.cancellation_requested,
        authoritative_terminal: operation
            .authoritative_terminal
            .map(completion_terminal_snapshot),
        final_projection: operation.final_projection.map(completion_terminal_snapshot),
        progress_sequences: operation
            .progress_projection
            .into_iter()
            .map(|sequence| sequence.to_string())
            .collect(),
        branches,
    })
}

fn ensure_registered_completion_document(
    store: &ProjectStore,
    document_id: DocumentId,
) -> Result<(), IpcFailure> {
    if store
        .document_is_registered(document_id)
        .map_err(IpcFailure::store)?
    {
        return Ok(());
    }
    Err(IpcFailure::new(
        "document_not_found",
        "the requested completion document is not registered in this project",
        false,
    ))
}

fn parse_observed_completion_runs(
    observed_run_ids: &[String],
) -> Result<BTreeSet<GenerationRunId>, IpcFailure> {
    if observed_run_ids.len() > DEFAULT_MAX_ACTIVE_GENERATION_BRANCHES {
        return Err(IpcFailure::new(
            "completion_snapshot_observed_limit",
            "the completion snapshot observes at most the active-generation capacity",
            false,
        ));
    }
    let parsed = observed_run_ids
        .iter()
        .map(|run_id| parse_generation_run_id(run_id))
        .collect::<Result<BTreeSet<_>, IpcFailure>>()?;
    if parsed.len() != observed_run_ids.len() {
        return Err(IpcFailure::new(
            "completion_snapshot_duplicate_run",
            "the completion snapshot repeated an observed generation run",
            false,
        ));
    }
    Ok(parsed)
}

struct CompletionStoreProjection {
    page: StoredBranchPage,
    requested_summaries: Vec<StoredBranchSummary>,
    progress_by_run: BTreeMap<GenerationRunId, StoredGenerationProgressText>,
}

fn read_completion_store_projection(
    state: &PluginState,
    project_id: &str,
    session_id: &str,
    document_id: DocumentId,
    routes: &[ActiveGenerationRoute],
    observed_run_ids: &BTreeSet<GenerationRunId>,
) -> Result<CompletionStoreProjection, IpcFailure> {
    let mut session = lock_session(state)?;
    let store = require_bound_store(&mut session, project_id, session_id)?;
    ensure_registered_completion_document(store, document_id)?;
    let page = store
        .branch_page(document_id, None, COMPLETION_SNAPSHOT_BRANCH_LIMIT)
        .map_err(IpcFailure::store)?;
    let active_routes_by_run = routes
        .iter()
        .map(|route| (route.run_id, route))
        .collect::<BTreeMap<_, _>>();
    let progress_by_run = active_routes_by_run
        .iter()
        .map(|(&run_id, route)| {
            let progress = store
                .generation_progress_text(document_id, run_id)
                .map_err(IpcFailure::store)?;
            if progress.branch_id != route.branch_id {
                return Err(IpcFailure::new(
                    "generation_lifecycle_identity_mismatch",
                    "an active generation route disagrees with its durable progress identity",
                    false,
                ));
            }
            Ok((run_id, progress))
        })
        .collect::<Result<BTreeMap<_, _>, IpcFailure>>()?;
    let requested_run_ids = active_routes_by_run
        .keys()
        .copied()
        .chain(observed_run_ids.iter().copied())
        .collect::<BTreeSet<_>>();
    let requested_summaries = requested_run_ids
        .into_iter()
        .map(|run_id| {
            let summary = store
                .branch_summary(document_id, run_id)
                .map_err(IpcFailure::store)?
                .ok_or_else(|| {
                    IpcFailure::new(
                        "generation_provenance_missing",
                        "an observed generation run has no durable branch occurrence",
                        false,
                    )
                })?;
            if active_routes_by_run
                .get(&run_id)
                .is_some_and(|route| summary.branch_id != route.branch_id)
            {
                return Err(IpcFailure::new(
                    "generation_lifecycle_identity_mismatch",
                    "an active generation route disagrees with its durable branch identity",
                    false,
                ));
            }
            Ok(summary)
        })
        .collect::<Result<Vec<_>, IpcFailure>>()?;
    Ok(CompletionStoreProjection {
        page,
        requested_summaries,
        progress_by_run,
    })
}

fn completion_snapshot_for(
    state: &PluginState,
    project_id: &str,
    session_id: &str,
    document_id: &str,
    observed_run_ids: &[String],
) -> Result<CompletionSnapshot, IpcFailure> {
    let document_id = parse_document_id(document_id)?;
    let observed_run_ids = parse_observed_completion_runs(observed_run_ids)?;
    let (project_identity, session_identity) = {
        let mut session = lock_session(state)?;
        let store = require_bound_store(&mut session, project_id, session_id)?;
        (store.manifest().project_id, parse_command_id(session_id)?)
    };

    for _ in 0..COMPLETION_SNAPSHOT_CAPTURE_ATTEMPTS {
        let routes_before = state
            .generations
            .active_routes_for_document(project_identity, session_identity, document_id)
            .map_err(|error| IpcFailure::generation_registry(&error))?;
        let projection = read_completion_store_projection(
            state,
            project_id,
            session_id,
            document_id,
            &routes_before,
            &observed_run_ids,
        )?;
        let routes_after = state
            .generations
            .active_routes_for_document(project_identity, session_identity, document_id)
            .map_err(|error| IpcFailure::generation_registry(&error))?;
        if routes_before != routes_after {
            continue;
        }
        let Some(active_operations) =
            completion_operation_snapshots(state, &routes_after, &projection.progress_by_run)?
        else {
            let current_routes = state
                .generations
                .active_routes_for_document(project_identity, session_identity, document_id)
                .map_err(|registry_error| IpcFailure::generation_registry(&registry_error))?;
            if current_routes != routes_after {
                continue;
            }
            return Err(IpcFailure::new(
                "generation_lifecycle_missing",
                "an active generation family has no authoritative supervisor operation",
                false,
            ));
        };
        let active_run_ids = routes_after
            .iter()
            .map(|route| route.run_id)
            .collect::<BTreeSet<_>>();
        let mut durable_summaries = projection.page.branches;
        let mut included_run_ids = durable_summaries
            .iter()
            .map(|summary| summary.run_id)
            .collect::<BTreeSet<_>>();
        for summary in projection.requested_summaries {
            if included_run_ids.insert(summary.run_id) {
                durable_summaries.push(summary);
            }
        }
        let branches = durable_summaries
            .into_iter()
            .map(|summary| {
                let active = active_run_ids.contains(&summary.run_id);
                branch_summary_snapshot(summary, active)
            })
            .collect();
        return Ok(CompletionSnapshot {
            project_id: project_identity.to_string(),
            session_id: session_identity.to_string(),
            document_id: document_id.to_string(),
            active_operations,
            branches,
            next_cursor: projection.page.next_cursor.map(BranchCursorSnapshot::from),
            has_more: projection.page.has_more,
        });
    }
    Err(IpcFailure::new(
        "completion_snapshot_changed",
        "generation routes changed while the completion snapshot was captured; retry the read",
        true,
    ))
}

#[tauri::command]
async fn completion_snapshot(
    project_id: String,
    session_id: String,
    document_id: String,
    observed_run_ids: Vec<String>,
    state: State<'_, PluginState>,
) -> Result<CompletionSnapshot, IpcFailure> {
    completion_snapshot_for(
        &state,
        &project_id,
        &session_id,
        &document_id,
        &observed_run_ids,
    )
}

#[tauri::command]
async fn branch_page(
    project_id: String,
    session_id: String,
    document_id: String,
    after: Option<BranchCursorSnapshot>,
    limit: u32,
    state: State<'_, PluginState>,
) -> Result<BranchPageSnapshot, IpcFailure> {
    let document_id = document_id.parse::<DocumentId>().map_err(|_| {
        IpcFailure::new(
            "invalid_document_id",
            "document ID is not a valid ULID",
            false,
        )
    })?;
    let after = after.map(BranchPageCursor::try_from).transpose()?;
    let limit = usize::try_from(limit).map_err(|_| {
        IpcFailure::new(
            "invalid_branch_page_limit",
            "branch page limit does not fit this platform",
            false,
        )
    })?;
    let page = {
        let mut session = lock_session(&state)?;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        store
            .branch_page(document_id, after, limit)
            .map_err(IpcFailure::store)?
    };
    let branches = page
        .branches
        .into_iter()
        .map(|summary| {
            let active = state
                .generations
                .route_for_run(summary.run_id)
                .map_err(|error| IpcFailure::generation_registry(&error))?
                .is_some();
            Ok(branch_summary_snapshot(summary, active))
        })
        .collect::<Result<Vec<_>, IpcFailure>>()?;
    Ok(BranchPageSnapshot {
        branches,
        next_cursor: page.next_cursor.map(BranchCursorSnapshot::from),
        has_more: page.has_more,
    })
}

#[tauri::command]
async fn branch_get(
    project_id: String,
    session_id: String,
    document_id: String,
    run_id: String,
    state: State<'_, PluginState>,
) -> Result<Option<BranchSummarySnapshot>, IpcFailure> {
    let document_id = parse_document_id(&document_id)?;
    let run_id = parse_generation_run_id(&run_id)?;
    let summary = {
        let mut session = lock_session(&state)?;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        store
            .branch_summary(document_id, run_id)
            .map_err(IpcFailure::store)?
    };
    summary
        .map(|summary| {
            let active = state
                .generations
                .route_for_run(summary.run_id)
                .map_err(|error| IpcFailure::generation_registry(&error))?
                .is_some();
            Ok(branch_summary_snapshot(summary, active))
        })
        .transpose()
}

#[tauri::command]
async fn branch_body(
    project_id: String,
    session_id: String,
    document_id: String,
    run_id: String,
    max_bytes: u32,
    state: State<'_, PluginState>,
) -> Result<Option<BranchBodySnapshot>, IpcFailure> {
    let document_id = parse_document_id(&document_id)?;
    let run_id = parse_generation_run_id(&run_id)?;
    let (summary, body) = {
        let mut session = lock_session(&state)?;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        let summary = store
            .branch_summary(document_id, run_id)
            .map_err(IpcFailure::store)?;
        let body = store
            .branch_body(document_id, run_id, u64::from(max_bytes))
            .map_err(IpcFailure::store)?;
        (summary, body)
    };
    match body {
        None => Ok(None),
        Some(body) => {
            let summary = summary.ok_or_else(|| {
                IpcFailure::new(
                    "corrupt_branch_body_identity",
                    "the stored branch body has no immutable branch occurrence",
                    false,
                )
            })?;
            branch_body_snapshot(body, summary).map(Some)
        }
    }
}

fn branch_snapshot(record: StoredBranchRecord, active: bool) -> BranchSnapshot {
    BranchSnapshot {
        run_id: record.run_id.to_string(),
        branch_id: record.branch_id.to_string(),
        weave_command_id: record.weave_command_id.map(|id| id.to_string()),
        document_id: record.document_id.to_string(),
        candidate_id: record.candidate_id.map(|id| id.to_string()),
        source_revision_id: record.source_revision_id.to_string(),
        target_start_byte: record.target_range.start,
        target_end_byte: record.target_range.end,
        text: record.output_text.unwrap_or_default(),
        output_blob_id: record.output_blob_id.map(|id| id.to_string()),
        output_byte_len: record.output_byte_len,
        status: branch_status(record.status, active),
        seed: record.seed.to_string(),
        model_id: record.model_identifier,
        selection: record.selection.map(selection_label),
        error: record.error,
        error_truncated: false,
        created_at_unix_ms: record.created_at_ms,
    }
}

fn branch_summary_snapshot(summary: StoredBranchSummary, active: bool) -> BranchSummarySnapshot {
    BranchSummarySnapshot {
        run_id: summary.run_id.to_string(),
        branch_id: summary.branch_id.to_string(),
        weave_command_id: summary.weave_command_id.map(|id| id.to_string()),
        document_id: summary.document_id.to_string(),
        candidate_id: summary.candidate_id.map(|id| id.to_string()),
        source_revision_id: summary.source_revision_id.to_string(),
        target_start_byte: summary.target_range.start,
        target_end_byte: summary.target_range.end,
        output_blob_id: summary.output_blob_id.map(|id| id.to_string()),
        output_byte_len: summary.output_byte_len,
        status: branch_status(summary.status, active),
        seed: summary.seed.map(|seed| seed.to_string()),
        model_id: summary.model_identifier,
        selection: summary.selection.map(selection_label),
        error: summary.error,
        error_truncated: summary.error_truncated,
        created_at_unix_ms: summary.created_at_ms,
    }
}

fn branch_body_snapshot(
    body: StoredBranchBody,
    summary: StoredBranchSummary,
) -> Result<BranchBodySnapshot, IpcFailure> {
    if summary.run_id != body.run_id
        || summary.output_blob_id != Some(body.output_blob_id)
        || summary.output_byte_len != Some(body.byte_len)
    {
        return Err(IpcFailure::new(
            "corrupt_branch_body_identity",
            "the stored branch body does not match its immutable branch occurrence",
            false,
        ));
    }
    let candidate_id = summary.candidate_id.ok_or_else(|| {
        IpcFailure::new(
            "corrupt_branch_body_identity",
            "the stored branch body has no candidate identity",
            false,
        )
    })?;
    let seed = summary.seed.ok_or_else(|| {
        IpcFailure::new(
            "corrupt_branch_body_identity",
            "the stored branch body has no sampler identity",
            false,
        )
    })?;
    let model_id = summary.model_identifier.ok_or_else(|| {
        IpcFailure::new(
            "corrupt_branch_body_identity",
            "the stored branch body has no model identity",
            false,
        )
    })?;
    Ok(BranchBodySnapshot {
        run_id: body.run_id.to_string(),
        branch_id: summary.branch_id.to_string(),
        document_id: summary.document_id.to_string(),
        candidate_id: candidate_id.to_string(),
        source_revision_id: summary.source_revision_id.to_string(),
        target_start_byte: summary.target_range.start,
        target_end_byte: summary.target_range.end,
        seed: seed.to_string(),
        model_id,
        created_at_unix_ms: summary.created_at_ms,
        output_blob_id: body.output_blob_id.to_string(),
        byte_len: body.byte_len,
        text: body.text,
    })
}

fn branch_status(status: StoredBranchStatus, active: bool) -> &'static str {
    match status {
        StoredBranchStatus::Interrupted if active => "generating",
        StoredBranchStatus::Interrupted => "interrupted",
        StoredBranchStatus::Completed => "ready",
        StoredBranchStatus::Cancelled => "cancelled",
        StoredBranchStatus::Failed => "failed",
        StoredBranchStatus::Pruned => "pruned",
        StoredBranchStatus::Rejected => "rejected",
    }
}

const fn selection_label(selection: SelectionDecision) -> &'static str {
    match selection {
        SelectionDecision::KeepAlternative => "keep_alternative",
        SelectionDecision::Promote => "promote",
        SelectionDecision::Reject => "reject",
    }
}

fn branch_records_for_runs(
    store: &ProjectStore,
    document_id: DocumentId,
    run_ids: &[GenerationRunId],
) -> Result<Vec<StoredBranchRecord>, IpcFailure> {
    if run_ids.len() > 4 {
        return Err(IpcFailure::new(
            "generation_provenance_mismatch",
            "a recorded manual Weave family exceeds the four-branch recovery limit",
            false,
        ));
    }
    run_ids
        .iter()
        .map(|&run_id| {
            store
                .branch_record(document_id, run_id, MAX_BRANCH_BODY_BYTES)
                .map_err(IpcFailure::store)?
                .ok_or_else(|| {
                    IpcFailure::new(
                        "generation_provenance_missing",
                        "the recorded Weave family is missing a durable branch projection",
                        false,
                    )
                })
        })
        .collect()
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn replay_weave_if_recorded(
    state: &State<'_, PluginState>,
    project_id: &str,
    session_id: &str,
    command_id: CommandId,
    document_id: DocumentId,
    relative_path: &str,
    source_revision_id: RevisionId,
    expected_visible_blob_id: BlobId,
    cursor_byte: u64,
    policy: &ValidatedWeavePolicy,
) -> Result<Option<WeaveStarted>, IpcFailure> {
    let replay = {
        let mut session = lock_session(state)?;
        let store = require_bound_store(&mut session, project_id, session_id)?;
        let Some(family) = store
            .generation_family_for_command(command_id)
            .map_err(IpcFailure::store)?
        else {
            return Ok(None);
        };
        let document_kind = store
            .list_documents()
            .map_err(IpcFailure::store)?
            .into_iter()
            .find(|document| {
                document.document_id == document_id && document.relative_path == relative_path
            })
            .map(|document| document.kind);
        let resolved = document_kind
            .map(|kind| policy.bind_document_kind(kind))
            .transpose()?;
        let source_bytes = store
            .reconstruct_revision(source_revision_id)
            .map_err(IpcFailure::store)?;
        let cursor = usize::try_from(cursor_byte).map_err(|_| {
            IpcFailure::new(
                "idempotency_conflict",
                "the recorded Weave cursor exceeds this platform's addressable range",
                false,
            )
        })?;
        let source_text = std::str::from_utf8(&source_bytes).map_err(|_| {
            IpcFailure::new(
                "generation_provenance_mismatch",
                "the recorded Weave source revision is not valid UTF-8",
                false,
            )
        })?;
        let expected_range = ByteRange::new(cursor_byte, cursor_byte).ok_or_else(|| {
            IpcFailure::new(
                "idempotency_conflict",
                "the replayed Weave cursor range is invalid",
                false,
            )
        })?;
        let speculation = family
            .generations
            .first()
            .map(|started| {
                recorded_loompad_batch(store, started.generation.context_recipe_artifact_id)
            })
            .transpose()?
            .flatten();
        for started in &family.generations {
            if recorded_loompad_batch(store, started.generation.context_recipe_artifact_id)?
                != speculation
            {
                return Err(IpcFailure::new(
                    "generation_provenance_mismatch",
                    "a Weave family has inconsistent idle-choice provenance",
                    false,
                ));
            }
        }
        let policy_matches = if let Some(batch) = &speculation {
            policy.matches_loompad_batch(batch)
        } else {
            let mut matches = !matches!(
                policy,
                ValidatedWeavePolicy::LoompadV2 { .. }
                    | ValidatedWeavePolicy::LoompadVisualV3 { .. }
                    | ValidatedWeavePolicy::LoompadVisualV4 { .. }
            );
            for started in &family.generations {
                if recorded_weave_first_word_choices(
                    store,
                    started.generation.context_recipe_artifact_id,
                )? != policy.first_word_choices()
                {
                    matches = false;
                }
            }
            matches
        };
        let family_matches = policy_matches
            && resolved.is_some_and(|resolved| {
                family.generations.len() == resolved.branch_count as usize
                    && family.receipt.source_revision_id == Some(source_revision_id)
                    && BlobId::digest(&source_bytes) == expected_visible_blob_id
                    && cursor <= source_text.len()
                    && source_text.is_char_boundary(cursor)
                    && family
                        .generations
                        .iter()
                        .enumerate()
                        .all(|(index, started)| {
                            let Ok(case_index) = u32::try_from(index) else {
                                return false;
                            };
                            let (run_id, branch_id) = derive_weave_case_ids(command_id, case_index);
                            let sampling = sampling_for_weave_case(
                                command_id,
                                case_index,
                                resolved.max_tokens,
                                resolved.temperature,
                                resolved.preset,
                            );
                            serde_json::from_value::<SamplingConfig>(
                                started.generation.sampling.clone(),
                            )
                            .is_ok_and(|recorded_sampling| {
                                started.generation.run_id == run_id
                                    && started.generation.branch_id == branch_id
                                    && started.generation.document_id == document_id
                                    && started.generation.source_revision_id == source_revision_id
                                    && started.generation.target_range == expected_range
                                    && started.generation.seed
                                        == u64::from(generation_seed(
                                            command_id,
                                            case_index,
                                            resolved.preset,
                                        ))
                                    && recorded_sampling.fingerprint() == sampling.fingerprint()
                            })
                        })
            });
        if !family_matches {
            return Err(IpcFailure::new(
                "idempotency_conflict",
                "this command ID already identifies a different Weave request",
                false,
            ));
        }

        let run_order = family
            .generations
            .iter()
            .map(|started| started.generation.run_id)
            .collect::<Vec<_>>();
        let ordered_records = branch_records_for_runs(store, document_id, &run_order)?;
        (
            BlobId::digest(&source_text.as_bytes()[..cursor]),
            ordered_records,
            speculation,
        )
    };

    let branches = replay
        .1
        .into_iter()
        .map(|record| {
            let active = state
                .generations
                .route_for_run(record.run_id)
                .map_err(|error| IpcFailure::generation_registry(&error))?
                .is_some();
            Ok(branch_snapshot(record, active))
        })
        .collect::<Result<Vec<_>, IpcFailure>>()?;
    Ok(Some(WeaveStarted {
        command_id: command_id.to_string(),
        request_id: format!("weave-{command_id}"),
        project_id: project_id.to_string(),
        session_id: session_id.to_string(),
        document_id: document_id.to_string(),
        source_revision_id: source_revision_id.to_string(),
        exact_prompt_blob_id: replay.0.to_string(),
        speculation: replay.2,
        branches,
    }))
}

#[tauri::command]
async fn weave_status(
    project_id: String,
    session_id: String,
    command_id: String,
    state: State<'_, PluginState>,
) -> Result<Option<WeaveStarted>, IpcFailure> {
    let command_id = parse_command_id(&command_id)?;
    let recorded = {
        let mut session = lock_session(&state)?;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        let Some(family) = store
            .generation_family_for_command(command_id)
            .map_err(IpcFailure::store)?
        else {
            return Ok(None);
        };
        let first = family.generations.first().ok_or_else(|| {
            IpcFailure::new(
                "generation_provenance_missing",
                "the recorded Weave command contains no generation runs",
                false,
            )
        })?;
        let document_id = first.generation.document_id;
        let source_revision_id = first.generation.source_revision_id;
        let target = first.generation.target_range;
        if !target.is_empty()
            || family.generations.iter().any(|started| {
                started.generation.document_id != document_id
                    || started.generation.source_revision_id != source_revision_id
                    || started.generation.target_range != target
            })
        {
            return Err(IpcFailure::new(
                "generation_provenance_mismatch",
                "the recorded Weave family does not share one exact continuation boundary",
                false,
            ));
        }
        let source_bytes = store
            .reconstruct_revision(source_revision_id)
            .map_err(IpcFailure::store)?;
        let cursor = usize::try_from(target.start).map_err(|_| {
            IpcFailure::new(
                "generation_provenance_mismatch",
                "the recorded Weave cursor exceeds this platform's addressable range",
                false,
            )
        })?;
        let source_text = std::str::from_utf8(&source_bytes).map_err(|_| {
            IpcFailure::new(
                "generation_provenance_mismatch",
                "the recorded Weave source revision is not valid UTF-8",
                false,
            )
        })?;
        if cursor > source_text.len() || !source_text.is_char_boundary(cursor) {
            return Err(IpcFailure::new(
                "generation_provenance_mismatch",
                "the recorded Weave cursor is not a UTF-8 source boundary",
                false,
            ));
        }
        let run_order = family
            .generations
            .iter()
            .map(|started| started.generation.run_id)
            .collect::<Vec<_>>();
        let records = branch_records_for_runs(store, document_id, &run_order)?;
        (
            document_id,
            source_revision_id,
            BlobId::digest(&source_text.as_bytes()[..cursor]),
            records,
            recorded_loompad_batch(
                store,
                family.generations[0].generation.context_recipe_artifact_id,
            )?,
        )
    };
    let branches = recorded
        .3
        .into_iter()
        .map(|record| {
            let active = state
                .generations
                .route_for_run(record.run_id)
                .map_err(|error| IpcFailure::generation_registry(&error))?
                .is_some();
            Ok(branch_snapshot(record, active))
        })
        .collect::<Result<Vec<_>, IpcFailure>>()?;
    Ok(Some(WeaveStarted {
        command_id: command_id.to_string(),
        request_id: format!("weave-{command_id}"),
        project_id,
        session_id,
        document_id: recorded.0.to_string(),
        source_revision_id: recorded.1.to_string(),
        exact_prompt_blob_id: recorded.2.to_string(),
        speculation: recorded.4,
        branches,
    }))
}

#[tauri::command]
#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
async fn weave_start<R: Runtime>(
    project_id: String,
    session_id: String,
    command_id: String,
    document_id: String,
    relative_path: String,
    source_revision_id: String,
    expected_visible_blob_id: String,
    cursor_byte: u64,
    policy: WeavePolicySnapshot,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<WeaveStarted, IpcFailure> {
    let admission = archive_friends::prepare(
        &state,
        &project_id,
        &session_id,
        &command_id,
        &document_id,
        &relative_path,
        &source_revision_id,
        &expected_visible_blob_id,
        cursor_byte,
        policy,
    )
    .await?;
    let archive = match admission {
        archive_friends::Admission::Replay(replay) => return Ok(replay),
        archive_friends::Admission::Prepared(prepared) => prepared,
    };
    complete_ipc_setup(|| {
        weave_start_inner(
            project_id,
            session_id,
            &command_id,
            &document_id,
            &relative_path,
            &source_revision_id,
            &expected_visible_blob_id,
            cursor_byte,
            policy,
            &app,
            &state,
            archive.as_ref(),
        )
    })
}

#[allow(clippy::too_many_arguments, clippy::too_many_lines)]
fn weave_start_inner<R: Runtime>(
    project_id: String,
    session_id: String,
    command_id: &str,
    document_id: &str,
    relative_path: &str,
    source_revision_id: &str,
    expected_visible_blob_id: &str,
    cursor_byte: u64,
    policy: WeavePolicySnapshot,
    app: &AppHandle<R>,
    state: &State<'_, PluginState>,
    archive: Option<&archive_friends::Prepared>,
) -> Result<WeaveStarted, IpcFailure> {
    state.emit_timing("generation_request_received");
    ensure_application_running(state, "a writing suggestion")?;
    let command_id = parse_command_id(command_id)?;
    let document_id = document_id.parse::<DocumentId>().map_err(|_| {
        IpcFailure::new(
            "invalid_document_id",
            "document ID is not a valid ULID",
            false,
        )
    })?;
    let source_revision_id = source_revision_id.parse::<RevisionId>().map_err(|_| {
        IpcFailure::new(
            "invalid_revision_id",
            "source revision ID is not a valid ULID",
            false,
        )
    })?;
    let expected_visible_blob_id = expected_visible_blob_id.parse::<BlobId>().map_err(|_| {
        IpcFailure::new(
            "invalid_blob_id",
            "visible blob ID is not a valid SHA-256 digest",
            false,
        )
    })?;
    let policy = validate_weave_policy(policy)?;

    // Serialize the loaded-model snapshot through native startup and family
    // registration. A switch cannot observe zero active branches in the gap.
    let application_admission = lock_application_admission(state, "a writing suggestion")?;
    // Replay is read-only recovery, so focus/automation policy does not hide
    // durable private evidence. It is checked while holding the same admission
    // boundary as new work: concurrent first calls cannot both miss the row,
    // and an exact replay never consumes automatic budget or reaches native.
    if let Some(replay) = replay_weave_if_recorded(
        state,
        &project_id,
        &session_id,
        command_id,
        document_id,
        relative_path,
        source_revision_id,
        expected_visible_blob_id,
        cursor_byte,
        &policy,
    )? {
        return Ok(replay);
    }
    let loompad_request = match &policy {
        ValidatedWeavePolicy::LoompadV2 {
            sample_target,
            batch_offset,
        }
        | ValidatedWeavePolicy::LoompadVisualV3 {
            sample_target,
            batch_offset,
        }
        | ValidatedWeavePolicy::LoompadVisualV4 {
            sample_target,
            batch_offset,
        } => {
            ensure_no_active_generations(state, "extending idle choices")?;
            Some((
                *sample_target,
                *batch_offset,
                match &policy {
                    ValidatedWeavePolicy::LoompadVisualV4 { .. } => "loompad_visual_v4",
                    ValidatedWeavePolicy::LoompadVisualV3 { .. } => "loompad_visual_v3",
                    _ => "loompad_v2",
                },
                policy
                    .first_word_choices()
                    .expect("Loompad requires native admission"),
            ))
        }
        _ => None,
    };
    let _model_lifecycle = lock_model_lifecycle(state)?;
    let first_word_choices = policy.first_word_choices();
    let authorized_model = server_weave::Engine::bind(policy, state)?;
    let branch_count = authorized_model.branch_count();
    let max_cases = authorized_model.max_cases();
    if branch_count > max_cases {
        return Err(IpcFailure::new(
            "model_branch_limit",
            format!("the active writing engine supports at most {max_cases} parallel branches"),
            false,
        ));
    }
    let model_environment = authorized_model.environment()?;
    if let Some(archive) = archive {
        archive.validate_model(&model_environment)?;
    }

    let request_id = format!("weave-{command_id}");
    let (
        identity,
        exact_prefix,
        context_preamble,
        media,
        prompt_recipe,
        cases,
        queued_branches,
        speculation,
        runs,
        lifecycle_ticket,
        lifecycle_lease,
    ) = {
        let mut session = lock_session(state)?;
        authorized_model.admit(&session.agency)?;
        let active_session_id = session.active_session_id.ok_or_else(|| {
            IpcFailure::new(
                "corrupt_project_session",
                "the live project session is missing its session ID",
                false,
            )
        })?;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        let loaded = store
            .read_document(relative_path)
            .map_err(IpcFailure::store)?;
        ensure_document_id(&loaded, &document_id.to_string())?;
        let ResolvedWeavePolicy {
            preset,
            branch_count: resolved_branch_count,
            max_tokens,
            temperature,
        } = authorized_model.bind_document_kind(loaded.kind)?;
        debug_assert_eq!(resolved_branch_count, branch_count);
        if loaded.revision_id != source_revision_id {
            return Err(IpcFailure::new(
                "source_revision_conflict",
                "the manuscript revision changed before generation began",
                false,
            ));
        }
        if loaded.blob_id != expected_visible_blob_id {
            return Err(IpcFailure::new(
                "source_blob_conflict",
                "the visible manuscript bytes changed before generation began",
                false,
            ));
        }
        let cursor = usize::try_from(cursor_byte).map_err(|_| {
            IpcFailure::new(
                "invalid_cursor_boundary",
                "the generation cursor exceeds this platform's addressable range",
                false,
            )
        })?;
        if cursor > loaded.text.len() || !loaded.text.is_char_boundary(cursor) {
            return Err(IpcFailure::new(
                "invalid_cursor_boundary",
                "the generation cursor is not a UTF-8 boundary in the source revision",
                false,
            ));
        }
        let automatic_budget_reservation = if authorized_model.is_automatic() {
            Some(
            state
                .automatic_budget
                .reserve_scope_at(AutomaticBudgetScope {
                    project: store.manifest().project_id,
                    session: active_session_id,
                    document: document_id,
                    source_revision: source_revision_id,
                }, Instant::now())
                .map_err(|error| match error {
                    AutomaticBudgetError::Exhausted => IpcFailure::new(
                        "automatic_generation_throttled",
                        "automatic suggestions are briefly cooling down before the next batch",
                        true,
                    ),
                    AutomaticBudgetError::Capacity => IpcFailure::new(
                        "automatic_budget_capacity",
                        "the bounded automatic-budget ledger is full; close and reopen the project before requesting more automatic work",
                        false,
                    ),
                    AutomaticBudgetError::Poisoned => IpcFailure::new(
                        "automatic_budget_state_invalid",
                        "automatic generation is unavailable because its budget authority cannot be proven",
                        false,
                    ),
                })?,
        )
        } else {
            None
        };
        let document_root = store.root().to_owned();
        if let Some(archive) = archive {
            archive.validate(&session, state, &loaded, cursor_byte)?;
        }
        let source_prefix = &loaded.text[..cursor];
        let mut attachment_context = resolve_for_generation_with_budget(
            &document_root,
            &document_id.to_string(),
            source_prefix,
            authorized_model.context_tokens(),
            branch_count,
            max_tokens,
        )
        .map_err(|error| IpcFailure::context_attachment(&error))?;
        let references = archive_friends::workspace_references(&loaded.text, archive)?;
        if !references.is_empty() {
            material_commands::restore_grants(state, workspace_owner::store_mut(&mut session)?)?;
        }
        // Match the attachment planner's conservative byte-per-token envelope;
        // every branch's generation and the runtime scaffold keep their reserve.
        let context_bytes = authorized_model
            .context_tokens()
            .saturating_sub(branch_count.saturating_mul(max_tokens))
            .saturating_sub(1_024);
        let material_budget = usize::try_from(context_bytes)
            .unwrap_or(usize::MAX)
            .saturating_sub(attachment_context.manuscript_prompt.len())
            .saturating_sub(attachment_context.context_preamble.len())
            .saturating_sub(2);
        let owner = session.workspace.as_ref().ok_or_else(|| {
            IpcFailure::new(
                "workspace_not_open",
                "The source workspace is not open.",
                false,
            )
        })?;
        let mut mounted = workspace_references::Snapshots::default();
        mounted.admit(
            state,
            &session,
            references.iter().map(|reference| reference.name.as_str()),
        )?;
        let source_context = workspace_owner::read_context(
            &session,
            &project_id,
            &session_id,
            &owner.project_id.to_string(),
            &owner.session_id.to_string(),
        )?
        .with_mounted(&mounted);
        let archive_bytes = archive.map_or(0, |archive| archive.context.preamble.len() + 2);
        let material_budget = material_budget.checked_sub(archive_bytes).ok_or_else(|| {
            IpcFailure::new(
                "archive_context_budget_exceeded",
                "Archive context does not fit the writing context budget.",
                false,
            )
        })?;
        let material_plan = material_context::plan_with_references(
            source_context,
            references,
            source_prefix,
            material_budget,
            if authorized_model.is_automatic() {
                material_context::ReferenceRequirement::AvailableForWriting
            } else {
                material_context::ReferenceRequirement::All
            },
        )?;
        attachment_context.media = terminal_media::merge(
            attachment_context.media,
            source_context.native_media(material_plan.bindings.values())?,
        )?;
        let selected_media =
            authorized_model.select_media(std::mem::take(&mut attachment_context.media))?;
        attachment_context.media = selected_media.accepted;
        let omitted_media = selected_media.omitted;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        let retained_media = terminal_media::retain(store, &attachment_context.media)?;
        let document_context = &material_plan.text;
        if !document_context.is_empty() {
            attachment_context.context_preamble.push_str("\n\n");
            attachment_context
                .context_preamble
                .push_str(document_context);
        }
        let archive_blob = if let Some(archive) = archive {
            attachment_context.context_preamble.push_str("\n\n");
            attachment_context
                .context_preamble
                .push_str(&archive.context.preamble);
            let bytes = serde_json::to_vec(archive.context.pack.as_ref()).map_err(|error| {
                IpcFailure::new("archive_encode_failed", error.to_string(), false)
            })?;
            Some(
                store
                    .store_provenance_blob(&bytes)
                    .map_err(IpcFailure::store)?,
            )
        } else {
            None
        };
        let exact_prefix = attachment_context.manuscript_prompt.clone();
        if exact_prefix.is_empty()
            && attachment_context.context_preamble.is_empty()
            && attachment_context.media.is_empty()
        {
            return Err(IpcFailure::new(
                "empty_completion_prefix",
                "write manuscript text or add completion context before weaving",
                false,
            ));
        }
        let speculation = loompad_request.map(|(sample_target, batch_offset, policy_name, admission_policy)| {
            let context = continuation_context_binding(&attachment_context.context_preamble, &attachment_context.media)
                .map_err(|error| IpcFailure::backend(&error))?;
            let identity = serde_json::to_vec(&serde_json::json!({
                "policy": policy_name, "project": store.manifest().project_id,
                "session": active_session_id, "document": document_id, "revision": source_revision_id,
                "cursor": cursor_byte, "prompt": BlobId::digest(exact_prefix.as_bytes()),
                "context": context, "model": model_environment,
                "materials": BlobId::digest(&serde_json::to_vec(&material_plan)
                    .map_err(|error| IpcFailure::new("speculation_identity_failed", error.to_string(), false))?),
            })).map_err(|error| IpcFailure::new("speculation_identity_failed", error.to_string(), false))?;
            Ok::<_, IpcFailure>(LoompadBatch { admission_policy, snapshot_id: BlobId::digest(&identity).to_string(), sample_target, batch_offset })
        }).transpose()?;
        let mut loompad_budget = if let Some(batch) = &speculation {
            let mut budget = state.loompad_budget.lock().map_err(|_| {
                IpcFailure::new(
                    "automatic_budget_state_invalid",
                    "idle-choice admission is unavailable",
                    false,
                )
            })?;
            budget.check(active_session_id, batch, Instant::now())?;
            Some(budget)
        } else {
            None
        };
        let exact_prompt_blob_id = store
            .store_provenance_blob(exact_prefix.as_bytes())
            .map_err(IpcFailure::store)?;
        if exact_prompt_blob_id != BlobId::digest(exact_prefix.as_bytes()) {
            return Err(IpcFailure::new(
                "prompt_identity_mismatch",
                "the persisted prompt bytes do not match the exact manuscript prefix",
                false,
            ));
        }
        let environment_artifact = store
            .record_model_environment(&model_environment)
            .map_err(IpcFailure::store)?;
        let context_inputs =
            material_context::local_artifact_ids(store, material_plan.bindings.values())?;
        let mut prompt_inputs = vec![loaded.artifact_id];
        prompt_inputs.extend(context_inputs.iter().copied());
        let prompt_recipe = PromptRecipe {
            mode: PromptMode::Completion,
            exact_prompt_blob_id,
            exact_prompt_token_ids: None,
            ordered_input_artifact_ids: prompt_inputs,
            prompt_token_count: None,
        };
        let prompt_artifact = store
            .record_prompt_recipe(&prompt_recipe)
            .map_err(IpcFailure::store)?;
        let retrieval_evidence_blob_id = {
            let mut evidence = match &speculation {
                Some(batch) => {
                    serde_json::json!({ "retrieval": attachment_context.retrieval_evidence, "materials": material_plan, "media": retained_media, "omitted_media": omitted_media, "loompad": batch })
                }
                None => {
                    serde_json::json!({ "retrieval": attachment_context.retrieval_evidence, "materials": material_plan, "media": retained_media, "omitted_media": omitted_media })
                }
            };
            evidence["first_word_choices"] = serde_json::json!(first_word_choices);
            if let Some(id) = archive_blob {
                evidence["archive_friends_pack_blob_id"] = serde_json::json!(id);
            }
            let identity = serde_json::to_vec(&evidence).map_err(|error| {
                IpcFailure::new("attachment_context_encode_failed", error.to_string(), false)
            })?;
            Some(
                store
                    .store_provenance_blob(&identity)
                    .map_err(IpcFailure::store)?,
            )
        };
        let context_artifact = store
            .record_context_recipe(&ContextRecipe {
                source_revision_id,
                ordered_source_artifact_ids: context_inputs,
                token_budget: u64::from(authorized_model.context_tokens()),
                retrieval_evidence_blob_id,
            })
            .map_err(IpcFailure::store)?;
        let authority_artifact = store
            .record_authority_policy(&AuthorityPolicy {
                policy_version: 1,
                writer_environment_artifact_ids: vec![environment_artifact.artifact_id],
                critic_environment_artifact_ids: Vec::new(),
            })
            .map_err(IpcFailure::store)?;
        let target_range = ByteRange::new(cursor_byte, cursor_byte).ok_or_else(|| {
            IpcFailure::new(
                "invalid_cursor_boundary",
                "the generation target range is invalid",
                false,
            )
        })?;
        let mut cases = Vec::with_capacity(branch_count as usize);
        for index in 0..branch_count {
            let (run_id, branch_id) = derive_weave_case_ids(command_id, index);
            let sampling =
                sampling_for_weave_case(command_id, index, max_tokens, temperature, preset);
            let generation = GenerationStart {
                run_id,
                branch_id,
                document_id,
                source_revision_id,
                target_range,
                model_environment_artifact_id: environment_artifact.artifact_id,
                prompt_recipe_artifact_id: prompt_artifact.artifact_id,
                context_recipe_artifact_id: context_artifact.artifact_id,
                authority_policy_artifact_id: authority_artifact.artifact_id,
                seed: u64::from(sampling.seed),
                sampling: serde_json::Value::Null,
            };
            cases.push(
                ContinuationCase::bind_sampling(generation, sampling).map_err(|error| {
                    IpcFailure::new("sampling_serialize_failed", error.to_string(), false)
                })?,
            );
        }
        let identity = GenerationFamilyIdentity {
            request_id: request_id.clone(),
            project_id: store.manifest().project_id,
            session_id: active_session_id,
            document_id,
        };
        let runs = cases
            .iter()
            .map(|case| (case.generation.run_id, case.generation.branch_id))
            .collect::<Vec<_>>();
        // Reserve cancellable routes while the admission mutex is still held.
        // A concurrent opt-out/Focus/close command can therefore never observe
        // an admitted-but-unregistered family. Cancellation arriving before
        // the native handle is attached is retained by GenerationRegistry.
        state
            .generations
            .reserve(identity.clone(), runs.clone())
            .map_err(|error| IpcFailure::generation_registry(&error))?;
        let (lifecycle_ticket, lifecycle_lease) =
            match state.generation_lifecycle.reserve(request_id.clone()) {
                Ok(reservation) => reservation,
                Err(error) => {
                    let _ = state.generations.complete_family(&request_id);
                    return Err(IpcFailure::new(
                        "generation_lifecycle_admission_failed",
                        error.to_string(),
                        false,
                    ));
                }
            };
        if let Err(error) = state.generation_lifecycle.queue(&lifecycle_lease) {
            let cleanup = state
                .generation_lifecycle
                .fail_and_release(&lifecycle_lease);
            let registry_cleanup = state.generations.complete_family(&request_id);
            if let Err(cleanup_error) = cleanup {
                return Err(IpcFailure::new(
                    "generation_lifecycle_cleanup_failed",
                    format!("queue failed: {error}; lifecycle cleanup failed: {cleanup_error}"),
                    false,
                ));
            }
            match registry_cleanup {
                Ok(Some(_)) => {}
                Ok(None) => {
                    return Err(IpcFailure::new(
                        "generation_registry_cleanup_failed",
                        format!("queue failed: {error}; reserved family was already absent"),
                        false,
                    ));
                }
                Err(cleanup_error) => {
                    return Err(IpcFailure::new(
                        "generation_registry_cleanup_failed",
                        format!("queue failed: {error}; registry cleanup failed: {cleanup_error}"),
                        false,
                    ));
                }
            }
            return Err(IpcFailure::new(
                "generation_lifecycle_queue_failed",
                error.to_string(),
                false,
            ));
        }
        let family = match store.start_generation_family_with_command(
            command_id,
            cases.iter().map(|case| case.generation.clone()).collect(),
        ) {
            Ok(family) => family,
            Err(error) => {
                let lifecycle_cleanup = state
                    .generation_lifecycle
                    .fail_and_release(&lifecycle_lease);
                let registry_cleanup = state.generations.complete_family(&request_id);
                if let Err(cleanup_error) = lifecycle_cleanup {
                    return Err(IpcFailure::new(
                        "generation_lifecycle_cleanup_failed",
                        format!(
                            "durable generation admission failed: {error}; lifecycle cleanup failed: {cleanup_error}"
                        ),
                        false,
                    ));
                }
                match registry_cleanup {
                    Ok(Some(_)) => {}
                    Ok(None) => {
                        return Err(IpcFailure::new(
                            "generation_registry_cleanup_failed",
                            format!(
                                "durable generation admission failed: {error}; reserved family was already absent"
                            ),
                            false,
                        ));
                    }
                    Err(cleanup_error) => {
                        return Err(IpcFailure::new(
                            "generation_registry_cleanup_failed",
                            format!(
                                "durable generation admission failed: {error}; registry cleanup failed: {cleanup_error}"
                            ),
                            false,
                        ));
                    }
                }
                return Err(IpcFailure::store(error));
            }
        };
        if let Some(reservation) = automatic_budget_reservation {
            reservation.commit();
        }
        if let (Some(budget), Some(batch)) = (&mut loompad_budget, &speculation) {
            budget.commit(batch, command_id, Instant::now());
        }
        let queued_branches = family
            .generations
            .into_iter()
            .map(|started| BranchSnapshot {
                run_id: started.generation.run_id.to_string(),
                branch_id: started.generation.branch_id.to_string(),
                weave_command_id: Some(started.receipt.command_id.to_string()),
                document_id: started.generation.document_id.to_string(),
                candidate_id: None,
                source_revision_id: started.generation.source_revision_id.to_string(),
                target_start_byte: started.generation.target_range.start,
                target_end_byte: started.generation.target_range.end,
                text: String::new(),
                output_blob_id: None,
                output_byte_len: None,
                status: "queued",
                seed: started.generation.seed.to_string(),
                model_id: model_environment.model_identifier.clone(),
                selection: None,
                error: None,
                error_truncated: false,
                created_at_unix_ms: started.queued_event.occurred_at_ms,
            })
            .collect::<Vec<_>>();
        (
            identity,
            exact_prefix,
            attachment_context.context_preamble,
            attachment_context.media,
            prompt_recipe,
            cases,
            queued_branches,
            speculation,
            runs,
            lifecycle_ticket,
            lifecycle_lease,
        )
    };
    let authorized_model = match authorized_model {
        server_weave::Engine::Server { scope, .. } => {
            return server_weave::submit(
                state,
                app,
                &application_admission,
                scope,
                server_weave::Prepared {
                    identity,
                    exact_prefix,
                    context_preamble,
                    prompt_recipe,
                    cases,
                    queued_branches,
                    runs,
                    lifecycle_ticket,
                    lifecycle_lease,
                    command_id,
                    source_revision_id,
                    speculation,
                },
            );
        }
        server_weave::Engine::Native(model) => *model,
    };
    let loaded_model = authorized_model.loaded();
    let exact_prompt_blob_id = BlobId::digest(exact_prefix.as_bytes());
    let context_binding = continuation_context_binding(&context_preamble, &media)
        .map_err(|error| IpcFailure::backend(&error))?;
    let result_binding = GenerationResultBinding {
        first_word_choices: authorized_model.first_word_choices(),
        exact_prompt_blob_id,
        context_binding,
        model_environment: model_environment.clone(),
        model: loaded_model.descriptor.clone(),
        generations: cases
            .iter()
            .map(|case| (case.generation.run_id, case.generation.clone()))
            .collect(),
    };
    let native_request = authorized_model.into_exact_continuation_request(
        request_id.clone(),
        exact_prefix,
        context_preamble,
        media,
        prompt_recipe,
        cases,
    );
    if let Err(error) = state.generation_lifecycle.start(&lifecycle_lease) {
        if let Err(cleanup) =
            fail_and_release_open_runs(state, &identity, &runs, &error.to_string(), app)
        {
            let _ = state
                .generations
                .mark_terminal_persistence_failure(&request_id, cleanup.message.clone());
            return Err(cleanup);
        }
        return Err(IpcFailure::new(
            "generation_lifecycle_start_failed",
            error.to_string(),
            false,
        ));
    }
    state.emit_timing("generation_native_submit");
    let generation_owner = match native_request.submit(&state.backend) {
        Ok(owner) => owner,
        Err(error) => {
            if let Err(persistence) =
                fail_and_release_open_runs(state, &identity, &runs, &error.to_string(), app)
            {
                let _ = state
                    .generations
                    .mark_terminal_persistence_failure(&request_id, persistence.message.clone());
                return Err(persistence);
            }
            return Err(IpcFailure::backend(&error));
        }
    };
    let handle = generation_owner.control();
    if let Err(error) = state.generations.attach_cancellation(
        &request_id,
        Arc::new(LlamaCancellation {
            handle: Arc::clone(&handle),
        }),
    ) {
        for (_, branch_id) in &runs {
            let _ = handle.cancel_branch(*branch_id);
        }
        if let Err(persistence) =
            fail_and_release_open_runs(state, &identity, &runs, &error.to_string(), app)
        {
            let _ = state
                .generations
                .mark_terminal_persistence_failure(&request_id, persistence.message.clone());
            return Err(persistence);
        }
        return Err(IpcFailure::generation_registry(&error));
    }
    let worker_reservation = match state
        .generation_workers
        .reserve(&request_id, &application_admission)
    {
        Ok(reservation) => reservation,
        Err(error) => {
            for (_, branch_id) in &runs {
                let _ = handle.cancel_branch(*branch_id);
            }
            if let Err(persistence) =
                fail_and_release_open_runs(state, &identity, &runs, &error.message, app)
            {
                let _ = state
                    .generations
                    .mark_terminal_persistence_failure(&request_id, persistence.message.clone());
                return Err(persistence);
            }
            return Err(error);
        }
    };
    let worker_app = app.clone();
    let worker_identity = identity.clone();
    let worker_runs = runs.clone();
    let worker_binding = result_binding.clone();
    let worker_handle = Arc::clone(&handle);
    let worker_start = Arc::new(GenerationWorkerStartGate::default());
    let admitted_worker_start = Arc::clone(&worker_start);
    let worker = match std::thread::Builder::new()
        .name("loom-desktop-generation".to_string())
        .spawn(move || {
            admitted_worker_start.wait();
            run_desktop_generation(
                &worker_app,
                &worker_identity,
                &worker_runs,
                &worker_binding,
                &worker_handle,
            );
        }) {
        Ok(worker) => worker,
        Err(error) => {
            for (_, branch_id) in &runs {
                let _ = handle.cancel_branch(*branch_id);
            }
            if let Err(persistence) =
                fail_and_release_open_runs(state, &identity, &runs, &error.to_string(), app)
            {
                let _ = state
                    .generations
                    .mark_terminal_persistence_failure(&request_id, persistence.message.clone());
                return Err(persistence);
            }
            return Err(IpcFailure::new(
                "generation_worker_spawn_failed",
                format!("the desktop generation worker could not start: {error}"),
                true,
            ));
        }
    };
    if let Err(GenerationWorkerAttachError {
        failure,
        worker,
        owner,
    }) = worker_reservation.attach(
        worker,
        GenerationWorkerOwner::Llama(Box::new(generation_owner)),
    ) {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| owner.cancel_all()));
        worker_start.release();
        let desktop_panicked = worker.join().is_err();
        let backend_joined = owner.shutdown_joined();
        let failure = if desktop_panicked || backend_joined.worker_panicked() {
            state.generation_workers.record_join_failure()
        } else {
            *failure
        };
        if let Err(persistence) =
            fail_and_release_open_runs(state, &identity, &runs, &failure.message, app)
        {
            let _ = state
                .generations
                .mark_terminal_persistence_failure(&request_id, persistence.message.clone());
            return Err(persistence);
        }
        return Err(failure);
    }
    worker_start.release();

    // The native worker now retains executor authority independently. The
    // command ticket may detach without requesting cancellation.
    lifecycle_ticket.detach();

    Ok(WeaveStarted {
        command_id: command_id.to_string(),
        request_id,
        project_id,
        session_id,
        document_id: document_id.to_string(),
        source_revision_id: source_revision_id.to_string(),
        exact_prompt_blob_id: exact_prompt_blob_id.to_string(),
        speculation,
        branches: queued_branches,
    })
}

fn complete_ipc_setup<T>(
    operation: impl FnOnce() -> Result<T, IpcFailure>,
) -> Result<T, IpcFailure> {
    // Resolve the IPC promise even if setup unwinds. Never clear poisoned locks
    // or claim partially executed work is safe to retry.
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(operation)).unwrap_or_else(|_| {
        Err(IpcFailure::new(
            "completion_setup_panicked",
            "Completion setup failed unexpectedly. Restart Loom to recover the project session; your saved manuscript is unchanged.",
            false,
        ))
    })
}

fn generation_seed(command_id: CommandId, index: u32, preset: WeavePreset) -> u32 {
    let material = format!("{command_id}:{index}");
    let digest = BlobId::digest(material.as_bytes());
    let entropy = u32::from_le_bytes(
        digest.as_bytes()[..4]
            .try_into()
            .expect("a SHA-256 digest always contains four seed bytes"),
    );
    // The low two bits are a lossless policy-version tag. For one command and
    // case index, no two current presets can ever share a seed, even if every
    // other sampling field happens to match.
    let seed = (entropy & !0b11) | preset.seed_tag();
    // llama.cpp reserves MAX for random seeding. Keep the tag and reproducibility.
    if seed == u32::MAX { seed - 4 } else { seed }
}

impl WeavePreset {
    const fn seed_tag(self) -> u32 {
        match self {
            Self::AutomaticProseV2 => 0,
            Self::AutomaticVerseV2 => 1,
            Self::ManualV2 => 2,
            Self::LoompadV2 => 3,
        }
    }
}

fn validate_weave_policy(policy: WeavePolicySnapshot) -> Result<ValidatedWeavePolicy, IpcFailure> {
    let validated = match policy {
        WeavePolicySnapshot::AutomaticV2 {} => ValidatedWeavePolicy::AutomaticV2,
        WeavePolicySnapshot::AutomaticV3 {} => ValidatedWeavePolicy::AutomaticV3,
        WeavePolicySnapshot::AutomaticVisualV4 {} => ValidatedWeavePolicy::AutomaticVisualV4,
        WeavePolicySnapshot::AutomaticVisualV5 {} => ValidatedWeavePolicy::AutomaticVisualV5,
        WeavePolicySnapshot::LoompadV2 {
            sample_target,
            batch_offset,
        }
        | WeavePolicySnapshot::LoompadVisualV3 {
            sample_target,
            batch_offset,
        }
        | WeavePolicySnapshot::LoompadVisualV4 {
            sample_target,
            batch_offset,
        } => {
            if !matches!(sample_target, 4 | 16 | 64 | 256)
                || batch_offset % 4 != 0
                || batch_offset >= sample_target
            {
                return Err(IpcFailure::new(
                    "invalid_speculation_budget",
                    "Loompad admits four choices at contiguous offsets within a target of 4, 16, 64, or 256",
                    false,
                ));
            }
            if matches!(policy, WeavePolicySnapshot::LoompadVisualV4 { .. }) {
                ValidatedWeavePolicy::LoompadVisualV4 {
                    sample_target,
                    batch_offset,
                }
            } else if matches!(policy, WeavePolicySnapshot::LoompadVisualV3 { .. }) {
                ValidatedWeavePolicy::LoompadVisualV3 {
                    sample_target,
                    batch_offset,
                }
            } else {
                ValidatedWeavePolicy::LoompadV2 {
                    sample_target,
                    batch_offset,
                }
            }
        }
        WeavePolicySnapshot::ManualV2 {
            branch_count,
            max_tokens,
            temperature,
        } => ValidatedWeavePolicy::ManualV2 {
            branch_count,
            max_tokens,
            temperature,
        },
    };
    if validated.branch_count() == 0 || validated.branch_count() > 4 {
        return Err(IpcFailure::new(
            "invalid_branch_count",
            "a manual Weave must request between one and four branches",
            false,
        ));
    }
    if validated.max_tokens() == 0 || validated.max_tokens() > 2_048 {
        return Err(IpcFailure::new(
            "invalid_generation_budget",
            "a manual Weave must request between one and 2,048 tokens per branch",
            false,
        ));
    }
    if !validated.temperature().is_finite() || !(0.0..=2.0).contains(&validated.temperature()) {
        return Err(IpcFailure::new(
            "invalid_temperature",
            "manual Weave temperature must be a finite value from 0 through 2",
            false,
        ));
    }
    Ok(validated)
}

impl ValidatedWeavePolicy {
    fn matches_loompad_batch(&self, batch: &LoompadBatch) -> bool {
        match self {
            Self::LoompadV2 {
                sample_target,
                batch_offset,
            }
            | Self::LoompadVisualV3 {
                sample_target,
                batch_offset,
            }
            | Self::LoompadVisualV4 {
                sample_target,
                batch_offset,
            } => {
                *sample_target == batch.sample_target
                    && *batch_offset == batch.batch_offset
                    && self.first_word_choices() == Some(batch.admission_policy)
            }
            _ => false,
        }
    }

    const fn first_word_choices(&self) -> Option<llama_native_types::FirstWordChoicePolicy> {
        match self {
            Self::LoompadV2 { .. } => Some(llama_native_types::FirstWordChoicePolicy::DistinctV2),
            Self::AutomaticVisualV4 | Self::LoompadVisualV3 { .. } => {
                Some(llama_native_types::FirstWordChoicePolicy::DistinctVisualProseV4)
            }
            Self::AutomaticVisualV5 | Self::LoompadVisualV4 { .. } => {
                Some(llama_native_types::FirstWordChoicePolicy::DistinctVisualProseV5)
            }
            Self::AutomaticV3 => {
                Some(llama_native_types::FirstWordChoicePolicy::DistinctPlainTextV3)
            }
            Self::AutomaticV2 | Self::ManualV2 { .. } => None,
        }
    }

    const fn branch_count(&self) -> u32 {
        match self {
            Self::AutomaticV2
            | Self::AutomaticV3
            | Self::AutomaticVisualV4
            | Self::AutomaticVisualV5
            | Self::LoompadV2 { .. }
            | Self::LoompadVisualV3 { .. }
            | Self::LoompadVisualV4 { .. } => AUTOMATIC_WEAVE_BRANCH_COUNT_V2,
            Self::ManualV2 { branch_count, .. } => *branch_count,
        }
    }

    const fn max_tokens(&self) -> u32 {
        match self {
            Self::AutomaticV2
            | Self::AutomaticV3
            | Self::AutomaticVisualV4
            | Self::AutomaticVisualV5 => AUTOMATIC_WEAVE_MAX_TOKENS_V2,
            Self::LoompadV2 { .. }
            | Self::LoompadVisualV3 { .. }
            | Self::LoompadVisualV4 { .. } => 128,
            Self::ManualV2 { max_tokens, .. } => *max_tokens,
        }
    }

    const fn temperature(&self) -> f32 {
        match self {
            Self::AutomaticV2
            | Self::AutomaticV3
            | Self::AutomaticVisualV4
            | Self::AutomaticVisualV5
            | Self::LoompadV2 { .. }
            | Self::LoompadVisualV3 { .. }
            | Self::LoompadVisualV4 { .. } => AUTOMATIC_WEAVE_TEMPERATURE_V2,
            Self::ManualV2 { temperature, .. } => *temperature,
        }
    }

    fn bind_document_kind(&self, kind: DocumentKind) -> Result<ResolvedWeavePolicy, IpcFailure> {
        let preset = match (self, kind) {
            (
                Self::AutomaticV2
                | Self::AutomaticV3
                | Self::AutomaticVisualV4
                | Self::AutomaticVisualV5,
                DocumentKind::Prose,
            ) => WeavePreset::AutomaticProseV2,
            (
                Self::AutomaticV2
                | Self::AutomaticV3
                | Self::AutomaticVisualV4
                | Self::AutomaticVisualV5,
                DocumentKind::Verse,
            ) => WeavePreset::AutomaticVerseV2,
            (
                Self::AutomaticV2
                | Self::AutomaticV3
                | Self::AutomaticVisualV4
                | Self::AutomaticVisualV5,
                DocumentKind::Hybrid,
            ) => {
                return Err(IpcFailure::new(
                    "automatic_hybrid_boundary_unresolved",
                    "automatic suggestions require an authoritative prose or verse block boundary",
                    false,
                ));
            }
            (
                Self::LoompadV2 { .. }
                | Self::LoompadVisualV3 { .. }
                | Self::LoompadVisualV4 { .. },
                _,
            ) => WeavePreset::LoompadV2,
            (Self::ManualV2 { .. }, _) => WeavePreset::ManualV2,
        };
        Ok(ResolvedWeavePolicy {
            preset,
            branch_count: self.branch_count(),
            max_tokens: self.max_tokens(),
            temperature: self.temperature(),
        })
    }
}

fn sampling_for_weave_case(
    command_id: CommandId,
    index: u32,
    max_tokens: u32,
    temperature: f32,
    preset: WeavePreset,
) -> SamplingConfig {
    let repetition_resistant_prose = matches!(
        preset,
        WeavePreset::AutomaticProseV2 | WeavePreset::LoompadV2
    );
    SamplingConfig {
        seed: generation_seed(command_id, index, preset),
        temperature,
        dynamic_temperature_range: 0.0,
        dynamic_temperature_exponent: 1.0,
        top_k: 40,
        // Keep enough support for distinct words. Retries use this exact saved
        // sampler; they never secretly widen a narrowed distribution.
        top_p: if matches!(preset, WeavePreset::LoompadV2) {
            1.0
        } else {
            0.95
        },
        min_p: if preset == WeavePreset::AutomaticProseV2 {
            0.05
        } else {
            0.0
        },
        typical_p: 1.0,
        xtc_probability: 0.0,
        xtc_threshold: 0.1,
        repeat_last_n: 64,
        // Prompt penalties operate over the full rendered Gemma chat scaffold,
        // not merely generated prose. Keep them neutral; distinct first words
        // are selected by the explicit family policy.
        repeat_penalty: 1.0,
        frequency_penalty: 0.0,
        presence_penalty: 0.0,
        // DRY consumes the rendered instruction/chat control tokens as history.
        // On Gemma 4 this can suppress ordinary prose tokens before the first
        // generated word and drive the sampler into numeric degeneration.
        dry_multiplier: 0.0,
        dry_base: 1.75,
        dry_allowed_length: if repetition_resistant_prose { 4 } else { 2 },
        dry_penalty_last_n: if repetition_resistant_prose { 256 } else { -1 },
        sampler_order: vec![
            SamplerKind::Penalties,
            SamplerKind::Dry,
            SamplerKind::TopK,
            SamplerKind::TypicalP,
            SamplerKind::TopP,
            SamplerKind::MinP,
            SamplerKind::Xtc,
            SamplerKind::Temperature,
        ],
        max_tokens,
        stop: Vec::new(),
    }
}

fn loaded_model(state: &PluginState) -> Result<LoadedModel, IpcFailure> {
    loaded_model_for_state(state)
}

fn resident_context_tokens(model: &LoadedModel) -> u32 {
    // The request profile records what Loom asked for before native load.  The
    // descriptor records the context llama.cpp actually made resident after
    // clamping to the model's trained limit, and is therefore authoritative
    // for prompt packing and provenance.
    model.descriptor.context_tokens
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
struct OmittedMediaInput {
    id: String,
    kind: llama_native_types::MediaKind,
    mime: String,
    sha256: String,
    reason: String,
}

#[derive(Debug, Default)]
struct SelectedMediaInputs {
    accepted: Vec<llama_native_types::MediaInput>,
    omitted: Vec<OmittedMediaInput>,
}

fn select_media_for_resident_model(
    media: Vec<llama_native_types::MediaInput>,
    descriptor: &VerifiedModelDescriptor,
) -> Result<SelectedMediaInputs, IpcFailure> {
    let mut selected = SelectedMediaInputs::default();
    for item in media {
        let kind = match item.kind {
            llama_native_types::MediaKind::Image => loom_backend_llama::VerifiedMediaKind::Image,
            llama_native_types::MediaKind::Audio => loom_backend_llama::VerifiedMediaKind::Audio,
        };
        let capability = descriptor
            .capabilities
            .media
            .iter()
            .find(|capability| capability.kind == kind);
        let reason = match capability {
            None => Some("unsupported_modality"),
            Some(capability)
                if capability
                    .accepted_mime_types
                    .as_ref()
                    .is_some_and(|accepted| {
                        !accepted
                            .iter()
                            .any(|mime| mime.eq_ignore_ascii_case(&item.mime))
                    }) =>
            {
                Some("unsupported_mime")
            }
            Some(_) => None,
        };
        if let Some(reason) = reason {
            selected.omitted.push(OmittedMediaInput {
                id: item.id,
                kind: item.kind,
                mime: item.mime,
                sha256: item.sha256,
                reason: reason.to_owned(),
            });
        } else {
            selected.accepted.push(item);
        }
    }
    validate_media_against_resident_model(&selected.accepted, descriptor)?;
    Ok(selected)
}

fn validate_media_against_resident_model(
    media: &[llama_native_types::MediaInput],
    descriptor: &VerifiedModelDescriptor,
) -> Result<(), IpcFailure> {
    for kind in [
        loom_backend_llama::VerifiedMediaKind::Image,
        loom_backend_llama::VerifiedMediaKind::Audio,
    ] {
        let matching = media
            .iter()
            .filter(|item| match item.kind {
                llama_native_types::MediaKind::Image => {
                    kind == loom_backend_llama::VerifiedMediaKind::Image
                }
                llama_native_types::MediaKind::Audio => {
                    kind == loom_backend_llama::VerifiedMediaKind::Audio
                }
            })
            .collect::<Vec<_>>();
        if matching.is_empty() {
            continue;
        }
        let Some(capability) = descriptor
            .capabilities
            .media
            .iter()
            .find(|capability| capability.kind == kind)
        else {
            return Err(IpcFailure::new(
                "attachment_model_capability_mismatch",
                "the selected model/projector does not accept every attached image or audio item",
                false,
            ));
        };
        if let Some(accepted) = &capability.accepted_mime_types
            && matching.iter().any(|item| {
                !accepted
                    .iter()
                    .any(|mime| mime.eq_ignore_ascii_case(&item.mime))
            })
        {
            return Err(IpcFailure::new(
                "attachment_model_capability_mismatch",
                "an attachment MIME type is outside the resident projector contract",
                false,
            ));
        }
        if let Some(limit) = capability.max_objects_per_request
            && matching.len() > limit as usize
        {
            return Err(IpcFailure::new(
                "attachment_model_limit_exceeded",
                format!(
                    "the resident projector accepts at most {limit} {kind:?} objects per request"
                ),
                false,
            ));
        }
        if let Some(limit) = capability.max_bytes_per_object
            && matching
                .iter()
                .any(|item| u64::try_from(item.bytes.len()).map_or(true, |bytes| bytes > limit))
        {
            return Err(IpcFailure::new(
                "attachment_model_limit_exceeded",
                format!(
                    "a {kind:?} attachment exceeds the resident projector's {limit}-byte per-object limit"
                ),
                false,
            ));
        }
        if let Some(limit) = capability.max_total_bytes_per_request {
            let total = matching.iter().try_fold(0_u64, |total, item| {
                let bytes = u64::try_from(item.bytes.len()).map_err(|_| ())?;
                total.checked_add(bytes).ok_or(())
            });
            if total.map_or(true, |total| total > limit) {
                return Err(IpcFailure::new(
                    "attachment_model_limit_exceeded",
                    format!(
                        "{kind:?} attachments exceed the resident projector's {limit}-byte request limit"
                    ),
                    false,
                ));
            }
        }
    }
    Ok(())
}

fn loaded_model_for_state(state: &PluginState) -> Result<LoadedModel, IpcFailure> {
    let registry = lock_model_registry(state)?;
    match &*registry {
        ModelRegistry::Loaded(model) => Ok((**model).clone()),
        ModelRegistry::Loading { .. } => Err(IpcFailure::new(
            "model_load_in_progress",
            "wait for local model verification to finish before weaving",
            true,
        )),
        ModelRegistry::Unloading(_) => Err(IpcFailure::new(
            "model_unload_in_progress",
            "wait for the selected local model to finish unloading",
            true,
        )),
        ModelRegistry::ResidencyUnknown { reason } => Err(model_residency_unknown(reason)),
        ModelRegistry::Empty => Err(IpcFailure::new(
            "model_not_loaded",
            "load and verify a local raw-completion model before weaving",
            false,
        )),
    }
}

fn run_desktop_generation<R: Runtime>(
    app: &AppHandle<R>,
    identity: &GenerationFamilyIdentity,
    runs: &[(GenerationRunId, BranchId)],
    binding: &GenerationResultBinding,
    handle: &Arc<LlamaGenerationControl>,
) {
    let result = loop {
        match handle.receive_event_timeout(Duration::from_millis(10)) {
            Ok(Some(event)) => {
                if let Err(error) = persist_backend_event(app, identity, event) {
                    for (_, branch_id) in runs {
                        let _ = handle.cancel_branch(*branch_id);
                    }
                    break Err(error.message);
                }
            }
            Ok(None) | Err(LlamaBackendError::ResultDisconnected) => {}
            Err(error) => break Err(error.to_string()),
        }
        match handle.receive_result_timeout(Duration::ZERO) {
            Ok(result) => break Ok(result),
            Err(LlamaBackendError::ResultTimeout) => {}
            Err(error) => break Err(error.to_string()),
        }
    };

    let state = app.state::<PluginState>();
    let (persistence, terminal_class) = match result {
        Ok(result) => {
            let terminal_class =
                if result
                    .candidates
                    .iter()
                    .any(|candidate| candidate.terminal.status == GenerationTerminalStatus::Failed)
                {
                    GenerationTerminalClass::Failed
                } else if result.candidates.iter().all(|candidate| {
                    candidate.terminal.status == GenerationTerminalStatus::Completed
                }) {
                    GenerationTerminalClass::Completed
                } else {
                    GenerationTerminalClass::Cancelled
                };
            let drained = drain_backend_events(app, identity, handle);
            (
                drained
                    .and_then(|()| persist_generation_result(app, identity, runs, binding, result)),
                terminal_class,
            )
        }
        Err(error) => (
            Err(IpcFailure::new("generation_runtime_failed", error, true)),
            GenerationTerminalClass::Failed,
        ),
    };
    finish_desktop_generation_persistence(app, &state, identity, runs, persistence, terminal_class);
}

fn finish_desktop_generation_persistence<R: Runtime>(
    app: &AppHandle<R>,
    state: &PluginState,
    identity: &GenerationFamilyIdentity,
    runs: &[(GenerationRunId, BranchId)],
    persistence: Result<(), IpcFailure>,
    terminal_class: GenerationTerminalClass,
) {
    let terminalized = match persistence {
        Ok(()) => Ok(terminal_class),
        Err(primary) => fail_open_runs(state, identity, runs, &primary.message, app)
            .map(|()| GenerationTerminalClass::Failed)
            .map_err(|fallback| {
                IpcFailure::new(
                    "generation_terminal_persistence_failed",
                    format!(
                        "generation result persistence failed: {}; fallback terminal persistence also failed: {}",
                        primary.message, fallback.message
                    ),
                    true,
                )
            }),
    };
    let finalized = terminalized.and_then(|terminal_class| {
        release_family_after_terminal_persistence(state, identity, runs, terminal_class)
    });
    if let Err(error) = finalized {
        let _ = state
            .generations
            .mark_terminal_persistence_failure(&identity.request_id, error.message);
    }
}

fn drain_backend_events<R: Runtime>(
    app: &AppHandle<R>,
    identity: &GenerationFamilyIdentity,
    handle: &LlamaGenerationControl,
) -> Result<(), IpcFailure> {
    loop {
        match handle.receive_event_timeout(Duration::ZERO) {
            Ok(Some(event)) => persist_backend_event(app, identity, event)?,
            Ok(None) | Err(LlamaBackendError::ResultDisconnected) => return Ok(()),
            Err(error) => return Err(IpcFailure::backend(&error)),
        }
    }
}

fn persist_backend_event<R: Runtime>(
    app: &AppHandle<R>,
    identity: &GenerationFamilyIdentity,
    event: LoomEvent,
) -> Result<(), IpcFailure> {
    let LoomEvent::Generation(event) = event else {
        // Candidate and terminal identities emitted by the backend are
        // provisional. The store mints and emits the only promotable IDs.
        return Ok(());
    };
    if matches!(
        event.kind,
        GenerationEventKind::Queued
            | GenerationEventKind::CandidateReady { .. }
            | GenerationEventKind::CancellationRequested
    ) {
        return Ok(());
    }
    let canonical = {
        let state = app.state::<PluginState>();
        let mut session = lock_session_internal(&state)?;
        let store = require_bound_store(
            &mut session,
            &identity.project_id.to_string(),
            &identity.session_id.to_string(),
        )?;
        store
            .append_generation_event(event.run_id, event.kind)
            .map_err(IpcFailure::store)?
    };
    let lease = app
        .state::<PluginState>()
        .generation_lifecycle
        .current_lease(&identity.request_id)
        .map_err(|error| {
            IpcFailure::new(
                "generation_lifecycle_progress_failed",
                error.to_string(),
                false,
            )
        })?
        .ok_or_else(|| {
            IpcFailure::new(
                "generation_lifecycle_missing",
                "canonical generation progress has no authoritative lifecycle operation",
                false,
            )
        })?;
    app.state::<PluginState>()
        .generation_lifecycle
        .publish_progress(&lease, canonical.sequence)
        .map_err(|error| {
            IpcFailure::new(
                "generation_lifecycle_progress_failed",
                error.to_string(),
                false,
            )
        })?;
    // The renderer event is only a wakeup hint. Persistence plus the scoped
    // completion snapshot own recoverable state, so a suspended or closing
    // WebView must never turn an observer-delivery failure into cancellation
    // of otherwise healthy inference.
    let _ = emit_desktop_event(app, identity, LoomEvent::Generation(canonical));
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn persist_generation_result<R: Runtime>(
    app: &AppHandle<R>,
    identity: &GenerationFamilyIdentity,
    runs: &[(GenerationRunId, BranchId)],
    binding: &GenerationResultBinding,
    result: ExactContinuationResult,
) -> Result<(), IpcFailure> {
    let rebuilt_environment = model_environment_from_verified(&result.model)
        .map_err(|error| IpcFailure::backend(&error))?;
    if result.request_id != identity.request_id
        || result.first_word_choices != binding.first_word_choices
        || result.exact_prompt_blob_id != binding.exact_prompt_blob_id
        || BlobId::digest(result.exact_manuscript_prefix.as_bytes()) != binding.exact_prompt_blob_id
        || result.context_binding != binding.context_binding
        || result.model_environment != binding.model_environment
        || result.model != binding.model
        || rebuilt_environment != binding.model_environment
        || result.candidates.len() != runs.len()
        || binding.generations.len() != runs.len()
    {
        return Err(IpcFailure::new(
            "generation_provenance_mismatch",
            "the native batch result does not match its persisted prompt, model environment, or active branch family",
            false,
        ));
    }
    let expected = runs.iter().copied().collect::<BTreeMap<_, _>>();
    let mut seen = BTreeSet::new();
    for (input_index, candidate) in result.candidates.into_iter().enumerate() {
        let expected_branch = expected.get(&candidate.generation.run_id).ok_or_else(|| {
            IpcFailure::new(
                "generation_result_identity_mismatch",
                "the native batch returned an unknown generation run",
                false,
            )
        })?;
        let expected_generation = binding
            .generations
            .get(&candidate.generation.run_id)
            .ok_or_else(|| {
                IpcFailure::new(
                    "generation_result_identity_mismatch",
                    "the native batch returned an unknown persisted generation run",
                    false,
                )
            })?;
        if *expected_branch != candidate.generation.branch_id
            || candidate.generation.document_id != identity.document_id
            || &candidate.generation != expected_generation
            || !seen.insert(candidate.generation.run_id)
        {
            return Err(IpcFailure::new(
                "generation_result_identity_mismatch",
                "the native batch returned a branch under the wrong document identity",
                false,
            ));
        }
        validate_candidate_receipt_binding(
            &candidate,
            &identity.request_id,
            binding.exact_prompt_blob_id,
            PromptMode::Completion,
            &binding.context_binding,
            &binding.model,
            input_index,
            binding.first_word_choices,
        )
        .map_err(|error| {
            IpcFailure::new(
                "generation_provenance_mismatch",
                format!("native backend receipt validation failed: {error}"),
                false,
            )
        })?;

        let canonical_events = {
            let state = app.state::<PluginState>();
            let mut session = lock_session_internal(&state)?;
            let store = require_bound_store(
                &mut session,
                &identity.project_id.to_string(),
                &identity.session_id.to_string(),
            )?;
            let raw_event_blob = store
                .store_provenance_blob(&candidate.raw_event_stream_bytes)
                .map_err(IpcFailure::store)?;
            if raw_event_blob != candidate.token_trace.raw_event_stream_blob_id {
                return Err(IpcFailure::new(
                    "generation_provenance_mismatch",
                    "the native raw event stream does not match its preserved digest",
                    false,
                ));
            }
            let backend_receipt_blob = store
                .store_provenance_blob(&candidate.backend_receipt_bytes)
                .map_err(IpcFailure::store)?;
            let declared_receipt = candidate
                .token_trace
                .provenance
                .as_ref()
                .and_then(|provenance| provenance.backend_receipt_blob_id)
                .ok_or_else(|| {
                    IpcFailure::new(
                        "generation_provenance_missing",
                        "the native generation did not preserve a backend receipt digest",
                        false,
                    )
                })?;
            if backend_receipt_blob != declared_receipt {
                return Err(IpcFailure::new(
                    "generation_provenance_mismatch",
                    "the native backend receipt does not match its preserved digest",
                    false,
                ));
            }

            match candidate.terminal.status {
                GenerationTerminalStatus::Completed => {
                    let outcome = store
                        .finish_unverified_generation_candidate_for_diagnostics(
                            candidate.generation.run_id,
                            TerminalCandidateInput {
                                output_bytes: candidate.output_text.into_bytes(),
                                token_trace: candidate.token_trace,
                            },
                        )
                        .map_err(IpcFailure::store)?;
                    vec![
                        LoomEvent::Generation(outcome.candidate_ready_event),
                        LoomEvent::GenerationTerminal(outcome.terminal_event),
                    ]
                }
                status @ (GenerationTerminalStatus::Cancelled
                | GenerationTerminalStatus::Pruned
                | GenerationTerminalStatus::Rejected) => {
                    let outcome = store
                        .finish_generation_with_evidence(
                            candidate.generation.run_id,
                            TerminalGenerationInput {
                                status,
                                error: None,
                                evidence: TerminalEvidenceInput {
                                    partial_output_bytes: candidate.output_text.into_bytes(),
                                    token_trace: candidate.token_trace,
                                },
                            },
                        )
                        .map_err(IpcFailure::store)?;
                    vec![LoomEvent::GenerationTerminal(outcome.terminal_event)]
                }
                GenerationTerminalStatus::Failed => {
                    let outcome = store
                        .finish_generation_with_evidence(
                            candidate.generation.run_id,
                            TerminalGenerationInput {
                                status: GenerationTerminalStatus::Failed,
                                error: Some(format!(
                                    "native generation failed: {}",
                                    candidate.finish_reason
                                )),
                                evidence: TerminalEvidenceInput {
                                    partial_output_bytes: candidate.output_text.into_bytes(),
                                    token_trace: candidate.token_trace,
                                },
                            },
                        )
                        .map_err(IpcFailure::store)?;
                    vec![LoomEvent::GenerationTerminal(outcome.terminal_event)]
                }
            }
        };
        for event in canonical_events {
            let _ = emit_desktop_event(app, identity, event);
        }
    }
    Ok(())
}

fn fail_open_runs<R: Runtime>(
    state: &PluginState,
    identity: &GenerationFamilyIdentity,
    runs: &[(GenerationRunId, BranchId)],
    error: &str,
    app: &AppHandle<R>,
) -> Result<(), IpcFailure> {
    let terminals = terminalize_open_runs(state, identity, runs, error)?;
    for terminal in terminals {
        let _ = emit_desktop_event(app, identity, terminal);
    }
    Ok(())
}

fn fail_and_release_open_runs<R: Runtime>(
    state: &PluginState,
    identity: &GenerationFamilyIdentity,
    runs: &[(GenerationRunId, BranchId)],
    error: &str,
    app: &AppHandle<R>,
) -> Result<(), IpcFailure> {
    fail_open_runs(state, identity, runs, error, app)?;
    release_family_after_terminal_persistence(
        state,
        identity,
        runs,
        GenerationTerminalClass::Failed,
    )
}

fn terminalize_open_runs(
    state: &PluginState,
    identity: &GenerationFamilyIdentity,
    runs: &[(GenerationRunId, BranchId)],
    error: &str,
) -> Result<Vec<LoomEvent>, IpcFailure> {
    let message = if error.trim().is_empty() {
        "local generation failed without an error message".to_string()
    } else {
        error.to_string()
    };
    let mut session = lock_session_internal(state)?;
    let store = require_bound_store(
        &mut session,
        &identity.project_id.to_string(),
        &identity.session_id.to_string(),
    )?;
    let mut terminals = Vec::new();
    for (run_id, _) in runs {
        match store
            .generation_terminal_count(*run_id)
            .map_err(IpcFailure::store)?
        {
            0 => terminals.push(LoomEvent::GenerationTerminal(
                store
                    .finish_generation(
                        *run_id,
                        GenerationTerminalStatus::Failed,
                        Some(message.clone()),
                    )
                    .map_err(IpcFailure::store)?,
            )),
            1 => {}
            count => {
                return Err(IpcFailure::new(
                    "generation_terminal_count_invalid",
                    format!(
                        "generation run {run_id} has {count} terminal events; expected exactly one"
                    ),
                    false,
                ));
            }
        }
    }
    Ok(terminals)
}

fn release_family_after_terminal_persistence(
    state: &PluginState,
    identity: &GenerationFamilyIdentity,
    runs: &[(GenerationRunId, BranchId)],
    terminal_class: GenerationTerminalClass,
) -> Result<(), IpcFailure> {
    {
        let mut session = lock_session_internal(state)?;
        let store = require_bound_store(
            &mut session,
            &identity.project_id.to_string(),
            &identity.session_id.to_string(),
        )?;
        for (run_id, _) in runs {
            let count = store
                .generation_terminal_count(*run_id)
                .map_err(IpcFailure::store)?;
            if count != 1 {
                return Err(IpcFailure::new(
                    "generation_terminal_not_durable",
                    format!("generation run {run_id} has {count} durable terminal events"),
                    true,
                ));
            }
        }
    }
    let lease = state
        .generation_lifecycle
        .current_lease(&identity.request_id)
        .map_err(|error| {
            IpcFailure::new(
                "generation_lifecycle_terminal_failed",
                error.to_string(),
                false,
            )
        })?
        .ok_or_else(|| {
            IpcFailure::new(
                "generation_lifecycle_missing",
                "durable generation terminal has no authoritative lifecycle operation",
                false,
            )
        })?;
    state
        .generations
        .complete_family(&identity.request_id)
        .map_err(|error| IpcFailure::generation_registry(&error))?
        .ok_or_else(|| {
            IpcFailure::new(
                "generation_family_not_active",
                "the terminalized generation family was not active in the lifecycle registry",
                false,
            )
        })?;
    let lifecycle_result = if terminal_class == GenerationTerminalClass::Failed {
        state.generation_lifecycle.fail_and_release(&lease)
    } else {
        state
            .generation_lifecycle
            .terminal_and_release(&lease, terminal_class)
    };
    lifecycle_result.map_err(|error| {
        IpcFailure::new(
            "generation_lifecycle_terminal_failed",
            error.to_string(),
            false,
        )
    })?;
    Ok(())
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn generation_cancel<R: Runtime>(
    project_id: String,
    session_id: String,
    command_id: String,
    run_id: String,
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<Receipt, IpcFailure> {
    let command_id = parse_command_id(&command_id)?;
    let run_id = run_id.parse::<GenerationRunId>().map_err(|_| {
        IpcFailure::new(
            "invalid_generation_run_id",
            "generation run ID is not a valid ULID",
            false,
        )
    })?;
    let route = state
        .generations
        .route_for_run(run_id)
        .map_err(|error| IpcFailure::generation_registry(&error))?
        .ok_or_else(|| {
            IpcFailure::new(
                "generation_not_active",
                "the requested generation is no longer active",
                false,
            )
        })?;
    if route.identity.project_id.to_string() != project_id
        || route.identity.session_id.to_string() != session_id
    {
        return Err(IpcFailure::new(
            "stale_project_session",
            "this generation belongs to another project session",
            false,
        ));
    }
    let outcome = {
        let mut session = lock_session(&state)?;
        let store = require_bound_store(&mut session, &project_id, &session_id)?;
        store
            .request_cancel_generation_with_command(command_id, CancelGenerationCommand { run_id })
            .map_err(IpcFailure::store)?
    };
    // Persist the user's request before delivering the process-local side
    // effect. Reaching a terminal state in this interval is benign: a cancel
    // request is not a promise that the terminal status will be Cancelled.
    if let Some(event) = outcome.event {
        let _delivered = state
            .generations
            .cancel_run(route.identity.project_id, route.identity.session_id, run_id)
            .map_err(|error| IpcFailure::generation_registry(&error))?;
        emit_desktop_event(&app, &route.identity, LoomEvent::Generation(event))?;
    }
    let mut receipt = Receipt::from(outcome.receipt);
    receipt.request_fingerprint = Some(outcome.request_fingerprint.to_string());
    receipt.replayed = outcome.replayed;
    Ok(receipt)
}

#[tauri::command]
async fn candidate_keep(
    project_id: String,
    session_id: String,
    command_id: String,
    candidate_id: String,
    state: State<'_, PluginState>,
) -> Result<Receipt, IpcFailure> {
    let command_id = parse_command_id(&command_id)?;
    let candidate_id = parse_candidate_id(&candidate_id)?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let outcome = store
        .keep_alternative_with_command(
            command_id,
            loom_types::KeepAlternativeCommand { candidate_id },
        )
        .map_err(IpcFailure::store)?;
    let mut receipt = Receipt::from(outcome.receipt);
    receipt.request_fingerprint = Some(outcome.request_fingerprint.to_string());
    receipt.replayed = outcome.replayed;
    Ok(receipt)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn candidate_promote(
    project_id: String,
    session_id: String,
    command_id: String,
    candidate_id: String,
    expected_source_revision_id: String,
    expected_visible_blob_id: String,
    state: State<'_, PluginState>,
) -> Result<Receipt, IpcFailure> {
    let command_id = parse_command_id(&command_id)?;
    let candidate_id = parse_candidate_id(&candidate_id)?;
    let expected_source_revision_id =
        expected_source_revision_id
            .parse::<RevisionId>()
            .map_err(|_| {
                IpcFailure::new(
                    "invalid_revision_id",
                    "source revision ID is not a valid ULID",
                    false,
                )
            })?;
    let expected_visible_blob_id = expected_visible_blob_id.parse::<BlobId>().map_err(|_| {
        IpcFailure::new(
            "invalid_blob_id",
            "visible blob ID is not a valid SHA-256 digest",
            false,
        )
    })?;
    let mut session = lock_session(&state)?;
    let store = require_bound_store(&mut session, &project_id, &session_id)?;
    let outcome = store
        .accept_diagnostic_candidate_with_command(
            command_id,
            loom_types::PromoteCandidateCommand {
                candidate_id,
                expected_source_revision_id,
                expected_visible_blob_id,
            },
        )
        .map_err(IpcFailure::store)?;
    let result_blob_id = outcome.save.blob_id.to_string();
    let request_fingerprint = outcome.request_fingerprint.to_string();
    let replayed = outcome.replayed;
    let visible_projection = outcome.visible_projection;
    let mut receipt = Receipt::from(outcome.save.receipt);
    receipt.result_blob_id = Some(result_blob_id);
    receipt.request_fingerprint = Some(request_fingerprint);
    receipt.replayed = replayed;
    receipt.visible_projection = Some(visible_projection);
    Ok(receipt)
}

fn parse_command_id(value: &str) -> Result<CommandId, IpcFailure> {
    value.parse::<CommandId>().map_err(|_| {
        IpcFailure::new(
            "invalid_command_id",
            "command ID is not a valid ULID",
            false,
        )
    })
}

fn parse_candidate_id(value: &str) -> Result<CandidateId, IpcFailure> {
    value.parse::<CandidateId>().map_err(|_| {
        IpcFailure::new(
            "invalid_candidate_id",
            "candidate ID is not a valid ULID",
            false,
        )
    })
}

fn parse_document_id(value: &str) -> Result<DocumentId, IpcFailure> {
    value.parse::<DocumentId>().map_err(|_| {
        IpcFailure::new(
            "invalid_document_id",
            "document ID is not a valid ULID",
            false,
        )
    })
}

fn parse_generation_run_id(value: &str) -> Result<GenerationRunId, IpcFailure> {
    value.parse::<GenerationRunId>().map_err(|_| {
        IpcFailure::new(
            "invalid_generation_run_id",
            "generation run ID is not a valid ULID",
            false,
        )
    })
}

fn emit_desktop_event<R: Runtime>(
    app: &AppHandle<R>,
    identity: &GenerationFamilyIdentity,
    event: LoomEvent,
) -> Result<(), IpcFailure> {
    app.emit(
        "loom://generation",
        DesktopLoomEvent {
            project_id: identity.project_id.to_string(),
            session_id: identity.session_id.to_string(),
            document_id: identity.document_id.to_string(),
            request_id: identity.request_id.clone(),
            event,
        },
    )
    .map_err(|error| {
        IpcFailure::new(
            "generation_event_emit_failed",
            format!("the desktop could not publish generation state: {error}"),
            true,
        )
    })
}

fn prepare_application_exit_request<R: Runtime>(app: &AppHandle<R>) -> bool {
    let Some(state) = app.try_state::<PluginState>() else {
        return false;
    };
    record_application_exit_request(&state)
}

/// `RunEvent::Exit` is the last synchronous boundary before Tauri calls
/// `cleanup_before_exit`. On macOS, Dock Quit and `AppleEvent` Quit can reach
/// this boundary without an interceptable `ExitRequested`, so this fallback
/// owns the same admission barrier and performs all joins on the event-loop
/// thread before AppKit/static teardown may continue.
fn quiesce_unpreventable_runtime_exit<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<PluginState>() else {
        return;
    };
    if state.exit_authorized.load(Ordering::Acquire) {
        return;
    }
    state.close_requested.store(true, Ordering::Release);
    let mut phase = state
        .application
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *phase == ApplicationPhase::ExitAuthorized || state.exit_authorized.load(Ordering::Acquire) {
        return;
    }
    *phase = ApplicationPhase::Closing;
    state.peer_compute.close_and_drain();
    tauri::async_runtime::block_on(state.signal.shutdown());
    tauri::async_runtime::block_on(state.cabals.shutdown());
    state
        .prepared_project
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take();
    let mut failed = false;
    if let Err(error) = state.generation_lifecycle.quiesce() {
        eprintln!("Loom could not quiesce generation lifecycle before runtime exit: {error}");
        failed = true;
    }

    // Owning `phase` is an application-wide admission barrier. Worker
    // reservations borrow an admission guard until their JoinHandle and
    // cancellation authority are attached, making a detached start
    // impossible at this point in safe code.
    let desktop_workers = state.join_desktop_workers_for_exit();
    if let Err(error) = tauri::async_runtime::block_on(state.speech_input.shutdown()) {
        eprintln!("Loom speech teardown: {error}");
        failed = true;
    }
    if let Err(error) = state.shutdown_inference() {
        eprintln!("Loom inference teardown: {}", error.message);
        failed = true;
    }
    let _model_lifecycle = state
        .model_lifecycle
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut model_registry = state
        .model
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let native_runtime = state.native_runtime.shutdown_for_process_exit();
    *model_registry = ModelRegistry::Empty;
    if let Err(error) = state.generation_lifecycle.close() {
        eprintln!("Loom generation lifecycle did not close before runtime exit: {error}");
        failed = true;
    }
    if failed {
        // Physical drains still ran. Do not turn their completion into a
        // successful authorization after any independent finalizer failed.
        return;
    }
    let proof = ApplicationShutdownProof::from_process_exit(native_runtime, desktop_workers);
    let joined = proof.joined_worker_count();
    *phase = ApplicationPhase::ExitAuthorized;
    state.exit_authorized.store(true, Ordering::Release);
    eprintln!("Loom joined {joined} owned worker(s) before unpreventable runtime exit");
}

fn emit_application_close_request<R: Runtime>(app: &AppHandle<R>) {
    let _ = app.emit("loom://application-close-requested", ());
}

fn record_application_exit_request(state: &PluginState) -> bool {
    if state.exit_authorized.load(Ordering::Acquire) {
        true
    } else {
        // AppKit invokes this path on its event thread. Recording intent must
        // never wait for the admission mutex held while native work starts.
        state.close_requested.store(true, Ordering::Release);
        false
    }
}

fn begin_application_close(state: &PluginState) -> Result<ApplicationCloseAttempt<'_>, IpcFailure> {
    state.close_requested.store(true, Ordering::Release);
    let mut phase = lock_application_phase(state)?;
    match *phase {
        ApplicationPhase::Running => {
            *phase = ApplicationPhase::Closing;
            Ok(ApplicationCloseAttempt {
                state,
                phase,
                authorized: false,
            })
        }
        ApplicationPhase::Closing => Err(IpcFailure::new(
            "application_close_in_progress",
            "Loom is already proving that native work is safe to close",
            true,
        )),
        ApplicationPhase::ExitAuthorized => Err(IpcFailure::new(
            "application_exit_authorized",
            "Loom has already authorized native process exit",
            false,
        )),
    }
}

fn ensure_application_running(state: &PluginState, action: &str) -> Result<(), IpcFailure> {
    drop(lock_application_admission(state, action)?);
    Ok(())
}

fn lock_application_admission<'a>(
    state: &'a PluginState,
    action: &str,
) -> Result<std::sync::MutexGuard<'a, ApplicationPhase>, IpcFailure> {
    if state.close_requested.load(Ordering::Acquire) {
        return Err(IpcFailure::new(
            "application_quiescing",
            format!("Loom will not start {action} while the application is closing"),
            true,
        ));
    }
    let phase = lock_application_phase(state)?;
    // The second load establishes admission before a later close request, or
    // observes that request and refuses the work while still holding phase.
    if *phase == ApplicationPhase::Running && !state.close_requested.load(Ordering::Acquire) {
        Ok(phase)
    } else {
        Err(IpcFailure::new(
            "application_quiescing",
            format!("Loom will not start {action} while the application is closing"),
            true,
        ))
    }
}

fn lock_application_phase(
    state: &PluginState,
) -> Result<std::sync::MutexGuard<'_, ApplicationPhase>, IpcFailure> {
    state.application.lock().map_err(|_| {
        IpcFailure::new(
            "application_state_poisoned",
            "the application lifecycle entered an invalid state; Loom will not infer safe exit",
            false,
        )
    })
}

impl ApplicationCloseAttempt<'_> {
    fn authorize(mut self, proof: ApplicationShutdownProof) -> ReadyToExit {
        debug_assert_eq!(*self.phase, ApplicationPhase::Closing);
        *self.phase = ApplicationPhase::ExitAuthorized;
        self.state.exit_authorized.store(true, Ordering::Release);
        self.authorized = true;
        ReadyToExit { proof }
    }
}

impl Drop for ApplicationCloseAttempt<'_> {
    fn drop(&mut self) {
        if self.authorized {
            return;
        }
        if *self.phase == ApplicationPhase::Closing
            && self.state.generation_lifecycle.resume().is_ok()
        {
            *self.phase = ApplicationPhase::Running;
        }
    }
}

fn exit_application<R: Runtime>(app: &AppHandle<R>, permit: ReadyToExit) {
    let ReadyToExit { proof } = permit;
    let _joined_worker_count = proof.joined_worker_count();
    app.exit(0);
}

impl ApplicationShutdownProof {
    fn joined_worker_count(&self) -> usize {
        let native_workers = match &self.native_runtime {
            ApplicationNativeShutdown::Graceful(proof) => proof.joined_worker_count(),
            ApplicationNativeShutdown::ProcessExit(proof) => proof.joined_worker_count(),
        };
        native_workers.saturating_add(self.desktop_workers.joined_worker_count())
    }

    #[cfg(test)]
    fn from_graceful(
        native_runtime: JoinedLlamaRuntime,
        desktop_workers: DesktopWorkersJoined,
    ) -> Self {
        Self {
            native_runtime: ApplicationNativeShutdown::Graceful(native_runtime),
            desktop_workers,
        }
    }

    fn from_process_exit(
        native_runtime: ProcessExitJoinedLlamaRuntime,
        desktop_workers: DesktopWorkersJoined,
    ) -> Self {
        Self {
            native_runtime: ApplicationNativeShutdown::ProcessExit(native_runtime),
            desktop_workers,
        }
    }
}

impl DesktopWorkersJoined {
    fn joined_worker_count(&self) -> usize {
        self.model_loads
            .count()
            .saturating_add(self.generation_workers.joined_worker_count())
            .saturating_add(self.download_workers.count())
    }
}

impl PluginState {
    fn join_desktop_workers(&self) -> Result<DesktopWorkersJoined, IpcFailure> {
        archive_friends::drain(self, PROJECT_CLOSE_GENERATION_WAIT)?;
        self.imports.shutdown()?;
        self.previews.shutdown()?;
        let model_loads = self.model_loads.close_and_drain();
        self.downloads
            .cancel_all_active(now_unix_ms())
            .map_err(|error| IpcFailure::model_download_registry(&error))?;
        let download_workers = self.download_workers.join_all()?;
        let active_downloads = self
            .downloads
            .active_count()
            .map_err(|error| IpcFailure::model_download_registry(&error))?;
        if active_downloads != 0 {
            return Err(IpcFailure::new(
                "model_download_terminal_missing",
                format!(
                    "{active_downloads} joined model download worker(s) failed to record terminal state"
                ),
                false,
            ));
        }
        let generation_workers = self.generation_workers.join_all()?;
        if !model_loads.belongs_to(&self.model_loads)
            || !generation_workers.belongs_to(&self.generation_workers)
            || !download_workers.belongs_to(&self.download_workers)
        {
            return Err(IpcFailure::new(
                "desktop_worker_identity_mismatch",
                "desktop worker shutdown authority came from a different registry instance",
                false,
            ));
        }
        Ok(DesktopWorkersJoined {
            model_loads,
            generation_workers,
            download_workers,
        })
    }

    /// Infallible final event-loop drain. Every worker owning a `JoinHandle` is
    /// removed under a poison-recovering registry lock, cancelled, and joined
    /// before the returned exact-registry facts are assembled.
    fn join_desktop_workers_for_exit(&self) -> DesktopWorkersJoined {
        self.archive_friends.cancel_and_drain_for_exit();
        if let Err(error) = self.imports.shutdown() {
            eprintln!("Loom import drain: {}", error.message);
        }
        if let Err(error) = self.previews.shutdown() {
            eprintln!("Loom preview drain: {}", error.message);
        }
        let model_loads = self.model_loads.close_and_drain();
        // Running worker slots retain the authoritative cancellation handles.
        // Avoid fallible semantic registries at this unpreventable boundary.
        let download_workers = self.download_workers.join_all_for_exit();
        let generation_workers = self.generation_workers.join_all_for_exit();
        DesktopWorkersJoined {
            model_loads,
            generation_workers,
            download_workers,
        }
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn application_close<R: Runtime>(
    app: AppHandle<R>,
    state: State<'_, PluginState>,
) -> Result<(), IpcFailure> {
    let _audio = state.audio_capture.close_guard()?;
    let close_attempt = begin_application_close(&state)?;
    archive_friends::drain(&state, PROJECT_CLOSE_GENERATION_WAIT)?;
    lock_prepared_project(&state)?.take();
    terminal::drain_workspace_runs(&state, PROJECT_CLOSE_GENERATION_WAIT)?;
    if state
        .generations
        .active_branch_count()
        .map_err(|error| IpcFailure::generation_registry(&error))?
        != 0
    {
        return Err(IpcFailure::new(
            "generation_active",
            "cancel or finish every active strand before closing Loom",
            true,
        ));
    }
    {
        let session = lock_session_internal(&state)?;
        if session.phase != SessionPhase::Closed {
            return Err(IpcFailure::new(
                "project_must_close_first",
                "Loom refuses to close the window while a project session is active",
                false,
            ));
        }
    }
    state.generation_lifecycle.quiesce().map_err(|error| {
        IpcFailure::new(
            "generation_lifecycle_quiesce_failed",
            error.to_string(),
            true,
        )
    })?;
    tauri::async_runtime::block_on(state.speech_input.shutdown())
        .map_err(|error| IpcFailure::speech_input(&error))?;
    let desktop_workers = state.join_desktop_workers()?;
    state.shutdown_inference()?;
    let _model_lifecycle = lock_model_lifecycle(&state)?;
    let mut model_registry = lock_model_registry(&state)?;
    ensure_model_registry_ready_for_application_shutdown(&model_registry)?;
    let native_runtime = match state.native_runtime.shutdown_joined() {
        Ok(joined) => ApplicationNativeShutdown::Graceful(joined),
        Err(error) => {
            eprintln!("Loom graceful native shutdown required the process-exit drain: {error}");
            ApplicationNativeShutdown::ProcessExit(state.native_runtime.shutdown_for_process_exit())
        }
    };
    *model_registry = ModelRegistry::Empty;
    let proof = ApplicationShutdownProof {
        native_runtime,
        desktop_workers,
    };
    state.generation_lifecycle.close().map_err(|error| {
        IpcFailure::new("generation_lifecycle_not_drained", error.to_string(), true)
    })?;
    let permit = close_attempt.authorize(proof);
    tauri::async_runtime::block_on(state.signal.shutdown());
    tauri::async_runtime::block_on(state.cabals.shutdown());
    exit_application(&app, permit);
    Ok(())
}

fn ensure_model_registry_ready_for_application_shutdown(
    registry: &ModelRegistry,
) -> Result<(), IpcFailure> {
    match registry {
        ModelRegistry::Empty | ModelRegistry::Loaded(_) => Ok(()),
        ModelRegistry::Loading { .. } => Err(IpcFailure::new(
            "model_load_in_progress",
            "wait for local model verification before closing Loom",
            true,
        )),
        ModelRegistry::Unloading(_) => Err(IpcFailure::new(
            "model_unload_in_progress",
            "wait for local model teardown before closing Loom",
            true,
        )),
        ModelRegistry::ResidencyUnknown { reason } => Err(model_residency_unknown(reason)),
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn application_close_abort(state: State<'_, PluginState>) -> Result<(), IpcFailure> {
    abort_application_close(&state)
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn application_close_pending(state: State<'_, PluginState>) -> Result<bool, IpcFailure> {
    application_close_is_pending(&state)
}

fn application_close_is_pending(state: &PluginState) -> Result<bool, IpcFailure> {
    if state.close_requested.load(Ordering::Acquire) {
        return Ok(true);
    }
    Ok(*lock_application_phase(state)? != ApplicationPhase::Running)
}

fn abort_application_close(state: &PluginState) -> Result<(), IpcFailure> {
    let phase = match state.application.try_lock() {
        Ok(phase) => phase,
        Err(TryLockError::WouldBlock) => {
            return Err(IpcFailure::new(
                "application_close_in_progress",
                "wait for the current native close proof before resuming Loom",
                true,
            ));
        }
        Err(TryLockError::Poisoned(_)) => {
            return Err(IpcFailure::new(
                "application_state_poisoned",
                "the application lifecycle entered an invalid state; Loom will not infer safe exit",
                false,
            ));
        }
    };
    match *phase {
        ApplicationPhase::Running => {
            state.model_loads.reopen_after_aborted_close()?;
            state.close_requested.store(false, Ordering::Release);
            Ok(())
        }
        ApplicationPhase::Closing => Err(IpcFailure::new(
            "application_close_in_progress",
            "wait for the current native close proof before resuming Loom",
            true,
        )),
        ApplicationPhase::ExitAuthorized => Err(IpcFailure::new(
            "application_exit_authorized",
            "native process exit has already been authorized",
            false,
        )),
    }
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn focus_mode_set(
    project_id: String,
    session_id: String,
    enabled: bool,
    state: State<'_, PluginState>,
) -> Result<(), IpcFailure> {
    let mut session = lock_session(&state)?;
    let project_id_typed = require_bound_store(&mut session, &project_id, &session_id)?
        .manifest()
        .project_id;
    let session_id_typed = session.active_session_id.ok_or_else(|| {
        IpcFailure::new(
            "corrupt_project_session",
            "the live project session is missing its session ID",
            false,
        )
    })?;
    session.agency.set_focus_mode(enabled);
    drop(session);
    if enabled {
        state.archive_friends.cancel_all();
        state
            .generations
            .cancel_session(project_id_typed, session_id_typed)
            .map_err(|error| IpcFailure::generation_registry(&error))?;
    }
    Ok(())
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)]
fn suggestions_set(
    project_id: String,
    session_id: String,
    enabled: bool,
    state: State<'_, PluginState>,
) -> Result<(), IpcFailure> {
    let mut session = lock_session(&state)?;
    let project_id_typed = require_bound_store(&mut session, &project_id, &session_id)?
        .manifest()
        .project_id;
    let session_id_typed = session.active_session_id.ok_or_else(|| {
        IpcFailure::new(
            "corrupt_project_session",
            "the live project session is missing its session ID",
            false,
        )
    })?;
    session.agency.set_automation_enabled(enabled);
    drop(session);
    if !enabled {
        state.archive_friends.cancel_all();
        state
            .generations
            .cancel_session(project_id_typed, session_id_typed)
            .map_err(|error| IpcFailure::generation_registry(&error))?;
    }
    Ok(())
}

fn snapshot_for(
    store: &ProjectStore,
    session_id: CommandId,
) -> Result<ProjectSnapshot, IpcFailure> {
    store
        .reconcile_document_lifecycle()
        .map_err(IpcFailure::store)?;
    let documents = store
        .list_documents()
        .map_err(IpcFailure::store)?
        .into_iter()
        .map(|summary| -> Result<Option<DocumentSummary>, IpcFailure> {
            let title = summary
                .display_title
                .clone()
                .unwrap_or_else(|| title_for_path(&summary.relative_path));
            let (active_blob_id, word_count, externally_modified) =
                if summary.active_revision_id.is_some() {
                    let reconciliation = store
                        .reconciliation_snapshot(&summary.relative_path)
                        .map_err(IpcFailure::store)?;
                    let Some(visible) = reconciliation.visible.as_ref() else {
                        return Ok(None);
                    };
                    let word_count = count_words(&visible.text);
                    (
                        Some(reconciliation.active_blob_id.to_string()),
                        word_count,
                        !reconciliation.visible_matches_active,
                    )
                } else {
                    (None, 0, false)
                };
            Ok(Some(DocumentSummary {
                document_id: summary.document_id.to_string(),
                title,
                relative_path: summary.relative_path,
                kind: summary.kind,
                revision_id: summary.active_revision_id.map(|id| id.to_string()),
                active_blob_id,
                word_count,
                externally_modified,
            }))
        })
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .flatten()
        .collect();
    let root = store
        .root()
        .to_str()
        .ok_or_else(|| {
            IpcFailure::new(
                "non_utf8_project_path",
                "project path is not valid UTF-8",
                false,
            )
        })?
        .to_owned();
    Ok(ProjectSnapshot {
        project_id: store.manifest().project_id.to_string(),
        session_id: session_id.to_string(),
        title: store.manifest().name.clone(),
        root,
        schema_version: store.manifest().schema_version,
        documents,
        directories: store.folder_directories().to_vec(),
        retained_output_document_ids: ["retained experiment", "retained expression"]
            .into_iter()
            .map(|reason| store.document_ids_created_with_reason(reason))
            .collect::<Result<Vec<_>, _>>()
            .map_err(IpcFailure::store)?
            .into_iter()
            .flatten()
            .map(|id| id.to_string())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect(),
        folder_warnings: store.folder_warnings().to_vec(),
        pending_recovery: store.pending_outbox_count().map_err(IpcFailure::store)?,
    })
}

fn open_document_from(
    document: LoadedDocument,
    draft: Option<TransientDraft>,
    display_title: Option<String>,
) -> OpenDocument {
    let word_count = count_words(&document.text);
    let title = display_title.unwrap_or_else(|| title_for_path(&document.relative_path));
    OpenDocument {
        visible_blob_id: document.blob_id.to_string(),
        summary: DocumentSummary {
            document_id: document.document_id.to_string(),
            title,
            relative_path: document.relative_path,
            kind: document.kind,
            revision_id: Some(document.revision_id.to_string()),
            active_blob_id: Some(document.blob_id.to_string()),
            word_count,
            externally_modified: false,
        },
        text: document.text,
        transient_draft: draft.map(|draft| transient_draft_snapshot(draft, false)),
    }
}

fn transient_draft_snapshot(draft: TransientDraft, replayed: bool) -> TransientDraftSnapshot {
    TransientDraftSnapshot {
        document_id: draft.document_id.to_string(),
        source_revision_id: draft.source_revision_id.to_string(),
        blob_id: draft.blob_id.to_string(),
        version: draft.version.to_string(),
        kind: draft.kind,
        text: draft.text,
        updated_at_unix_ms: draft.updated_at_ms,
        replayed,
    }
}

fn transient_draft_write_receipt(
    draft: &TransientDraft,
    replayed: bool,
) -> TransientDraftWriteReceipt {
    TransientDraftWriteReceipt {
        document_id: draft.document_id.to_string(),
        source_revision_id: draft.source_revision_id.to_string(),
        blob_id: draft.blob_id.to_string(),
        version: draft.version.to_string(),
        kind: draft.kind,
        updated_at_unix_ms: draft.updated_at_ms,
        replayed,
    }
}

fn ensure_document_id(document: &LoadedDocument, expected: &str) -> Result<(), IpcFailure> {
    ensure_document_identity(&document.document_id.to_string(), expected)
}

fn ensure_document_identity(actual: &str, expected: &str) -> Result<(), IpcFailure> {
    if actual != expected {
        return Err(IpcFailure::new(
            "document_identity_mismatch",
            "the document identity does not match the authorized project entry",
            false,
        ));
    }
    Ok(())
}

fn ensure_registered_document(
    store: &ProjectStore,
    relative_path: &str,
    document_id: &str,
) -> Result<(), IpcFailure> {
    registered_document_kind(store, relative_path, document_id).map(|_| ())
}

fn registered_document_kind(
    store: &ProjectStore,
    relative_path: &str,
    document_id: &str,
) -> Result<DocumentKind, IpcFailure> {
    let stored_document = store
        .list_documents()
        .map_err(IpcFailure::store)?
        .into_iter()
        .find(|candidate| candidate.relative_path == relative_path)
        .ok_or_else(|| {
            IpcFailure::new(
                "document_not_found",
                "the requested document is not registered in this project",
                false,
            )
        })?;
    ensure_document_identity(&stored_document.document_id.to_string(), document_id)?;
    Ok(stored_document.kind)
}

fn lock_session(state: &PluginState) -> Result<std::sync::MutexGuard<'_, Session>, IpcFailure> {
    // The session mutex is the authoritative admission boundary across every
    // renderer and renderer reload. Session critical sections are bounded and
    // never encompass a native chooser or an async generation drain, so wait
    // here instead of leaking lock timing to the UI as `project_busy`.
    state.session.lock().map_err(|_| {
        IpcFailure::new(
            "session_poisoned",
            "the project session entered an invalid state; restart Loom",
            false,
        )
    })
}

fn lock_session_internal(
    state: &PluginState,
) -> Result<std::sync::MutexGuard<'_, Session>, IpcFailure> {
    lock_session(state)
}

fn lock_model_registry(
    state: &PluginState,
) -> Result<std::sync::MutexGuard<'_, ModelRegistry>, IpcFailure> {
    state.model.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => IpcFailure::new(
            "model_registry_busy",
            "another bounded model operation is still running; retry shortly",
            true,
        ),
        TryLockError::Poisoned(_) => IpcFailure::new(
            "model_registry_poisoned",
            "the model registry entered an invalid state; restart Loom",
            false,
        ),
    })
}

#[derive(Debug)]
struct ModelLifecycleGuard<'a> {
    _model: std::sync::MutexGuard<'a, ()>,
    _foreground: peer_compute::ForegroundModel,
}

fn lock_model_lifecycle(state: &PluginState) -> Result<ModelLifecycleGuard<'_>, IpcFailure> {
    let foreground = state.peer_compute.foreground();
    let model = state
        .model_lifecycle
        .try_lock()
        .map_err(|error| match error {
            TryLockError::WouldBlock => IpcFailure::new(
                "model_lifecycle_busy",
                "another bounded model lifecycle operation is still running; retry shortly",
                true,
            ),
            TryLockError::Poisoned(_) => IpcFailure::new(
                "model_lifecycle_poisoned",
                "the model lifecycle entered an invalid state; restart Loom",
                false,
            ),
        })?;
    Ok(ModelLifecycleGuard {
        _model: model,
        _foreground: foreground,
    })
}

fn ensure_no_active_generations(state: &PluginState, action: &str) -> Result<(), IpcFailure> {
    if state
        .generations
        .active_local_branch_count()
        .map_err(|error| IpcFailure::generation_registry(&error))?
        == 0
    {
        return Ok(());
    }
    Err(IpcFailure::new(
        "generation_active",
        format!("finish or cancel active strands before {action}"),
        true,
    ))
}

fn require_bound_store<'a>(
    session: &'a mut Session,
    project_id: &str,
    session_id: &str,
) -> Result<&'a mut ProjectStore, IpcFailure> {
    if session.phase != SessionPhase::Open {
        return Err(IpcFailure::new(
            "project_not_open",
            "open a Loom project first",
            false,
        ));
    }
    let active_session_id = session
        .active_session_id
        .ok_or_else(|| IpcFailure::new("project_not_open", "open a Loom project first", false))?;
    if active_session_id.to_string() != session_id {
        return Err(IpcFailure::new(
            "stale_project_session",
            "this command belongs to an expired project session",
            false,
        ));
    }
    let store = session
        .store
        .as_mut()
        .ok_or_else(|| IpcFailure::new("project_not_open", "open a Loom project first", false))?;
    if store.manifest().project_id.to_string() != project_id {
        return Err(IpcFailure::new(
            "project_identity_mismatch",
            "this command does not belong to the open project",
            false,
        ));
    }
    Ok(store)
}

fn title_for_path(path: &str) -> String {
    PathBuf::from(path)
        .file_stem()
        .and_then(std::ffi::OsStr::to_str)
        .map(|stem| stem.replace(['-', '_'], " "))
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| Path::new(path).to_string_lossy().into_owned())
}

fn count_words(text: &str) -> usize {
    text.split_whitespace().count()
}

impl From<CommandReceipt> for Receipt {
    fn from(receipt: CommandReceipt) -> Self {
        Self {
            command_id: receipt.command_id.to_string(),
            command_kind: receipt.command.as_str().to_owned(),
            project_id: receipt.project_id.to_string(),
            schema_version: receipt.project_schema_version,
            source_revision_id: receipt.source_revision_id.map(|id| id.to_string()),
            result_revision_id: receipt
                .resulting_revision_ids
                .last()
                .map(ToString::to_string),
            result_blob_id: None,
            request_fingerprint: None,
            replayed: false,
            visible_projection: None,
            artifact_ids: receipt
                .resulting_artifact_ids
                .into_iter()
                .map(|id| id.to_string())
                .collect(),
            completed_at_unix_ms: receipt.completed_at_ms,
        }
    }
}

impl From<IdempotentSaveOutcome> for Receipt {
    fn from(outcome: IdempotentSaveOutcome) -> Self {
        let result_blob_id = outcome.save.blob_id.to_string();
        let request_fingerprint = outcome.request_fingerprint.to_string();
        let replayed = outcome.replayed;
        let visible_projection = outcome.visible_projection;
        let mut receipt = Self::from(outcome.save.receipt);
        receipt.result_blob_id = Some(result_blob_id);
        receipt.request_fingerprint = Some(request_fingerprint);
        receipt.replayed = replayed;
        receipt.visible_projection = Some(visible_projection);
        receipt
    }
}

impl From<ExternalReconciliationOutcome> for Receipt {
    fn from(outcome: ExternalReconciliationOutcome) -> Self {
        let result_blob_id = outcome.save.blob_id.to_string();
        let request_fingerprint = outcome.request_fingerprint.to_string();
        let replayed = outcome.replayed;
        let visible_projection = outcome.visible_projection;
        let mut receipt = Self::from(outcome.save.receipt);
        receipt.result_blob_id = Some(result_blob_id);
        receipt.request_fingerprint = Some(request_fingerprint);
        receipt.replayed = replayed;
        receipt.visible_projection = Some(visible_projection);
        receipt
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::io::Cursor;

    use loom_backend_llama::{
        CapabilitySupport, NativeEvidenceCapabilities, VerifiedCapabilitySet,
    };
    use loom_types::ModelEnvironmentId;

    #[cfg(unix)]
    mod asset_fifo_protocol;

    fn png_attachment_fixture(seed: u8) -> Vec<u8> {
        let image = image::RgbaImage::from_fn(2, 2, |x, y| {
            image::Rgba([
                seed.wrapping_add(u8::try_from(x).unwrap_or(u8::MAX)),
                seed.wrapping_add(u8::try_from(y).unwrap_or(u8::MAX)),
                seed,
                u8::MAX,
            ])
        });
        let mut encoded = Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut encoded, image::ImageFormat::Png)
            .expect("encode real PNG fixture");
        encoded.into_inner()
    }

    #[derive(Debug, Default)]
    struct RecordingCancellation {
        branches: Mutex<Vec<BranchId>>,
        signal: Mutex<Option<std::sync::mpsc::Sender<()>>>,
    }

    impl BranchCancellation for RecordingCancellation {
        fn cancel_branch(&self, branch_id: BranchId) -> bool {
            self.branches
                .lock()
                .expect("recording cancellation lock")
                .push(branch_id);
            if let Some(signal) = self.signal.lock().expect("signal lock").take() {
                let _ = signal.send(());
            }
            true
        }
    }

    #[derive(Debug)]
    struct NoopGenerationWorkerCancellation;

    impl ControlledGenerationWorkerCancellation for NoopGenerationWorkerCancellation {
        fn cancel_all(&self) {}
    }

    fn fixture_generation_worker_owner(
        cancellation: Arc<dyn ControlledGenerationWorkerCancellation>,
    ) -> GenerationWorkerOwner {
        GenerationWorkerOwner::controlled(cancellation)
    }

    fn noop_generation_worker_owner() -> GenerationWorkerOwner {
        fixture_generation_worker_owner(Arc::new(NoopGenerationWorkerCancellation))
    }

    fn start_test_generation_lifecycle(
        lifecycle: &GenerationSupervisor,
        request_id: &str,
    ) -> loom_host::GenerationOperationLease {
        let (ticket, lease) = lifecycle.reserve(request_id).expect("reserve lifecycle");
        lifecycle.queue(&lease).expect("queue lifecycle");
        lifecycle.start(&lease).expect("start lifecycle");
        ticket.detach();
        lease
    }

    fn persist_cancelled_test_generation_and_release(
        state: &PluginState,
        identity: &GenerationFamilyIdentity,
        runs: &[(GenerationRunId, BranchId)],
    ) {
        terminalize_open_runs(state, identity, runs, "cancelled while closing")
            .expect("persist terminal generation before release");
        release_family_after_terminal_persistence(
            state,
            identity,
            runs,
            GenerationTerminalClass::Cancelled,
        )
        .expect("release terminal family");
    }

    #[derive(Debug)]
    struct FlagGenerationWorkerCancellation {
        cancelled: Arc<AtomicBool>,
    }

    impl ControlledGenerationWorkerCancellation for FlagGenerationWorkerCancellation {
        fn cancel_all(&self) {
            self.cancelled.store(true, Ordering::Release);
        }
    }

    #[derive(Debug)]
    struct PanickingGenerationWorkerCancellation;

    impl ControlledGenerationWorkerCancellation for PanickingGenerationWorkerCancellation {
        fn cancel_all(&self) {
            panic!("fixture cancellation panic");
        }
    }

    fn empty_application_shutdown_proof(state: &PluginState) -> ApplicationShutdownProof {
        let desktop_workers = state
            .join_desktop_workers()
            .expect("join empty desktop runtime");
        let native_runtime = state
            .native_runtime
            .shutdown_joined()
            .expect("join empty native runtime");
        ApplicationShutdownProof::from_graceful(native_runtime, desktop_workers)
    }

    #[test]
    fn panicking_completion_setup_returns_a_terminal_ipc_failure_without_clearing_poison() {
        let session = Mutex::new(());
        let result: Result<(), IpcFailure> = complete_ipc_setup(|| {
            let _guard = session.lock().expect("fresh session");
            panic!("injected setup failure");
        });
        assert_eq!(
            result.expect_err("terminal response").code,
            "completion_setup_panicked"
        );
        assert!(session.is_poisoned());
    }

    #[test]
    fn model_load_lifetime_outlives_a_cancelled_async_command_until_worker_return() {
        let registry = Arc::new(ModelLoadRegistry::default());
        let application = Mutex::new(ApplicationPhase::Running);
        let admission = application.lock().expect("application admission");
        let command = registry.reserve(&admission).expect("model load permit");
        let worker = command.worker_guard();
        drop(admission);
        drop(command);

        assert_eq!(registry.state.lock().expect("model load state").active, 1);
        drop(worker);
        assert_eq!(registry.state.lock().expect("model load state").active, 0);
    }

    #[test]
    fn native_exit_request_quiesces_until_a_private_permit_authorizes_exit() {
        let state = PluginState::default();

        assert!(!record_application_exit_request(&state));
        assert_eq!(
            *state.application.lock().expect("application phase"),
            ApplicationPhase::Running
        );
        assert_eq!(
            ensure_application_running(&state, "new work")
                .expect_err("quiescence must close admission")
                .code,
            "application_quiescing"
        );

        let attempt = begin_application_close(&state).expect("begin close proof");
        assert_eq!(*attempt.phase, ApplicationPhase::Closing);
        let proof = empty_application_shutdown_proof(&state);
        let _permit = attempt.authorize(proof);
        assert_eq!(
            *state.application.lock().expect("application phase"),
            ApplicationPhase::ExitAuthorized
        );
        assert!(record_application_exit_request(&state));
    }

    #[test]
    fn failed_close_attempt_restores_admission_and_explicit_abort_is_idempotent() {
        let state = PluginState::default();
        {
            let _attempt = begin_application_close(&state).expect("begin close proof");
            assert_eq!(
                abort_application_close(&state)
                    .expect_err("an executing proof cannot be aborted concurrently")
                    .code,
                "application_close_in_progress"
            );
        }
        assert_eq!(
            ensure_application_running(&state, "new work")
                .expect_err("failed proof remains quiesced until explicit abort")
                .code,
            "application_quiescing"
        );
        abort_application_close(&state).expect("abort failed proof");
        ensure_application_running(&state, "new work").expect("abort restores running");

        assert!(!record_application_exit_request(&state));
        abort_application_close(&state).expect("abort quiescence");
        abort_application_close(&state).expect("abort replay");
        ensure_application_running(&state, "new work").expect("abort restores running");
    }

    #[test]
    fn pending_close_handshake_covers_an_exit_request_before_renderer_listener_installation() {
        let state = PluginState::default();
        assert!(!application_close_is_pending(&state).expect("running query"));

        assert!(!record_application_exit_request(&state));
        assert!(application_close_is_pending(&state).expect("quiescing query"));

        abort_application_close(&state).expect("abort quiescence");
        assert!(!application_close_is_pending(&state).expect("resumed query"));
    }

    #[test]
    fn final_runtime_exit_path_is_not_optional_plugin_drop_cleanup() {
        let source = include_str!("lib.rs");
        assert!(source.contains("if let RunEvent::Exit = event"));
        assert!(source.contains("quiesce_unpreventable_runtime_exit(app)"));
        assert!(source.contains("cleanup_before_exit"));
    }

    #[test]
    fn native_exit_recording_never_blocks_on_an_owned_application_admission_boundary() {
        let state = Arc::new(PluginState::default());
        let (admitted, ready) = std::sync::mpsc::channel();
        let (release, released) = std::sync::mpsc::channel();
        let worker_state = Arc::clone(&state);
        let worker = std::thread::spawn(move || {
            let admission = lock_application_admission(&worker_state, "fixture work")
                .expect("admit fixture work");
            admitted.send(()).expect("signal owned admission");
            // Release the guard even if a regression blocks the caller. The
            // assertion below checks ordering, not thread-start latency.
            let release = released.recv_timeout(Duration::from_secs(5));
            assert_eq!(*admission, ApplicationPhase::Running);
            drop(admission);
            release
        });

        ready
            .recv()
            .expect("admission is held before recording exit");
        let may_exit = record_application_exit_request(&state);
        let release_sent = release.send(());
        worker
            .join()
            .expect("join admission worker")
            .expect("exit recording must finish before admission is released");
        release_sent.expect("release admission after recording exit");
        assert!(!may_exit);
        assert_eq!(
            *state.application.lock().expect("application phase"),
            ApplicationPhase::Running
        );
        assert_eq!(
            ensure_application_running(&state, "new work")
                .expect_err("recorded close intent must stop later admission")
                .code,
            "application_quiescing"
        );
    }

    #[test]
    fn project_choice_owns_application_admission_until_its_session_reservation_is_released() {
        let state = Arc::new(PluginState::default());
        let choice = reserve_project_choice(&state).expect("reserve project choice");
        assert_eq!(
            state.session.lock().expect("session phase").phase,
            SessionPhase::Choosing
        );
        assert!(!record_application_exit_request(&state));

        let (sent, received) = std::sync::mpsc::channel();
        let closing_state = Arc::clone(&state);
        let worker = std::thread::spawn(move || {
            let attempt =
                begin_application_close(&closing_state).expect("begin close after choice");
            sent.send(*attempt.phase)
                .expect("send acquired close phase");
        });
        assert!(matches!(
            received.recv_timeout(Duration::from_millis(20)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));

        drop(choice);
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(1))
                .expect("close acquires only after choice release"),
            ApplicationPhase::Closing
        );
        worker.join().expect("join close worker");
    }

    #[test]
    fn pending_folder_picker_does_not_hold_shutdown_admission_or_open_a_store_after_quit() {
        let state = PluginState::default();
        let next = tempfile::tempdir().expect("next folder");
        let picker = reserve_folder_picker(&state).expect("reserve picker");
        assert!(
            state.application.try_lock().is_ok(),
            "dialog must not own application mutex"
        );
        assert!(
            state.prepared_project.try_lock().is_ok(),
            "dialog must not own candidate mutex"
        );
        assert!(
            reserve_folder_picker(&state).is_err(),
            "only one native picker may run"
        );
        assert!(!record_application_exit_request(&state));
        assert_eq!(
            picker
                .finish(Some(next.path().into()))
                .expect_err("quit revoked folder admission")
                .code,
            "application_quiescing"
        );
        assert!(
            !next.path().join(".loom").exists(),
            "no store was acquired after quit"
        );
        assert!(
            !state.folder_picker_open.load(Ordering::Acquire),
            "failure releases picker reservation"
        );
        let attempt = begin_application_close(&state).expect("shutdown can proceed");
        drop(attempt);
        abort_application_close(&state).expect("abort close intent");
        let picker = reserve_folder_picker(&state).expect("new picker after close abort");
        assert!(picker.finish(None).expect("quiet cancellation").is_none());
        assert!(!state.folder_picker_open.load(Ordering::Acquire));
    }

    #[test]
    #[cfg(unix)]
    fn folder_preparation_keeps_current_writing_on_cancel_same_folder_and_invalid_choice() {
        let current = tempfile::tempdir().expect("current writing folder");
        let state = PluginState::default();
        let store = initialize_project(current.path(), "Current".into()).expect("current store");
        let opened = reserve_project_choice(&state)
            .expect("reserve")
            .finish_without_document_filesystem_watcher(Ok(store))
            .expect("attach current");
        assert!(
            prepare_project_folder(&state, None)
                .expect("cancel")
                .is_none()
        );
        assert!(
            prepare_project_folder(&state, Some(current.path().into()))
                .expect("same folder")
                .is_none()
        );
        let invalid = current.path().join("Untitled.md");
        assert_eq!(
            prepare_project_folder(&state, Some(invalid))
                .expect_err("file is not a folder")
                .code,
            "not_a_directory"
        );
        let session = state.session.lock().expect("session");
        assert_eq!(session.phase, SessionPhase::Open);
        assert_eq!(
            session.active_session_id.expect("session ID").to_string(),
            opened.session_id
        );
        assert_eq!(
            session
                .store
                .as_ref()
                .expect("live store")
                .read_document(INITIAL_DOCUMENT)
                .expect("writing remains readable")
                .text,
            ""
        );
        assert!(
            state
                .prepared_project
                .lock()
                .expect("prepared slot")
                .is_none()
        );
    }

    #[test]
    fn workspace_drop_classifies_directories_without_opening_or_changing_files() {
        let root = tempfile::tempdir().unwrap();
        let folder = root.path().join("Writing");
        let file = root.path().join("Notes.md");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(&file, "Exact writing.\r\n").unwrap();
        let folder = folder.to_str().unwrap().to_owned();
        let paths = vec![
            file.to_str().unwrap().to_owned(),
            folder.clone(),
            root.path().join("missing").to_str().unwrap().to_owned(),
            folder.clone(),
            root.path().to_str().unwrap().to_owned(),
        ];
        assert_eq!(
            dropped_directories(paths).unwrap(),
            vec![folder.clone(), root.path().to_str().unwrap().to_owned()]
        );
        assert!(std::fs::read_dir(&folder).unwrap().next().is_none());
        assert_eq!(std::fs::read(&file).unwrap(), b"Exact writing.\r\n");
        assert!(dropped_directories(vec![folder.clone(); 33]).is_err());
        for invalid in [
            "relative".to_owned(),
            "/bad\0path".into(),
            format!("/{}", "x".repeat(32_768)),
        ] {
            assert!(dropped_directories(vec![folder.clone(), invalid]).is_err());
        }
        #[cfg(unix)]
        {
            let alias = root.path().join("alias");
            std::os::unix::fs::symlink(&folder, &alias).unwrap();
            let alias = alias.to_str().unwrap().to_owned();
            assert_eq!(
                dropped_directories(vec![alias.clone()]).unwrap(),
                vec![alias]
            );
        }
    }

    #[test]
    #[cfg(unix)]
    fn workspace_path_preparation_revalidates_hints_without_replacing_live_drafts() {
        let current = tempfile::tempdir().expect("current writing");
        let next = tempfile::tempdir().expect("next writing");
        let private = tempfile::tempdir().expect("private workspace grants");
        std::fs::write(next.path().join("Notes.md"), "Exact next writing.\r\n").unwrap();
        let state = PluginState::with_app_local_data_root(
            Some(private.path().to_owned()),
            true,
            BuildModelPolicy::default(),
        );
        let mut store = initialize_project(current.path(), "Current".into()).unwrap();
        let source = store.read_document(INITIAL_DOCUMENT).unwrap();
        store
            .upsert_transient_draft(
                INITIAL_DOCUMENT,
                source.revision_id,
                0,
                DocumentContent::Prose("Unsaved author text.\r\n".into()),
            )
            .unwrap();
        reserve_project_choice(&state)
            .unwrap()
            .finish_without_document_filesystem_watcher(Ok(store))
            .unwrap();
        for invalid in [
            "relative/folder".to_owned(),
            "\0".into(),
            "x".repeat(32_769),
            next.path().join("Notes.md").to_string_lossy().into_owned(),
        ] {
            assert!(prepare_project_path(&state, &invalid).is_err());
        }
        assert!(
            prepare_project_path(&state, current.path().to_str().unwrap())
                .unwrap()
                .is_none()
        );
        let id = prepare_project_path(&state, next.path().to_str().unwrap())
            .unwrap()
            .unwrap();
        let ProjectChoiceStore::New(candidate) =
            take_prepared_project(&state, id.parse().unwrap()).unwrap()
        else {
            panic!("new folder")
        };
        assert_eq!(
            candidate.read_document("Notes.md").unwrap().text,
            "Exact next writing.\r\n"
        );
        let session = state.session.lock().unwrap();
        assert_eq!(session.phase, SessionPhase::Open);
        assert_eq!(
            session
                .store
                .as_ref()
                .unwrap()
                .load_transient_draft(INITIAL_DOCUMENT)
                .unwrap()
                .unwrap()
                .text,
            "Unsaved author text.\r\n"
        );
    }

    #[test]
    #[cfg(unix)]
    fn prepared_folder_lease_survives_old_session_close_and_is_consumed_once() {
        let current = tempfile::tempdir().expect("current folder");
        let next = tempfile::tempdir().expect("next folder");
        let private = tempfile::tempdir().expect("private application data");
        std::fs::write(next.path().join("Existing.md"), "Exact writing.\r\n")
            .expect("existing manuscript");
        let state = PluginState::with_app_local_data_root(
            Some(private.path().to_owned()),
            true,
            BuildModelPolicy::default(),
        );
        let store = initialize_project(current.path(), "Current".into()).expect("current store");
        let opened = reserve_project_choice(&state)
            .expect("reserve")
            .finish_without_document_filesystem_watcher(Ok(store))
            .expect("attach current");
        let id = prepare_project_folder(&state, Some(next.path().into()))
            .expect("prepare")
            .expect("new folder")
            .parse::<CommandId>()
            .expect("preparation ID");
        assert!(
            reserve_project_choice(&state).is_err(),
            "cannot commit over live writing"
        );
        assert!(matches!(
            ProjectStore::open(next.path()),
            Err(loom_store::StoreError::ProjectAlreadyOpen(_))
        ));
        assert!(
            take_prepared_project(&state, CommandId::new()).is_err(),
            "stale token cannot take candidate"
        );
        close_project_with_wait(
            &state,
            opened.project_id,
            opened.session_id,
            CommandId::new(),
            Duration::ZERO,
        )
        .expect("close current once");
        let choice = reserve_project_choice(&state).expect("reserve after close");
        let store = take_prepared_project(&state, id).expect("take prepared store");
        let next_snapshot = choice
            .finish_without_document_filesystem_watcher(Ok(store))
            .expect("attach next");
        assert_eq!(next_snapshot.documents.len(), 1);
        assert_eq!(next_snapshot.documents[0].relative_path, "Existing.md");
        assert!(
            take_prepared_project(&state, id).is_err(),
            "one-shot preparation"
        );
        assert_eq!(
            std::fs::read(next.path().join("Existing.md")).expect("unchanged bytes"),
            b"Exact writing.\r\n"
        );
        assert!(matches!(
            ProjectStore::open(current.path()),
            Err(loom_store::StoreError::ProjectAlreadyOpen(_))
        ));
        drop(state);
        drop(ProjectStore::open(current.path()).expect("workspace lease released on shutdown"));
    }

    #[test]
    fn project_choice_unwind_clears_its_reserved_session_phase() {
        let state = PluginState::default();
        let unwind = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _choice = reserve_project_choice(&state).expect("reserve project choice");
            panic!("injected chooser unwind");
        }));
        assert!(unwind.is_err());
        assert_eq!(
            state
                .session
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .phase,
            SessionPhase::Closed
        );
    }

    #[test]
    fn generation_worker_reservation_prevents_exit_race_and_join_is_owned() {
        let application = Mutex::new(ApplicationPhase::Running);
        let admission = application.lock().expect("application admission");
        let workers = GenerationWorkerRegistry::default();
        let lifecycle = start_test_generation_lifecycle(&workers.lifecycle, "request-one");
        let reservation = workers
            .reserve("request-one", &admission)
            .expect("reserve worker");
        assert_eq!(
            workers
                .join_all()
                .expect_err("reserved worker must block teardown")
                .code,
            "generation_worker_starting"
        );
        let start = Arc::new(GenerationWorkerStartGate::default());
        let worker_start = Arc::clone(&start);
        let worker_lifecycle = workers.lifecycle.clone();
        let worker_lease = lifecycle.clone();
        reservation
            .attach(
                std::thread::spawn(move || {
                    worker_start.wait();
                    worker_lifecycle
                        .terminal_and_release(&worker_lease, GenerationTerminalClass::Completed)
                        .expect("fast terminal follows worker attachment");
                }),
                noop_generation_worker_owner(),
            )
            .map_err(|error| error.failure)
            .expect("attach worker");
        start.release();
        assert_eq!(workers.join_all().expect("join owned worker").count(), 1);
        assert_eq!(workers.join_all().expect("join replay").count(), 0);
    }

    #[test]
    fn generation_worker_panic_latches_fail_closed_teardown() {
        let application = Mutex::new(ApplicationPhase::Running);
        let admission = application.lock().expect("application admission");
        let workers = GenerationWorkerRegistry::default();
        let lifecycle = start_test_generation_lifecycle(&workers.lifecycle, "request-panic");
        workers
            .reserve("request-panic", &admission)
            .expect("reserve worker")
            .attach(
                std::thread::spawn(|| panic!("fixture desktop panic")),
                noop_generation_worker_owner(),
            )
            .map_err(|error| error.failure)
            .expect("attach worker");

        assert_eq!(
            workers
                .join_all()
                .expect_err("worker panic must fail close")
                .code,
            "generation_worker_join_failed"
        );
        workers
            .lifecycle
            .fail_and_release(&lifecycle)
            .expect("fail panicked lifecycle");
        assert_eq!(
            workers
                .reserve("request-after-panic", &admission)
                .expect_err("panic evidence remains latched")
                .code,
            "generation_worker_join_failed"
        );
    }

    #[test]
    fn download_worker_reservation_is_joined_and_bound_to_its_exact_registry() {
        let application = Mutex::new(ApplicationPhase::Running);
        let admission = application.lock().expect("application admission");
        let workers = DownloadWorkerRegistry::default();
        let other = DownloadWorkerRegistry::default();
        let command_id = CommandId::new();
        let reservation = workers
            .reserve(command_id, &admission)
            .expect("reserve download worker");
        assert_eq!(
            workers
                .join_all()
                .expect_err("reserved download must block teardown")
                .code,
            "download_worker_starting"
        );
        reservation
            .attach(std::thread::spawn(|| {}), DownloadCancellation::default())
            .map_err(|error| error.failure)
            .expect("attach download worker");
        let joined = workers.join_all().expect("join download worker");
        assert_eq!(joined.count(), 1);
        assert!(joined.belongs_to(&workers));
        assert!(!joined.belongs_to(&other));
    }

    #[test]
    fn plugin_drop_joins_every_owned_desktop_worker_before_state_destruction() {
        let state = PluginState::default();
        let generation_stopped = Arc::new(AtomicBool::new(false));
        let download_stopped = Arc::new(AtomicBool::new(false));

        let generation_signal = Arc::clone(&generation_stopped);
        let generation_lifecycle =
            start_test_generation_lifecycle(&state.generation_lifecycle, "drop-generation");
        {
            let admission =
                lock_application_admission(&state, "fixture generation").expect("admission");
            state
                .generation_workers
                .reserve("drop-generation", &admission)
                .expect("reserve generation worker")
                .attach(
                    std::thread::spawn(move || {
                        generation_signal.store(true, Ordering::Release);
                    }),
                    noop_generation_worker_owner(),
                )
                .map_err(|error| error.failure)
                .expect("attach generation worker");
        }
        state
            .generation_lifecycle
            .terminal_and_release(&generation_lifecycle, GenerationTerminalClass::Completed)
            .expect("complete drop generation lifecycle");
        let download_signal = Arc::clone(&download_stopped);
        {
            let admission =
                lock_application_admission(&state, "fixture download").expect("admission");
            state
                .download_workers
                .reserve(CommandId::new(), &admission)
                .expect("reserve download worker")
                .attach(
                    std::thread::spawn(move || {
                        download_signal.store(true, Ordering::Release);
                    }),
                    DownloadCancellation::default(),
                )
                .map_err(|error| error.failure)
                .expect("attach download worker");
        }

        drop(state);
        assert!(generation_stopped.load(Ordering::Acquire));
        assert!(download_stopped.load(Ordering::Acquire));
    }

    #[test]
    fn unpreventable_exit_retains_cancellation_and_joins_every_desktop_worker() {
        let state = PluginState::default();
        let generation_cancelled = Arc::new(AtomicBool::new(false));
        let generation_finished = Arc::new(AtomicBool::new(false));
        let panicking_cancellation_worker_finished = Arc::new(AtomicBool::new(false));
        let release_panicking_outer = Arc::new(AtomicBool::new(false));
        let download_finished = Arc::new(AtomicBool::new(false));
        let download_cancellation = DownloadCancellation::default();
        let panicking_lifecycle = start_test_generation_lifecycle(
            &state.generation_lifecycle,
            "exit-generation-panicking-cancellation",
        );
        let generation_lifecycle =
            start_test_generation_lifecycle(&state.generation_lifecycle, "exit-generation");

        {
            let admission =
                lock_application_admission(&state, "fixture workers").expect("admission");
            let finished = Arc::clone(&panicking_cancellation_worker_finished);
            let release_outer = Arc::clone(&release_panicking_outer);
            state
                .generation_workers
                .reserve("exit-generation-panicking-cancellation", &admission)
                .expect("reserve generation with panicking cancellation")
                .attach(
                    std::thread::spawn(move || {
                        while !release_outer.load(Ordering::Acquire) {
                            std::thread::yield_now();
                        }
                        finished.store(true, Ordering::Release);
                    }),
                    fixture_generation_worker_owner(Arc::new(
                        PanickingGenerationWorkerCancellation,
                    )),
                )
                .map_err(|error| error.failure)
                .expect("attach generation with panicking cancellation");

            let finished = Arc::clone(&generation_finished);
            state
                .generation_workers
                .reserve("exit-generation", &admission)
                .expect("reserve generation")
                .attach(
                    std::thread::spawn(move || {
                        finished.store(true, Ordering::Release);
                    }),
                    GenerationWorkerOwner::controlled(Arc::new(FlagGenerationWorkerCancellation {
                        cancelled: Arc::clone(&generation_cancelled),
                    })),
                )
                .map_err(|error| error.failure)
                .expect("attach generation");

            let wait_cancelled = download_cancellation.clone();
            let finished = Arc::clone(&download_finished);
            state
                .download_workers
                .reserve(CommandId::new(), &admission)
                .expect("reserve download")
                .attach(
                    std::thread::spawn(move || {
                        while !wait_cancelled.is_cancelled() {
                            std::thread::yield_now();
                        }
                        finished.store(true, Ordering::Release);
                    }),
                    download_cancellation,
                )
                .map_err(|error| error.failure)
                .expect("attach download");
        }

        state
            .generation_lifecycle
            .fail_and_release(&panicking_lifecycle)
            .expect("fail panicking cancellation lifecycle");
        state
            .generation_lifecycle
            .fail_and_release(&generation_lifecycle)
            .expect("fail exit generation lifecycle");

        release_panicking_outer.store(true, Ordering::Release);
        let joined = state.join_desktop_workers_for_exit();
        assert_eq!(joined.joined_worker_count(), 3);
        assert!(generation_cancelled.load(Ordering::Acquire));
        assert!(generation_finished.load(Ordering::Acquire));
        assert!(panicking_cancellation_worker_finished.load(Ordering::Acquire));
        assert!(download_finished.load(Ordering::Acquire));
    }

    fn test_policy_expectation(expected_bytes: &[u8]) -> PolicyWriterExpectation {
        PolicyWriterExpectation {
            profile_id: "test-writer".to_owned(),
            rank: 0,
            role: ModelRole::Writer,
            prompt_mode: PromptMode::Completion,
            model_sha256: BlobId::digest(expected_bytes),
            model_file_bytes: u64::try_from(expected_bytes.len()).expect("fixture byte length"),
            projector_name: None,
            projector_sha256: None,
            projector_file_bytes: None,
            maximum_context_tokens: None,
        }
    }

    fn test_capabilities() -> VerifiedCapabilitySet {
        VerifiedCapabilitySet {
            chat: CapabilitySupport::Unsupported,
            completion_text: CapabilitySupport::Supported,
            completion_token_ids: CapabilitySupport::Supported,
            fill_in_middle_contract_id: None,
            generated_token_ids: CapabilitySupport::Supported,
            token_observations: CapabilitySupport::Unsupported,
            probability_stages: Vec::new(),
            log_probability_stages: Vec::new(),
            max_cases: 4,
            ordered_outputs: CapabilitySupport::Supported,
            per_case_sampling: CapabilitySupport::Supported,
            per_case_cancellation: CapabilitySupport::Supported,
            sequence_snapshot: CapabilitySupport::Unsupported,
            sequence_restore: CapabilitySupport::Unsupported,
            per_case_restore: CapabilitySupport::Unsupported,
            token_exact_shared_prefix: CapabilitySupport::Unsupported,
            evidence: NativeEvidenceCapabilities::default(),
            media: Vec::new(),
        }
    }

    fn test_descriptor(
        path: &Path,
        expectation: &PolicyWriterExpectation,
        stable_model_id: &str,
    ) -> VerifiedModelDescriptor {
        VerifiedModelDescriptor {
            model_environment_id: ModelEnvironmentId::digest(stable_model_id.as_bytes()),
            stable_model_id: stable_model_id.to_owned(),
            local_model_id: stable_model_id.to_owned(),
            model_path: path.to_path_buf(),
            display_name: stable_model_id.to_owned(),
            architecture: Some("test".to_owned()),
            parameter_count: None,
            model_file_bytes: expectation.model_file_bytes,
            model_sha256: expectation.model_sha256.to_string(),
            tokenizer_sha256: BlobId::digest(b"test-tokenizer").to_string(),
            chat_template_sha256: BlobId::digest(b"no-chat-template").to_string(),
            projector_sha256: None,
            binding_version: "test-binding".to_owned(),
            build_id: "test-build".to_owned(),
            backend: "test-backend".to_owned(),
            context_tokens: 4_096,
            batch_tokens: 512,
            max_parallel_cases: 4,
            rope_config_sha256: BlobId::digest(b"test-rope").to_string(),
            kv_layout_sha256: BlobId::digest(b"test-kv").to_string(),
            capabilities: test_capabilities(),
        }
    }

    pub(super) fn test_loaded_model(path: &Path, stable_model_id: &str) -> LoadedModel {
        let expectation = test_policy_expectation(stable_model_id.as_bytes());
        LoadedModel {
            selected_path: path.to_path_buf(),
            profile: LocalModelProfile::for_gguf(path),
            descriptor: test_descriptor(path, &expectation, stable_model_id),
        }
    }

    fn test_policy_loaded_model(policy: &BuildModelPolicy, path: &Path) -> LoadedModel {
        let writer = policy.writers().first().expect("writer policy");
        let expectation =
            policy_writer_expectation(policy, writer.profile_id()).expect("known writer policy");
        LoadedModel {
            selected_path: path.to_path_buf(),
            profile: LocalModelProfile::for_gguf(path),
            descriptor: test_descriptor(path, &expectation, "policy-writer"),
        }
    }

    fn test_automatic_model_authority() -> AuthorizedWeaveModel {
        let policy = BuildModelPolicy::writer_gemma4_base_v2();
        AuthorizedWeaveModel::bind(
            ValidatedWeavePolicy::AutomaticV2,
            test_policy_loaded_model(&policy, Path::new("/tmp/policy-writer.gguf")),
            &policy,
        )
        .expect("exact policy writer authority")
    }

    fn assert_loaded_model_id(state: &PluginState, expected: &str) {
        let registry = state.model.lock().expect("model registry");
        let ModelRegistry::Loaded(loaded) = &*registry else {
            panic!("expected the previous model to remain loaded");
        };
        assert_eq!(loaded.descriptor.stable_model_id, expected);
    }

    #[test]
    fn loaded_registry_latches_unknown_residency_when_native_slot_access_is_absent() {
        let state = PluginState::default();
        *state.model.lock().expect("model registry") = ModelRegistry::Loaded(Box::new(
            test_loaded_model(Path::new("/tmp/not-resident.gguf"), "not-resident"),
        ));

        let error = unload_registered_model(&state)
            .expect_err("loaded authority requires a proved native slot release");

        assert_eq!(error.code, "model_residency_unknown");
        assert!(matches!(
            &*state.model.lock().expect("model registry"),
            ModelRegistry::ResidencyUnknown { .. }
        ));
        assert_eq!(
            unload_registered_model(&state)
                .expect_err("unknown residency must remain fail closed")
                .code,
            "model_residency_unknown"
        );
    }

    #[test]
    fn unknown_native_residency_blocks_inference_and_application_teardown() {
        let state = PluginState::default();
        *state.model.lock().expect("model registry") = ModelRegistry::ResidencyUnknown {
            reason: "fixture cleanup failure".to_owned(),
        };

        assert_eq!(
            loaded_model_for_state(&state)
                .expect_err("unknown residency cannot mint generation authority")
                .code,
            "model_residency_unknown"
        );
        assert_eq!(
            unload_registered_model(&state)
                .expect_err("unknown residency cannot mint exit authority")
                .code,
            "model_residency_unknown"
        );
    }

    #[test]
    fn same_size_wrong_policy_digest_never_reaches_native_inspection() {
        let temporary = tempfile::tempdir().expect("temporary model directory");
        let path = temporary.path().join("writer.gguf");
        let expected = b"correct identity";
        let wrong = b"incorrect idents";
        assert_eq!(expected.len(), wrong.len());
        std::fs::write(&path, wrong).expect("write same-size wrong model");
        let canonical = path.canonicalize().expect("canonical model path");
        let expectation = test_policy_expectation(expected);
        let inspected = Cell::new(false);

        let error = inspect_preverified_policy_file(&canonical, &expectation, || {
            inspected.set(true);
            Ok(())
        })
        .expect_err("wrong digest must fail before native inspection");

        assert_eq!(error.failure.code, "policy_model_digest_mismatch");
        assert!(!error.native_inspection_started);
        assert!(!inspected.get());
    }

    #[test]
    fn unknown_policy_profile_is_rejected_without_path_resolution() {
        let error = policy_writer_expectation(&BuildModelPolicy::none_v1(), "not-present")
            .expect_err("unknown profile must fail closed");
        assert_eq!(error.code, "unknown_policy_model_profile");
    }

    #[test]
    fn strict_policy_candidate_can_reopen_an_exact_path_after_restart() {
        let temporary = tempfile::tempdir().expect("temporary model directory");
        let path = temporary.path().join("remembered-writer.gguf");
        std::fs::write(&path, b"GGUFremembered-writer-fixture").expect("write GGUF fixture");
        let canonical = path.canonicalize().expect("canonical fixture path");

        let reopened = discover_strict_policy_candidate(&canonical)
            .expect("strict policy path is independently rediscovered");
        assert_eq!(reopened.resolved_path, canonical);
        assert!(matches!(reopened.header, GgufHeaderStatus::Verified));
    }

    #[cfg(unix)]
    #[test]
    fn strict_policy_candidate_preserves_hugging_face_snapshot_alias() {
        let temporary = tempfile::tempdir().expect("temporary model directory");
        let blobs = temporary.path().join("blobs");
        let snapshot = temporary.path().join("snapshots/revision");
        std::fs::create_dir_all(&blobs).expect("create blobs directory");
        std::fs::create_dir_all(&snapshot).expect("create snapshot directory");
        let blob = blobs.join("extensionless-model-digest");
        std::fs::write(&blob, b"GGUFsnapshot-symlink-fixture").expect("write model blob");
        let alias = snapshot.join("writer.gguf");
        std::os::unix::fs::symlink(&blob, &alias).expect("create snapshot symlink");

        let reopened = discover_strict_policy_candidate(&alias)
            .expect("strict policy discovery accepts the named snapshot alias");

        assert_eq!(reopened.selected_path, alias);
        assert_eq!(
            reopened.resolved_path,
            blob.canonicalize().expect("canonical blob")
        );
    }

    #[test]
    fn catalog_projector_is_resolved_beside_selected_alias_not_canonical_blob() {
        let selected = Path::new("/cache/snapshots/revision/writer.gguf");
        let canonical = Path::new("/cache/blobs/model-digest");

        let projector = sibling_catalog_artifact_path(selected, "mmproj-writer-f16.gguf")
            .expect("selected model has a parent");

        assert_eq!(
            projector,
            Path::new("/cache/snapshots/revision/mmproj-writer-f16.gguf")
        );
        assert_ne!(projector.parent(), canonical.parent());
    }

    #[test]
    fn loaded_model_summary_preserves_selected_alias_and_canonical_execution_path() {
        let selected = Path::new("/cache/snapshots/revision/writer.gguf");
        let canonical = Path::new("/cache/blobs/model-digest");
        let mut loaded = test_loaded_model(canonical, "alias-preserved");
        loaded.selected_path = selected.to_path_buf();

        let summary = model_summary(&loaded, true, &BuildModelPolicy::none_v1());

        assert_eq!(summary.model_path, selected.to_string_lossy());
        assert_eq!(loaded.profile.model_path, canonical);
    }

    #[test]
    fn read_only_build_policy_identity_preserves_versioned_activation_and_digest() {
        let v1 = BuildModelPolicy::writer_gemma4_base_v1().identity();
        let v2 = BuildModelPolicy::writer_gemma4_base_v2().identity();

        assert_eq!(
            v1.name(),
            loom_types::BuildModelPolicyName::WriterGemma4BaseV1
        );
        assert_eq!(
            v1.activation(),
            loom_types::SuggestionActivation::ProjectOptIn
        );
        assert_eq!(
            v1.canonical_sha256().to_string(),
            "c0492fb2285ad0922f89ab7288d63ef68fd17f5133f00ea4276622a15c2dc4e6"
        );
        assert_eq!(
            v2.name(),
            loom_types::BuildModelPolicyName::WriterGemma4BaseV2
        );
        assert_eq!(
            v2.activation(),
            loom_types::SuggestionActivation::QuietDefault
        );
        assert_eq!(
            v2.canonical_sha256().to_string(),
            "2d402d213b60ba65c4d018907e9eba67ccfbc1e97081cc0505f9713ae2dd89d2"
        );
    }

    #[test]
    fn explicitly_loaded_generic_text_model_mints_non_policy_automatic_authority() {
        let writer_policy = BuildModelPolicy::writer_gemma4_base_v2();
        let arbitrary = test_loaded_model(
            Path::new("/tmp/arbitrary-completion-model.gguf"),
            "arbitrary-completion-model",
        );
        let authorized = AuthorizedWeaveModel::bind(
            ValidatedWeavePolicy::AutomaticV2,
            arbitrary,
            &writer_policy,
        )
        .expect("native-verified text completion model");

        assert_eq!(authorized.automatic_binding(), None);
        assert_eq!(
            authorized.loaded().descriptor.stable_model_id,
            "arbitrary-completion-model"
        );
    }

    #[test]
    fn generic_text_model_never_acquires_quiet_policy_identity() {
        let policy = BuildModelPolicy::writer_gemma4_base_v2();
        let mut generic = test_loaded_model(Path::new("/tmp/generic.gguf"), "generic");
        generic.descriptor.model_file_bytes = policy
            .writers()
            .first()
            .expect("policy writer")
            .model_file_bytes();
        let summary = model_summary(&generic, true, &policy);

        assert!(summary.policy_candidate.is_none());
        assert!(summary.policy_verified.is_none());
        assert!(summary.tested_profile.is_none());
        assert!(
            policy
                .matching_writer(
                    &generic.descriptor.model_sha256,
                    generic.descriptor.model_file_bytes,
                )
                .is_none(),
            "a size-only discovery hint must never become quiet-load identity"
        );
    }

    #[test]
    fn generic_automatic_authority_rejects_projector_and_media_models() {
        let policy = BuildModelPolicy::writer_gemma4_base_v2();
        let mut projector =
            test_loaded_model(Path::new("/tmp/projector.gguf"), "projector-adapter");
        projector.profile.projector_path = Some(PathBuf::from("/tmp/adapter.mmproj"));
        projector.descriptor.projector_sha256 = Some(BlobId::digest(b"projector").to_string());
        assert_eq!(
            AuthorizedWeaveModel::bind(ValidatedWeavePolicy::AutomaticV2, projector, &policy)
                .expect_err("projector model")
                .code,
            "automatic_writer_media_unsupported"
        );

        let mut vision = test_loaded_model(Path::new("/tmp/vision.gguf"), "vision-model");
        vision
            .descriptor
            .capabilities
            .media
            .push(loom_backend_llama::VerifiedMediaCapability {
                kind: loom_backend_llama::VerifiedMediaKind::Image,
                projector_required: true,
                accepted_mime_types: Some(vec!["image/png".to_owned()]),
                max_objects_per_request: Some(1),
                max_bytes_per_object: Some(1024),
                max_total_bytes_per_request: Some(1024),
            });
        assert_eq!(
            AuthorizedWeaveModel::bind(ValidatedWeavePolicy::AutomaticV2, vision, &policy)
                .expect_err("media-capable model")
                .code,
            "automatic_writer_media_unsupported"
        );
    }

    #[test]
    fn generic_automatic_authority_accepts_only_a_complete_multimodal_contract() {
        let policy = BuildModelPolicy::writer_gemma4_base_v2();
        let mut multimodal =
            test_loaded_model(Path::new("/tmp/multimodal.gguf"), "multimodal-writer");
        multimodal.profile.projector_path = Some(PathBuf::from("/tmp/adapter.mmproj"));
        multimodal.descriptor.projector_sha256 = Some(BlobId::digest(b"projector").to_string());
        multimodal.descriptor.capabilities.chat = CapabilitySupport::Supported;
        for kind in [
            loom_backend_llama::VerifiedMediaKind::Image,
            loom_backend_llama::VerifiedMediaKind::Audio,
        ] {
            multimodal.descriptor.capabilities.media.push(
                loom_backend_llama::VerifiedMediaCapability {
                    kind,
                    projector_required: true,
                    accepted_mime_types: None,
                    max_objects_per_request: None,
                    max_bytes_per_object: None,
                    max_total_bytes_per_request: None,
                },
            );
        }
        let authorized =
            AuthorizedWeaveModel::bind(ValidatedWeavePolicy::AutomaticV2, multimodal, &policy)
                .expect("complete multimodal writer contract");
        assert_eq!(authorized.automatic_binding(), None);
    }

    #[test]
    fn prompt_packing_uses_the_context_that_native_actually_made_resident() {
        let mut loaded = test_loaded_model(Path::new("/tmp/context.gguf"), "context-model");
        loaded.profile.context_tokens = 262_144;
        loaded.descriptor.context_tokens = 32_768;

        assert_eq!(resident_context_tokens(&loaded), 32_768);
    }

    #[test]
    fn resident_projector_limits_are_enforced_before_native_submission() {
        let mut loaded = test_loaded_model(Path::new("/tmp/media.gguf"), "media-model");
        loaded
            .descriptor
            .capabilities
            .media
            .push(loom_backend_llama::VerifiedMediaCapability {
                kind: loom_backend_llama::VerifiedMediaKind::Image,
                projector_required: true,
                accepted_mime_types: Some(vec!["image/png".to_owned()]),
                max_objects_per_request: Some(1),
                max_bytes_per_object: Some(4),
                max_total_bytes_per_request: Some(4),
            });
        let image = llama_native_types::MediaInput {
            id: "image:one".to_owned(),
            kind: llama_native_types::MediaKind::Image,
            mime: "image/png".to_owned(),
            sha256: BlobId::digest(b"png!").to_string(),
            bytes: b"png!".to_vec(),
        };

        validate_media_against_resident_model(std::slice::from_ref(&image), &loaded.descriptor)
            .expect("one exact in-contract image");

        let error = validate_media_against_resident_model(
            &[image.clone(), image.clone()],
            &loaded.descriptor,
        )
        .expect_err("object limit must be enforced");
        assert_eq!(error.code, "attachment_model_limit_exceeded");

        let mut wrong_mime = image.clone();
        wrong_mime.mime = "image/jpeg".to_owned();
        let error = validate_media_against_resident_model(&[wrong_mime], &loaded.descriptor)
            .expect_err("MIME allow-list must be enforced");
        assert_eq!(error.code, "attachment_model_capability_mismatch");

        let mut oversized = image;
        oversized.bytes.push(0);
        let error = validate_media_against_resident_model(&[oversized], &loaded.descriptor)
            .expect_err("per-object byte limit must be enforced");
        assert_eq!(error.code, "attachment_model_limit_exceeded");
    }

    #[test]
    fn unsupported_document_media_is_omitted_without_hiding_supported_media() {
        let mut loaded = test_loaded_model(Path::new("/tmp/media.gguf"), "media-model");
        loaded
            .descriptor
            .capabilities
            .media
            .push(loom_backend_llama::VerifiedMediaCapability {
                kind: loom_backend_llama::VerifiedMediaKind::Image,
                projector_required: true,
                accepted_mime_types: Some(vec!["image/png".to_owned()]),
                max_objects_per_request: Some(1),
                max_bytes_per_object: Some(4),
                max_total_bytes_per_request: Some(4),
            });
        let image = llama_native_types::MediaInput {
            id: "image:one".to_owned(),
            kind: llama_native_types::MediaKind::Image,
            mime: "image/png".to_owned(),
            sha256: BlobId::digest(b"png!").to_string(),
            bytes: b"png!".to_vec(),
        };
        let audio = llama_native_types::MediaInput {
            id: "audio:one".to_owned(),
            kind: llama_native_types::MediaKind::Audio,
            mime: "audio/wav".to_owned(),
            sha256: BlobId::digest(b"wave").to_string(),
            bytes: b"wave".to_vec(),
        };

        let selected =
            select_media_for_resident_model(vec![image.clone(), audio.clone()], &loaded.descriptor)
                .expect("unsupported modalities should not abort text generation");

        assert_eq!(selected.accepted, vec![image]);
        assert_eq!(selected.omitted.len(), 1);
        assert_eq!(selected.omitted[0].id, audio.id);
        assert_eq!(selected.omitted[0].sha256, audio.sha256);
        assert_eq!(selected.omitted[0].reason, "unsupported_modality");
    }

    #[test]
    fn automatic_writer_authority_requires_raw_completion_and_generated_tokens() {
        let policy = BuildModelPolicy::writer_gemma4_base_v2();
        let mut without_completion =
            test_policy_loaded_model(&policy, Path::new("/tmp/incapable-policy-writer.gguf"));
        without_completion.descriptor.capabilities.completion_text = CapabilitySupport::Unsupported;
        let completion_error = AuthorizedWeaveModel::bind(
            ValidatedWeavePolicy::AutomaticV2,
            without_completion,
            &policy,
        )
        .expect_err("automatic writer must prove raw completion support");
        assert_eq!(completion_error.code, "policy_model_capability_mismatch");

        let mut without_tokens =
            test_policy_loaded_model(&policy, Path::new("/tmp/incapable-policy-writer.gguf"));
        without_tokens.descriptor.capabilities.generated_token_ids = CapabilitySupport::Unsupported;

        let token_error =
            AuthorizedWeaveModel::bind(ValidatedWeavePolicy::AutomaticV2, without_tokens, &policy)
                .expect_err("automatic writer capability proof must fail closed");

        assert_eq!(token_error.code, "policy_model_capability_mismatch");
    }

    #[test]
    fn exact_policy_writer_mints_typed_automatic_authority() {
        let policy = BuildModelPolicy::writer_gemma4_base_v2();
        let authorized = AuthorizedWeaveModel::bind(
            ValidatedWeavePolicy::AutomaticV2,
            test_policy_loaded_model(&policy, Path::new("/tmp/policy-writer.gguf")),
            &policy,
        )
        .expect("exact writer must be admitted");

        assert_eq!(
            authorized.automatic_binding(),
            Some((
                BuildWriterProfileId::Gemma4E2bBaseQ8LoomV1,
                0,
                policy.identity(),
            ))
        );
    }

    #[test]
    fn manual_weave_authority_remains_independent_of_build_writer_policy() {
        let authorized = AuthorizedWeaveModel::bind(
            ValidatedWeavePolicy::ManualV2 {
                branch_count: 1,
                max_tokens: 32,
                temperature: 0.8,
            },
            test_loaded_model(
                Path::new("/tmp/arbitrary-manual-model.gguf"),
                "arbitrary-manual-model",
            ),
            &BuildModelPolicy::none_v1(),
        )
        .expect("manual requests may use an explicitly loaded model");

        assert_eq!(authorized.automatic_binding(), None);
    }

    #[test]
    fn rejected_automatic_writers_leave_budget_ledger_untouched() {
        let authority = AutomaticBudgetAuthority::default();
        let writer_policy = BuildModelPolicy::writer_gemma4_base_v2();
        let mut incapable =
            test_loaded_model(Path::new("/tmp/incapable.gguf"), "incapable-generic");
        incapable.descriptor.capabilities.completion_text = CapabilitySupport::Unsupported;
        let capability_rejection = AuthorizedWeaveModel::bind(
            ValidatedWeavePolicy::AutomaticV2,
            incapable,
            &writer_policy,
        );
        assert_eq!(
            capability_rejection
                .expect_err("incapable model cannot mint the opaque request authority")
                .code,
            "automatic_writer_capability_mismatch"
        );

        let mut media = test_loaded_model(Path::new("/tmp/media.gguf"), "media-generic");
        media.descriptor.projector_sha256 = Some(BlobId::digest(b"projector").to_string());
        let media_rejection =
            AuthorizedWeaveModel::bind(ValidatedWeavePolicy::AutomaticV2, media, &writer_policy);
        assert_eq!(
            media_rejection
                .expect_err("media model cannot mint the opaque request authority")
                .code,
            "automatic_writer_media_unsupported"
        );

        let ledger = authority.ledger.lock().expect("automatic budget ledger");
        assert_eq!(ledger.active_session, None);
        assert!(ledger.families_by_scope.is_empty());
    }

    #[test]
    fn policy_candidate_and_exact_match_preserve_source_order_rank() {
        let policy = BuildModelPolicy::writer_gemma4_base_v1();
        let writer = policy.writers().first().expect("writer policy");
        let expected =
            policy_writer_expectation(&policy, writer.profile_id()).expect("known writer profile");
        let candidate = policy_candidate_summary(&policy, writer.model_file_bytes())
            .expect("unique size candidate");

        assert_eq!(expected.rank, 0);
        assert_eq!(candidate.rank, expected.rank);
        assert_eq!(candidate.profile_id, expected.profile_id);
        assert_eq!(
            expected.maximum_context_tokens,
            Some(AUTOMATIC_WRITER_MAXIMUM_CONTEXT_TOKENS),
            "automatic ghost text must never request the model's full 262K window"
        );
    }

    #[test]
    fn catalog_candidate_requires_the_embedded_digest_before_admission() {
        let expectation = catalog_writer_expectation("google.gemma-4-12b-it-qat-q4_0")
            .expect("embedded catalog identity");
        assert_eq!(expectation.profile_id, "google.gemma-4-12b-it-qat-q4_0");
        assert_eq!(expectation.model_file_bytes, 6_975_879_296);
        assert_eq!(
            expectation.model_sha256.to_string(),
            "93567e57a8fe10b23569b9d9ec38cd005deedf71e29477c421a4b83f418a538b"
        );
        assert_eq!(
            catalog_writer_expectation("unknown.catalog-model")
                .expect_err("unknown catalog identity must fail before path admission")
                .code,
            "unknown_catalog_model"
        );

        let path = Path::new("/tmp/catalog-writer.gguf");
        let mut substituted = test_descriptor(path, &expectation, "substituted-catalog-model");
        substituted.model_sha256 = BlobId::digest(b"same-size-substitution").to_string();
        let error = validate_policy_model_descriptor(&substituted, path, &expectation)
            .expect_err("catalog admission must reject a substituted digest");
        assert_eq!(error.code, "policy_model_native_identity_mismatch");
    }

    #[test]
    fn impossible_memory_plan_preserves_previous_model_before_loading_transition() {
        let fixture = tempfile::tempdir().expect("isolated model library");
        let library = fixture.path().join("models");
        std::fs::create_dir(&library).expect("isolated library");
        let candidate = library.join("unloaded-fixture.gguf");
        let mut file = std::fs::File::create(&candidate).expect("sparse planning fixture");
        std::io::Write::write_all(&mut file, b"GGUF").expect("magic-only discovery fixture");
        file.set_len(128 * 1024 * 1024 * 1024)
            .expect("sparse declared length");
        drop(file);
        let state = PluginState::with_app_local_data_root(
            Some(fixture.path().to_path_buf()),
            true,
            BuildModelPolicy::default(),
        );
        *state.model.lock().expect("model registry") = ModelRegistry::Loaded(Box::new(
            test_loaded_model(&library.join("previous.gguf"), "previous-model"),
        ));
        let result = prepare_model_load(candidate.to_str().expect("fixture path"), &state);
        match &result {
            Ok(ModelLoadPlan::Inspect { profile, .. }) => {
                println!("admitted_unaffordable_context={}", profile.context_tokens);
            }
            Ok(ModelLoadPlan::Ready(_)) => println!("unexpected_ready_result"),
            Err(error) => println!("admission_error={}", error.code),
        }
        println!(
            "registry_loading={}",
            matches!(
                &*state.model.lock().expect("model registry"),
                ModelRegistry::Loading { .. }
            )
        );
        assert!(
            matches!(result, Err(ref error) if error.code == "model_memory_plan_refused"),
            "unaffordable planning must fail before loading admission"
        );
        assert_loaded_model_id(&state, "previous-model");
    }

    #[test]
    fn pre_native_policy_failure_restores_the_previous_model() {
        let state = PluginState::default();
        let staged_path = PathBuf::from("/tmp/new-writer.gguf");
        let staged_profile = LocalModelProfile::for_gguf(&staged_path);
        let previous = test_loaded_model(Path::new("/tmp/previous.gguf"), "previous-model");
        *state.model.lock().expect("model registry") = ModelRegistry::Loading {
            path: staged_path.clone(),
            previous: Some(Box::new(previous)),
        };

        let error = resolve_policy_model_inspection(
            &state,
            &staged_path,
            &staged_profile,
            Err(PolicyInspectionFailure {
                failure: IpcFailure::new("policy_model_digest_mismatch", "wrong digest", false),
                native_inspection_started: false,
            }),
        )
        .expect_err("failed verification must not replace the previous model");

        assert_eq!(error.code, "policy_model_digest_mismatch");
        assert_loaded_model_id(&state, "previous-model");
    }

    #[test]
    fn failed_native_inspection_that_never_acquired_restores_previous_model() {
        let state = PluginState::default();
        let staged_path = PathBuf::from("/tmp/incapable-writer.gguf");
        let staged_profile = LocalModelProfile::for_gguf(&staged_path);
        let expectation = test_policy_expectation(b"incapable-writer");
        let mut descriptor = test_descriptor(&staged_path, &expectation, "staged-model");
        descriptor.capabilities.generated_token_ids = CapabilitySupport::Unsupported;
        let validation = validate_policy_model_descriptor(&descriptor, &staged_path, &expectation)
            .expect_err("policy capabilities must be proven");
        assert_eq!(validation.code, "policy_model_capability_mismatch");

        let previous = test_loaded_model(Path::new("/tmp/previous.gguf"), "previous-model");
        *state.model.lock().expect("model registry") = ModelRegistry::Loading {
            path: staged_path.clone(),
            previous: Some(Box::new(previous)),
        };
        let error = resolve_policy_model_inspection(
            &state,
            &staged_path,
            &staged_profile,
            Err(PolicyInspectionFailure {
                failure: validation,
                native_inspection_started: true,
            }),
        )
        .expect_err("capability failure must not commit the staged model");

        assert_eq!(error.code, "policy_model_capability_mismatch");
        assert_loaded_model_id(&state, "previous-model");
    }

    #[test]
    fn failed_native_inspection_that_never_acquired_restores_empty_registry() {
        let state = PluginState::default();
        let staged_path = PathBuf::from("/tmp/rejected-writer.gguf");
        let staged_profile = LocalModelProfile::for_gguf(&staged_path);
        *state.model.lock().expect("model registry") = ModelRegistry::Loading {
            path: staged_path.clone(),
            previous: None,
        };

        let error = resolve_policy_model_inspection(
            &state,
            &staged_path,
            &staged_profile,
            Err(PolicyInspectionFailure {
                failure: IpcFailure::new(
                    "native_model_rejected",
                    "native inspection rejected the model before acquisition",
                    false,
                ),
                native_inspection_started: true,
            }),
        )
        .expect_err("the original inspection failure must be retained");

        assert_eq!(error.code, "native_model_rejected");
        assert!(matches!(
            &*state.model.lock().expect("model registry"),
            ModelRegistry::Empty
        ));
    }

    #[test]
    fn changed_registry_and_absent_staged_release_latches_unknown_residency() {
        let state = PluginState::default();
        *state.model.lock().expect("model registry") = ModelRegistry::Loaded(Box::new(
            test_loaded_model(Path::new("/tmp/other.gguf"), "other-model"),
        ));
        let staged_path = PathBuf::from("/tmp/staged.gguf");
        let staged_profile = LocalModelProfile::for_gguf(&staged_path);

        let error = release_staged_model(&state, &staged_path, &staged_profile)
            .expect_err("an absent staged slot cannot prove cleanup after authority changed");

        assert_eq!(error.code, "model_residency_unknown");
        assert!(matches!(
            &*state.model.lock().expect("model registry"),
            ModelRegistry::ResidencyUnknown { .. }
        ));
    }

    #[test]
    fn loaded_identity_mismatch_has_no_unverified_size_hint() {
        let policy = BuildModelPolicy::writer_gemma4_base_v1();
        let writer = policy.writers().first().expect("writer policy");
        let path = Path::new("/tmp/same-size-wrong-identity.gguf");
        let mut mismatch = test_loaded_model(path, "same-size-wrong-identity");
        mismatch.descriptor.model_file_bytes = writer.model_file_bytes();
        let summary = model_summary(&mismatch, true, &policy);

        assert!(summary.policy_candidate.is_none());
        assert!(summary.policy_verified.is_none());
        assert!(summary.tested_profile.is_none());
    }

    fn start_persisted_test_generation(
        store: &mut ProjectStore,
    ) -> (GenerationRunId, BranchId, DocumentId) {
        let initial = store
            .read_document(INITIAL_DOCUMENT)
            .expect("read initial manuscript");
        store
            .save_document_if_source(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("Once ".to_owned()),
                "establish generation prefix",
                initial.revision_id,
                initial.blob_id,
            )
            .expect("save generation prefix");
        let loaded = store
            .read_document(INITIAL_DOCUMENT)
            .expect("read generation prefix");
        let environment = ModelEnvironment {
            environment_id: loom_types::ModelEnvironmentId::digest(b"test-close-environment"),
            model_identifier: "test-close-model".to_owned(),
            model_fingerprint: Some(BlobId::digest(b"test-close-model")),
            tokenizer_fingerprint: Some(BlobId::digest(b"test-close-tokenizer")),
            backend_identifier: "test-close-backend".to_owned(),
            capabilities: serde_json::json!({"completion": true}),
        };
        let environment_artifact = store
            .record_model_environment(&environment)
            .expect("record test environment")
            .artifact_id;
        let prompt_blob = store
            .store_provenance_blob(loaded.text.as_bytes())
            .expect("store test prompt");
        let prompt_artifact = store
            .record_prompt_recipe(&PromptRecipe {
                mode: PromptMode::Completion,
                exact_prompt_blob_id: prompt_blob,
                exact_prompt_token_ids: None,
                ordered_input_artifact_ids: vec![loaded.artifact_id],
                prompt_token_count: None,
            })
            .expect("record test prompt recipe")
            .artifact_id;
        let context_artifact = store
            .record_context_recipe(&ContextRecipe {
                source_revision_id: loaded.revision_id,
                ordered_source_artifact_ids: Vec::new(),
                token_budget: 128,
                retrieval_evidence_blob_id: None,
            })
            .expect("record test context")
            .artifact_id;
        let policy_artifact = store
            .record_authority_policy(&AuthorityPolicy {
                policy_version: 1,
                writer_environment_artifact_ids: vec![environment_artifact],
                critic_environment_artifact_ids: Vec::new(),
            })
            .expect("record test authority")
            .artifact_id;
        let run_id = GenerationRunId::new();
        let branch_id = BranchId::new();
        let cursor = u64::try_from(loaded.text.len()).expect("test prefix length");
        store
            .start_generation(GenerationStart {
                run_id,
                branch_id,
                document_id: loaded.document_id,
                source_revision_id: loaded.revision_id,
                target_range: ByteRange::new(cursor, cursor).expect("test target range"),
                model_environment_artifact_id: environment_artifact,
                prompt_recipe_artifact_id: prompt_artifact,
                context_recipe_artifact_id: context_artifact,
                authority_policy_artifact_id: policy_artifact,
                seed: 7,
                sampling: serde_json::json!({"temperature": 0.8}),
            })
            .expect("persist queued generation");
        (run_id, branch_id, loaded.document_id)
    }

    struct ReconciliationFixture {
        _temporary: tempfile::TempDir,
        store: ProjectStore,
        base: LoadedDocument,
        project_id: String,
        session_id: String,
    }

    impl ReconciliationFixture {
        fn new(base_text: &str) -> Self {
            let temporary = tempfile::tempdir().expect("temporary project parent");
            let root = temporary.path().join("Reconciliation Novel");
            let mut store =
                initialize_project(&root, "Reconciliation Novel".to_owned()).expect("initialize");
            let initial = store
                .read_document(INITIAL_DOCUMENT)
                .expect("read initial document");
            if !base_text.is_empty() {
                store
                    .save_document_if_source(
                        INITIAL_DOCUMENT,
                        DocumentContent::Prose(base_text.to_owned()),
                        "establish reconciliation base",
                        initial.revision_id,
                        initial.blob_id,
                    )
                    .expect("save reconciliation base");
            }
            let base = store
                .read_document(INITIAL_DOCUMENT)
                .expect("read reconciliation base");
            let project_id = store.manifest().project_id.to_string();
            Self {
                _temporary: temporary,
                store,
                base,
                project_id,
                session_id: CommandId::new().to_string(),
            }
        }

        fn set_external(&self, text: &str) -> BlobId {
            std::fs::write(self.store.root().join(INITIAL_DOCUMENT), text)
                .expect("write external document");
            BlobId::digest(text.as_bytes())
        }

        fn preview_request(&self, app_text: Option<&str>) -> PreviewRequest {
            PreviewRequest {
                project_id: self.project_id.clone(),
                session_id: self.session_id.clone(),
                document_id: self.base.document_id.to_string(),
                relative_path: INITIAL_DOCUMENT.to_owned(),
                expected_revision_id: self.base.revision_id,
                expected_base_blob_id: self.base.blob_id,
                app_text: app_text.map(str::to_owned),
            }
        }

        fn apply_request(
            &self,
            external_blob_id: BlobId,
            resolved_text: &str,
            command_id: CommandId,
        ) -> ApplyRequest {
            ApplyRequest {
                document_id: self.base.document_id.to_string(),
                relative_path: INITIAL_DOCUMENT.to_owned(),
                expected_revision_id: self.base.revision_id,
                expected_base_blob_id: self.base.blob_id,
                expected_visible_blob_id: external_blob_id,
                resolved_content: DocumentContent::Prose(resolved_text.to_owned()),
                reason: "author resolved external edit".to_owned(),
                command_id,
            }
        }
    }

    #[test]
    fn title_is_readable_without_changing_path_identity() {
        assert_eq!(title_for_path("manuscript/001-opening.md"), "001 opening");
    }

    #[test]
    fn file_menu_ids_route_only_to_explicit_renderer_commands() {
        assert_eq!(
            file_menu_command(FILE_NEW_DOCUMENT_MENU_ID),
            Some(FileMenuCommand::NewDocument)
        );
        assert_eq!(
            file_menu_command(FILE_OPEN_PROJECT_MENU_ID),
            Some(FileMenuCommand::OpenProject)
        );
        assert_eq!(
            file_menu_command(FILE_SAVE_MENU_ID),
            Some(FileMenuCommand::Save)
        );
        assert_eq!(
            file_menu_command(FILE_EXPORT_COPY_MENU_ID),
            Some(FileMenuCommand::ExportCopy)
        );
        assert_eq!(file_menu_command(APPLICATION_QUIT_MENU_ID), None);
        assert_eq!(file_menu_command("loom.file.unknown"), None);
        assert_eq!(
            serde_json::to_value(FileMenuCommandEvent {
                command: FileMenuCommand::ExportCopy,
            })
            .expect("serialize file menu command"),
            serde_json::json!({ "command": "export_copy" })
        );
    }

    #[test]
    #[cfg(unix)]
    fn new_document_skips_registered_and_unmanaged_visible_paths_without_overwriting() {
        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("first manuscript".to_owned()),
                "initial manuscript",
            )
            .expect("initial document");
        let unmanaged = root.join("Untitled-2.md");
        std::fs::write(&unmanaged, "external manuscript").expect("unmanaged visible file");

        let created = create_untitled_document(&mut store).expect("new document");

        assert_eq!(created, "Untitled-3.md");
        assert_eq!(
            std::fs::read_to_string(root.join(INITIAL_DOCUMENT)).expect("first manuscript"),
            "first manuscript"
        );
        assert_eq!(
            std::fs::read_to_string(unmanaged).expect("unmanaged manuscript"),
            "external manuscript"
        );
        assert_eq!(
            store
                .read_document(&created)
                .expect("created document")
                .text,
            ""
        );
    }

    // These positive lifecycle tests must mirror loom-store's
    // `ensure_document_lifecycle_supported` capability boundary. Unsupported
    // targets exercise the typed IPC failure contract below instead.
    #[cfg(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "redox"
    ))]
    #[test]
    #[cfg(unix)]
    fn new_document_never_reuses_a_tombstoned_historical_path() {
        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("historical manuscript".to_owned()),
                "initial manuscript",
            )
            .expect("initial document");
        let historical = store
            .read_document(INITIAL_DOCUMENT)
            .expect("historical document");
        store
            .delete_document_file_idempotent(
                CommandId::new(),
                historical.document_id,
                historical.revision_id,
                historical.blob_id,
            )
            .expect("delete initial document");

        let created = create_untitled_document(&mut store).expect("new document");

        assert_eq!(created, "Untitled-2.md");
        assert!(
            store
                .document_path_is_reserved(INITIAL_DOCUMENT)
                .expect("reserved path")
        );
        assert_eq!(
            store.read_document(&created).expect("new document").text,
            ""
        );
    }

    struct DocumentActionFixture {
        _temporary: tempfile::TempDir,
        root: PathBuf,
        store: ProjectStore,
        identity: DocumentActionIdentity,
    }

    fn document_action_fixture() -> DocumentActionFixture {
        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("exact manuscript\n".to_owned()),
                "initial manuscript",
            )
            .expect("initial document");
        let document = store.read_document(INITIAL_DOCUMENT).expect("document");
        DocumentActionFixture {
            _temporary: temporary,
            root,
            store,
            identity: DocumentActionIdentity {
                document: document.document_id,
                revision: document.revision_id,
                blob: document.blob_id,
            },
        }
    }

    #[cfg(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "redox"
    ))]
    #[test]
    #[cfg(unix)]
    fn rename_action_moves_the_manuscript_and_preserves_identity() {
        let mut fixture = document_action_fixture();

        let renamed =
            rename_registered_document(&mut fixture.store, fixture.identity, "  A Better Name  ")
                .expect("rename document");

        assert_eq!(renamed.title, "A Better Name");
        assert_eq!(renamed.relative_path, "A Better Name.md");
        assert_eq!(
            renamed.revision_id,
            Some(fixture.identity.revision.to_string())
        );
        assert_eq!(
            renamed.active_blob_id,
            Some(fixture.identity.blob.to_string())
        );
        assert_eq!(renamed.word_count, 2);
        assert!(!fixture.root.join(INITIAL_DOCUMENT).exists());
        assert!(fixture.root.join("A Better Name.md").is_file());

        let snapshot = snapshot_for(&fixture.store, CommandId::new()).expect("project snapshot");
        assert_eq!(snapshot.documents.len(), 1);
        assert_eq!(snapshot.documents[0].title, "A Better Name");
        let loaded = fixture
            .store
            .read_document("A Better Name.md")
            .expect("reopen renamed document");
        let display_title = fixture
            .store
            .registered_document(loaded.document_id)
            .expect("read renamed registration")
            .expect("renamed document remains registered")
            .display_title;
        let opened = open_document_from(loaded, None, display_title);
        assert_eq!(opened.summary.title, "A Better Name");
    }

    #[cfg(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "redox"
    ))]
    #[test]
    #[cfg(unix)]
    fn delete_action_returns_an_authoritative_snapshot_and_replays_exactly() {
        let mut fixture = document_action_fixture();
        let session_id = CommandId::new();
        let command_id = CommandId::new();

        let deleted = delete_registered_document(
            &mut fixture.store,
            session_id,
            command_id,
            fixture.identity,
        )
        .expect("delete exact document");

        assert_eq!(deleted.session_id, session_id.to_string());
        assert!(deleted.documents.is_empty());
        assert!(!fixture.root.join(INITIAL_DOCUMENT).exists());
        assert!(
            fixture
                .store
                .registered_document(fixture.identity.document)
                .expect("query immutable registration")
                .is_some()
        );

        let replayed = delete_registered_document(
            &mut fixture.store,
            session_id,
            command_id,
            fixture.identity,
        )
        .expect("replay exact deletion");
        assert!(replayed.documents.is_empty());
    }

    #[cfg(not(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "redox"
    )))]
    #[test]
    #[cfg(unix)]
    fn unsupported_lifecycle_platform_returns_typed_ipc_failures_without_mutation() {
        let mut fixture = document_action_fixture();
        let source_before = fixture
            .store
            .read_document(INITIAL_DOCUMENT)
            .expect("read source before unsupported actions");
        let registered_before = fixture
            .store
            .registered_document(fixture.identity.document)
            .expect("read registration before unsupported actions")
            .expect("source remains registered");

        let rename_failure =
            rename_registered_document(&mut fixture.store, fixture.identity, "A Better Name")
                .expect_err("unsupported rename must fail closed");
        assert_eq!(rename_failure.code, "document_lifecycle_unsupported");
        assert!(!rename_failure.retryable);

        let delete_failure = delete_registered_document(
            &mut fixture.store,
            CommandId::new(),
            CommandId::new(),
            fixture.identity,
        )
        .expect_err("unsupported delete must fail closed");
        assert_eq!(delete_failure.code, "document_lifecycle_unsupported");
        assert!(!delete_failure.retryable);

        let source_after = fixture
            .store
            .read_document(INITIAL_DOCUMENT)
            .expect("read source after unsupported actions");
        let registered_after = fixture
            .store
            .registered_document(fixture.identity.document)
            .expect("read registration after unsupported actions")
            .expect("source remains registered");
        assert_eq!(source_after, source_before);
        assert_eq!(registered_after, registered_before);
        assert_eq!(
            std::fs::read(fixture.root.join(INITIAL_DOCUMENT))
                .expect("read unchanged visible source"),
            b"exact manuscript\n"
        );
        assert!(!fixture.root.join("A Better Name.md").exists());
        assert_eq!(
            fixture
                .store
                .list_documents()
                .expect("active catalogue after unsupported actions")
                .len(),
            1
        );
    }

    #[test]
    #[cfg(unix)]
    fn rename_action_rejects_invalid_titles_without_mutating_the_fallback_name() {
        let mut fixture = document_action_fixture();

        let failure = rename_registered_document(&mut fixture.store, fixture.identity, "\n")
            .expect_err("blank title must fail");

        assert_eq!(failure.code, "invalid_document_title");
        let snapshot = snapshot_for(&fixture.store, CommandId::new()).expect("project snapshot");
        assert_eq!(
            snapshot.documents[0].title,
            title_for_path(INITIAL_DOCUMENT)
        );
    }

    #[test]
    #[cfg(unix)]
    fn rename_action_rejects_a_stale_source_revision() {
        let mut fixture = document_action_fixture();
        fixture
            .store
            .save_document(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("newer manuscript\n".to_owned()),
                "newer edit",
            )
            .expect("advance source revision");

        let failure =
            rename_registered_document(&mut fixture.store, fixture.identity, "Stale Rename")
                .expect_err("stale rename must fail");

        assert_eq!(failure.code, "stale_document_action");
        let snapshot = snapshot_for(&fixture.store, CommandId::new()).expect("project snapshot");
        assert_eq!(
            snapshot.documents[0].title,
            title_for_path(INITIAL_DOCUMENT)
        );
    }

    fn replace_visible_document_with_regular_file(root: &Path) {
        let visible = root.join(INITIAL_DOCUMENT);
        std::fs::rename(&visible, root.join("original.md")).expect("retain opened original");
        std::fs::write(&visible, "exact manuscript\n").expect("install same-byte replacement");
    }

    #[cfg(unix)]
    fn replace_visible_document_with_symlink(root: &Path) {
        use std::os::unix::fs::symlink;

        let visible = root.join(INITIAL_DOCUMENT);
        let outside = root
            .parent()
            .expect("project parent")
            .join("outside-manuscript.md");
        std::fs::write(&outside, "exact manuscript\n").expect("outside manuscript");
        std::fs::rename(&visible, root.join("original.md")).expect("retain opened original");
        symlink(&outside, &visible).expect("install final-component symlink");
    }

    #[test]
    #[cfg(unix)]
    fn open_action_refuses_a_same_byte_final_component_replacement() {
        let fixture = document_action_fixture();
        let authority = resolve_document_action_file(&fixture.store, fixture.identity)
            .expect("capture document descriptor");
        replace_visible_document_with_regular_file(&fixture.root);

        let error = finish_document_open(authority).expect_err("replacement must fail closed");

        assert_eq!(error.code, "document_path_changed");
    }

    #[cfg(unix)]
    #[test]
    fn open_action_refuses_a_final_component_symlink_after_descriptor_capture() {
        let fixture = document_action_fixture();
        let authority = resolve_document_action_file(&fixture.store, fixture.identity)
            .expect("capture document descriptor");
        replace_visible_document_with_symlink(&fixture.root);

        let error = finish_document_open(authority).expect_err("symlink must fail closed");

        assert_eq!(error.code, "symbolic_link_refused");
    }

    #[test]
    #[cfg(unix)]
    fn export_action_refuses_a_same_byte_final_component_replacement() {
        let mut fixture = document_action_fixture();
        let mut authority = resolve_document_action_file(&fixture.store, fixture.identity)
            .expect("capture document descriptor");
        replace_visible_document_with_regular_file(&fixture.root);
        let destination = fixture.root.join("replacement-export.md");

        let error = fixture
            .store
            .export_document_file(&mut authority, &destination)
            .expect_err("replacement must fail closed");

        assert_eq!(IpcFailure::store(error).code, "document_path_changed");
        assert!(!destination.exists());
    }

    #[cfg(unix)]
    #[test]
    fn export_action_refuses_a_final_component_symlink_after_descriptor_capture() {
        let mut fixture = document_action_fixture();
        let mut authority = resolve_document_action_file(&fixture.store, fixture.identity)
            .expect("capture document descriptor");
        replace_visible_document_with_symlink(&fixture.root);
        let destination = fixture.root.join("symlink-export.md");

        let error = fixture
            .store
            .export_document_file(&mut authority, &destination)
            .expect_err("symlink must fail closed");

        assert_eq!(IpcFailure::store(error).code, "symbolic_link_refused");
        assert!(!destination.exists());
    }

    #[test]
    #[cfg(unix)]
    fn reveal_action_refuses_a_same_byte_final_component_replacement() {
        let fixture = document_action_fixture();
        let mut authority = resolve_document_action_file(&fixture.store, fixture.identity)
            .expect("capture document descriptor");
        replace_visible_document_with_regular_file(&fixture.root);

        let error = validated_document_reveal_path(&mut authority)
            .expect_err("replacement must fail closed");

        assert_eq!(error.code, "document_reveal_path_changed");
    }

    #[cfg(unix)]
    #[test]
    fn reveal_action_refuses_a_final_component_symlink_after_descriptor_capture() {
        let fixture = document_action_fixture();
        let mut authority = resolve_document_action_file(&fixture.store, fixture.identity)
            .expect("capture document descriptor");
        replace_visible_document_with_symlink(&fixture.root);

        let error =
            validated_document_reveal_path(&mut authority).expect_err("symlink must fail closed");

        assert_eq!(error.code, "document_reveal_path_refused");
    }

    #[test]
    #[cfg(unix)]
    fn export_copy_is_document_bound_and_refuses_uncheckpointed_visible_bytes() {
        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("exact manuscript\n".to_owned()),
                "initial manuscript",
            )
            .expect("initial document");
        let document = store.read_document(INITIAL_DOCUMENT).expect("document");
        let identity = DocumentActionIdentity {
            document: document.document_id,
            revision: document.revision_id,
            blob: document.blob_id,
        };
        let destination = temporary.path().join("copy.md");

        let receipt =
            export_registered_document(&mut store, identity, &destination).expect("export copy");
        assert_eq!(receipt.command_kind, "export");
        assert_eq!(
            std::fs::read_to_string(&destination).expect("exported bytes"),
            "exact manuscript\n"
        );

        let wrong_destination = temporary.path().join("wrong.md");
        let wrong_identity = export_registered_document(
            &mut store,
            DocumentActionIdentity {
                document: DocumentId::new(),
                ..identity
            },
            &wrong_destination,
        )
        .expect_err("foreign document identity");
        assert_eq!(wrong_identity.code, "document_not_found");
        assert!(!wrong_destination.exists());

        let stale_revision_destination = temporary.path().join("stale-revision.md");
        let stale_revision = export_registered_document(
            &mut store,
            DocumentActionIdentity {
                revision: RevisionId::new(),
                ..identity
            },
            &stale_revision_destination,
        )
        .expect_err("stale captured revision");
        assert_eq!(stale_revision.code, "stale_document_action");
        assert!(!stale_revision_destination.exists());

        let stale_blob_destination = temporary.path().join("stale-blob.md");
        let stale_blob = export_registered_document(
            &mut store,
            DocumentActionIdentity {
                blob: BlobId::digest(b"other bytes"),
                ..identity
            },
            &stale_blob_destination,
        )
        .expect_err("stale captured blob");
        assert_eq!(stale_blob.code, "stale_document_action");
        assert!(!stale_blob_destination.exists());

        std::fs::write(root.join(INITIAL_DOCUMENT), "external edit\n").expect("external edit");
        let stale_destination = temporary.path().join("stale.md");
        let stale = export_registered_document(&mut store, identity, &stale_destination)
            .expect_err("uncheckpointed visible bytes");
        assert_eq!(stale.code, "external_file_change");
        assert!(!stale_destination.exists());
    }

    #[test]
    #[cfg(unix)]
    fn document_action_resolves_only_the_explicit_captured_document_id() {
        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                "manuscript/first.md",
                DocumentContent::Prose("first document\n".to_owned()),
                "first",
            )
            .expect("first document");
        store
            .create_document_if_absent(
                "manuscript/second.md",
                DocumentContent::Prose("second document\n".to_owned()),
                "second",
            )
            .expect("second document");
        let captured = store
            .read_document("manuscript/first.md")
            .expect("captured first document");
        let other = store
            .read_document("manuscript/second.md")
            .expect("other document");
        assert_ne!(captured.document_id, other.document_id);
        let authority = resolve_document_action_file(
            &store,
            DocumentActionIdentity {
                document: captured.document_id,
                revision: captured.revision_id,
                blob: captured.blob_id,
            },
        )
        .expect("resolve captured document");
        let resolved = finish_document_open(authority).expect("finish captured document open");

        assert_eq!(resolved.document_id, captured.document_id);
        assert_eq!(resolved.relative_path, "manuscript/first.md");
        assert_eq!(resolved.text, "first document\n");
    }

    #[test]
    #[cfg(unix)]
    fn reveal_path_is_store_derived_contained_and_bound_to_external_bytes() {
        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("exact manuscript\n".to_owned()),
                "initial manuscript",
            )
            .expect("initial document");
        let document = store.read_document(INITIAL_DOCUMENT).expect("document");
        let identity = DocumentActionIdentity {
            document: document.document_id,
            revision: document.revision_id,
            blob: document.blob_id,
        };
        let mut authority =
            resolve_document_action_file(&store, identity).expect("resolve reveal authority");
        let path = validated_document_reveal_path(&mut authority).expect("validated reveal path");
        assert_eq!(path, store.root().join(INITIAL_DOCUMENT));

        std::fs::write(root.join(INITIAL_DOCUMENT), "external edit\n").expect("external edit");
        let reveal_external_error =
            validated_document_reveal_path(&mut authority).expect_err("external reveal bytes");
        assert_eq!(reveal_external_error.code, "external_file_change");
        let external_error =
            resolve_document_action_file(&store, identity).expect_err("external bytes");
        assert_eq!(external_error.code, "external_file_change");
    }

    #[cfg(unix)]
    #[test]
    fn reveal_path_refuses_a_symbolic_document_target() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("exact manuscript\n".to_owned()),
                "initial manuscript",
            )
            .expect("initial document");
        let document = store.read_document(INITIAL_DOCUMENT).expect("document");
        let identity = DocumentActionIdentity {
            document: document.document_id,
            revision: document.revision_id,
            blob: document.blob_id,
        };
        let mut authority =
            resolve_document_action_file(&store, identity).expect("resolve reveal authority");
        let outside = temporary.path().join("outside.md");
        std::fs::write(&outside, "exact manuscript\n").expect("outside file");
        let visible = root.join(INITIAL_DOCUMENT);
        std::fs::remove_file(&visible).expect("remove captured visible file");
        symlink(&outside, &visible).expect("symbolic document replacement");

        let error =
            validated_document_reveal_path(&mut authority).expect_err("symbolic reveal target");
        assert_eq!(error.code, "document_reveal_path_refused");
    }

    #[test]
    #[cfg(unix)]
    fn export_dialog_reservation_revalidates_the_captured_identity_before_writing() {
        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("captured manuscript\n".to_owned()),
                "initial manuscript",
            )
            .expect("initial document");
        let document = store.read_document(INITIAL_DOCUMENT).expect("document");
        let identity = DocumentActionIdentity {
            document: document.document_id,
            revision: document.revision_id,
            blob: document.blob_id,
        };
        let project_id = store.manifest().project_id.to_string();
        let session_id = CommandId::new();
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
        }
        let reservation =
            reserve_document_export(&state, project_id, session_id.to_string(), identity)
                .expect("reserve export dialog");
        {
            let mut session = state.session.lock().expect("session lock");
            session
                .store
                .as_mut()
                .expect("bound store")
                .save_document(
                    INITIAL_DOCUMENT,
                    DocumentContent::Prose("new active manuscript\n".to_owned()),
                    "edit while export dialog is open",
                )
                .expect("new active revision");
        }
        let destination = temporary.path().join("stale-export.md");

        let error = reservation
            .export(&destination)
            .expect_err("captured revision changed while dialog was open");

        assert_eq!(error.code, "stale_document_action");
        assert!(!destination.exists());
    }

    #[test]
    #[cfg(unix)]
    fn export_dialog_reservation_blocks_application_close_until_released() {
        let temporary = tempfile::tempdir().expect("temporary project parent");
        let root = temporary.path().join("Writing");
        let (mut store, _) = ProjectStore::initialize(&root, "Writing").expect("project");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("exact manuscript\n".to_owned()),
                "initial manuscript",
            )
            .expect("initial document");
        let document = store.read_document(INITIAL_DOCUMENT).expect("document");
        let identity = DocumentActionIdentity {
            document: document.document_id,
            revision: document.revision_id,
            blob: document.blob_id,
        };
        let project_id = store.manifest().project_id.to_string();
        let session_id = CommandId::new();
        let state = Arc::new(PluginState::default());
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
        }
        let reservation =
            reserve_document_export(&state, project_id, session_id.to_string(), identity)
                .expect("reserve export dialog");
        assert!(!record_application_exit_request(&state));

        let (sent, received) = std::sync::mpsc::channel();
        let closing_state = Arc::clone(&state);
        let worker = std::thread::spawn(move || {
            let attempt =
                begin_application_close(&closing_state).expect("begin close after export");
            sent.send(*attempt.phase)
                .expect("send acquired close phase");
        });
        assert!(matches!(
            received.recv_timeout(Duration::from_millis(20)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ));

        drop(reservation);
        assert_eq!(
            received
                .recv_timeout(Duration::from_secs(1))
                .expect("close acquires only after export release"),
            ApplicationPhase::Closing
        );
        worker.join().expect("join close worker");
    }

    #[test]
    fn word_count_handles_whitespace_without_normalizing_document() {
        assert_eq!(count_words("first\n  second\tthird"), 3);
    }

    #[test]
    fn generation_seeds_are_deterministic_and_branch_specific() {
        let command_id = CommandId::new();
        assert_eq!(
            generation_seed(command_id, 0, WeavePreset::AutomaticProseV2),
            generation_seed(command_id, 0, WeavePreset::AutomaticProseV2)
        );
        assert_ne!(
            generation_seed(command_id, 0, WeavePreset::AutomaticProseV2),
            generation_seed(command_id, 1, WeavePreset::AutomaticProseV2)
        );
        assert_ne!(
            generation_seed(command_id, 0, WeavePreset::AutomaticProseV2),
            generation_seed(command_id, 0, WeavePreset::AutomaticVerseV2)
        );
        assert_ne!(
            generation_seed(command_id, 0, WeavePreset::AutomaticVerseV2),
            generation_seed(command_id, 0, WeavePreset::ManualV2)
        );
    }

    #[test]
    fn automatic_budget_renews_without_editing_and_stale_refunds_do_not_mint_slots() {
        let authority = AutomaticBudgetAuthority::default();
        let automatic = test_automatic_model_authority();
        let writer = automatic.automatic_writer().expect("writer");
        let scope = AutomaticBudgetScope {
            project: ProjectId::new(),
            session: CommandId::new(),
            document: DocumentId::new(),
            source_revision: RevisionId::new(),
        };
        let now = Instant::now();
        let stale = authority.reserve_at(writer, scope, now).expect("pending");
        authority
            .reserve_at(writer, scope, now)
            .expect("second")
            .commit();
        assert_eq!(
            authority
                .reserve_at(
                    writer,
                    scope,
                    now + AUTOMATIC_BUDGET_WINDOW.saturating_sub(Duration::from_nanos(1))
                )
                .expect_err("burst limited"),
            AutomaticBudgetError::Exhausted
        );
        let renewed = now + AUTOMATIC_BUDGET_WINDOW;
        authority
            .reserve_at(writer, scope, renewed)
            .expect("same revision renews")
            .commit();
        authority
            .reserve_at(writer, scope, renewed)
            .expect("second renewed")
            .commit();
        drop(stale);
        assert_eq!(
            authority
                .reserve_at(writer, scope, renewed)
                .expect_err("old refund cannot alter new window"),
            AutomaticBudgetError::Exhausted
        );
        authority
            .reserve_at(writer, scope, renewed + AUTOMATIC_BUDGET_WINDOW)
            .expect("continues after idle")
            .commit();
    }

    #[test]
    fn automatic_budget_reservations_are_affine_and_revision_bounded() {
        let authority = AutomaticBudgetAuthority::default();
        let automatic = test_automatic_model_authority();
        let writer = automatic
            .automatic_writer()
            .expect("automatic writer witness");
        let scope = AutomaticBudgetScope {
            project: ProjectId::new(),
            session: CommandId::new(),
            document: DocumentId::new(),
            source_revision: RevisionId::new(),
        };
        authority
            .reserve(writer, scope)
            .expect("first family")
            .commit();
        authority
            .reserve(writer, scope)
            .expect("replacement family")
            .commit();
        assert_eq!(
            authority
                .reserve(writer, scope)
                .expect_err("revision budget exhausted"),
            AutomaticBudgetError::Exhausted
        );
        assert_eq!(AUTOMATIC_FAMILY_BURST_LIMIT, 2);
    }

    #[test]
    fn generic_automatic_writer_uses_the_same_revision_budget() {
        let authority = AutomaticBudgetAuthority::default();
        let automatic = AuthorizedWeaveModel::bind(
            ValidatedWeavePolicy::AutomaticV2,
            test_loaded_model(Path::new("/tmp/generic-budget.gguf"), "generic-budget"),
            &BuildModelPolicy::writer_gemma4_base_v2(),
        )
        .expect("generic automatic authority");
        let writer = automatic
            .automatic_writer()
            .expect("generic automatic writer witness");
        let scope = AutomaticBudgetScope {
            project: ProjectId::new(),
            session: CommandId::new(),
            document: DocumentId::new(),
            source_revision: RevisionId::new(),
        };

        authority
            .reserve(writer, scope)
            .expect("first family")
            .commit();
        authority
            .reserve(writer, scope)
            .expect("replacement family")
            .commit();
        assert_eq!(
            authority
                .reserve(writer, scope)
                .expect_err("generic revision budget exhausted"),
            AutomaticBudgetError::Exhausted
        );
    }

    #[test]
    fn uncommitted_automatic_budget_reservation_refunds_on_drop() {
        let authority = AutomaticBudgetAuthority::default();
        let automatic = test_automatic_model_authority();
        let writer = automatic
            .automatic_writer()
            .expect("automatic writer witness");
        let scope = AutomaticBudgetScope {
            project: ProjectId::new(),
            session: CommandId::new(),
            document: DocumentId::new(),
            source_revision: RevisionId::new(),
        };
        let abandoned = authority.reserve(writer, scope).expect("pending family");
        let committed = authority
            .reserve(writer, scope)
            .expect("second pending family");
        assert_eq!(
            authority
                .reserve(writer, scope)
                .expect_err("pending slots count"),
            AutomaticBudgetError::Exhausted
        );
        drop(abandoned);
        authority
            .reserve(writer, scope)
            .expect("refunded family")
            .commit();
        committed.commit();
        assert_eq!(
            authority
                .reserve(writer, scope)
                .expect_err("committed work remains spent"),
            AutomaticBudgetError::Exhausted
        );
    }

    #[test]
    fn automatic_budget_renews_for_new_authoritative_revision_or_session() {
        let authority = AutomaticBudgetAuthority::default();
        let automatic = test_automatic_model_authority();
        let writer = automatic
            .automatic_writer()
            .expect("automatic writer witness");
        let project_id = ProjectId::new();
        let session_id = CommandId::new();
        let document_id = DocumentId::new();
        let first = AutomaticBudgetScope {
            project: project_id,
            session: session_id,
            document: document_id,
            source_revision: RevisionId::new(),
        };
        authority
            .reserve(writer, first)
            .expect("first revision")
            .commit();
        authority
            .reserve(writer, first)
            .expect("first replacement")
            .commit();

        let next_revision = AutomaticBudgetScope {
            source_revision: RevisionId::new(),
            ..first
        };
        authority
            .reserve(writer, next_revision)
            .expect("new revision renews")
            .commit();
        let next_session = AutomaticBudgetScope {
            session: CommandId::new(),
            ..next_revision
        };
        authority
            .reserve(writer, next_session)
            .expect("new project session renews")
            .commit();
    }

    #[test]
    fn automatic_sampling_is_typed_and_repetition_resistant() {
        let command_id = CommandId::new();
        let automatic =
            sampling_for_weave_case(command_id, 0, 48, 0.8, WeavePreset::AutomaticProseV2);
        let verse = sampling_for_weave_case(command_id, 0, 48, 0.8, WeavePreset::AutomaticVerseV2);
        let manual = sampling_for_weave_case(command_id, 0, 48, 0.8, WeavePreset::ManualV2);

        assert_ne!(automatic.seed, verse.seed);
        assert_ne!(verse.seed, manual.seed);
        assert_eq!(automatic.max_tokens, 48);
        assert_eq!(automatic.temperature.to_bits(), 0.8_f32.to_bits());
        assert_eq!(automatic.min_p.to_bits(), 0.05_f32.to_bits());
        assert_eq!(automatic.repeat_penalty.to_bits(), 1.0_f32.to_bits());
        assert_eq!(automatic.dry_multiplier.to_bits(), 0.0_f32.to_bits());
        assert_eq!(automatic.dry_allowed_length, 4);
        assert_eq!(automatic.dry_penalty_last_n, 256);
        assert_eq!(verse.repeat_penalty.to_bits(), 1.0_f32.to_bits());
        assert_eq!(verse.dry_multiplier.to_bits(), 0.0_f32.to_bits());
        assert_eq!(
            manual.repeat_penalty.to_bits(),
            SamplingConfig::default().repeat_penalty.to_bits()
        );
        assert_eq!(
            manual.dry_multiplier.to_bits(),
            SamplingConfig::default().dry_multiplier.to_bits()
        );
    }

    #[test]
    fn weave_v2_sampling_has_stable_exact_bit_fingerprints() {
        let command_id = "01ARZ3NDEKTSV4RRFFQ69G5FAV"
            .parse::<CommandId>()
            .expect("fixed command ID");
        let prose = sampling_for_weave_case(
            command_id,
            0,
            AUTOMATIC_WEAVE_MAX_TOKENS_V2,
            AUTOMATIC_WEAVE_TEMPERATURE_V2,
            WeavePreset::AutomaticProseV2,
        );
        let verse = sampling_for_weave_case(
            command_id,
            0,
            AUTOMATIC_WEAVE_MAX_TOKENS_V2,
            AUTOMATIC_WEAVE_TEMPERATURE_V2,
            WeavePreset::AutomaticVerseV2,
        );
        let manual = sampling_for_weave_case(command_id, 0, 48, 0.8, WeavePreset::ManualV2);
        assert_eq!(
            prose.fingerprint().sha256_hex(),
            "3da7620eae64153b0c5785abcdffb094b3eef47677a4beec9ab71fe8c718f334"
        );
        assert_eq!(
            verse.fingerprint().sha256_hex(),
            "60bf288ce682c665732d7975bca0722a8f9d8e71fdfa59e453e0c4c0734feef9"
        );
        assert_eq!(
            manual.fingerprint().sha256_hex(),
            "7db5d3b7e3450e90f85074910b816dbce5b102adff36ebf6d62beb4e800bf0bc"
        );
    }

    #[test]
    fn loompad_policy_binds_surface_admission_without_expanding_native_budgets() {
        for (kind, expected) in [
            (
                "loompad_v2",
                llama_native_types::FirstWordChoicePolicy::DistinctV2,
            ),
            (
                "loompad_visual_v3",
                llama_native_types::FirstWordChoicePolicy::DistinctVisualProseV4,
            ),
            (
                "loompad_visual_v4",
                llama_native_types::FirstWordChoicePolicy::DistinctVisualProseV5,
            ),
        ] {
            for target in [4, 16, 64, 256] {
                let parsed: WeavePolicySnapshot = serde_json::from_value(serde_json::json!({
                    "kind": kind, "sample_target": target, "batch_offset": target - 4
                }))
                .expect("explicit surface policy");
                let policy = validate_weave_policy(parsed).expect("valid final batch");
                assert_eq!(policy.first_word_choices(), Some(expected));
                assert_eq!(policy.branch_count(), 4);
                assert_eq!(policy.max_tokens(), 128);
            }
            for (target, offset) in [
                (0, 0),
                (8, 0),
                (1024, 0),
                (16, 1),
                (16, 16),
                (256, u32::MAX),
            ] {
                let parsed: WeavePolicySnapshot = serde_json::from_value(serde_json::json!({
                    "kind": kind, "sample_target": target, "batch_offset": offset
                }))
                .expect("surface policy");
                assert!(validate_weave_policy(parsed).is_err());
            }
        }
        assert!(
            serde_json::from_value::<LoompadBatch>(serde_json::json!({
                "snapshot_id": BlobId::digest(b"unspecified admission").to_string(),
                "sample_target": 4, "batch_offset": 0
            }))
            .is_err()
        );
    }

    #[test]
    fn loompad_replay_rejects_another_surface_even_with_identical_sampling_bounds() {
        let source = ValidatedWeavePolicy::LoompadV2 {
            sample_target: 4,
            batch_offset: 0,
        };
        let visual = ValidatedWeavePolicy::LoompadVisualV3 {
            sample_target: 4,
            batch_offset: 0,
        };
        let mut batch = LoompadBatch {
            admission_policy: llama_native_types::FirstWordChoicePolicy::DistinctV2,
            snapshot_id: BlobId::digest(b"source choices").to_string(),
            sample_target: 4,
            batch_offset: 0,
        };
        assert!(source.matches_loompad_batch(&batch));
        assert!(!visual.matches_loompad_batch(&batch));
        batch.admission_policy = llama_native_types::FirstWordChoicePolicy::DistinctVisualProseV4;
        assert!(visual.matches_loompad_batch(&batch));
        assert!(!source.matches_loompad_batch(&batch));
        batch.batch_offset = 4;
        assert!(!visual.matches_loompad_batch(&batch));
    }

    #[test]
    fn loompad_budget_preserves_choices_paces_batches_and_recovers_command_ids() {
        let mut budget = LoompadBudget::default();
        let session = CommandId::new();
        let start = Instant::now();
        let mut batch = LoompadBatch {
            admission_policy: llama_native_types::FirstWordChoicePolicy::DistinctV2,
            snapshot_id: BlobId::digest(b"snapshot").to_string(),
            sample_target: 4,
            batch_offset: 0,
        };
        // Failed setup admits no work and consumes no offset.
        budget.check(session, &batch, start).expect("first setup");
        budget
            .check(session, &batch, start)
            .expect("retry before durable registration");
        let command = CommandId::new();
        budget.commit(&batch, command, start);
        let recovery = budget
            .check(session, &batch, start)
            .expect_err("cannot reset budget")
            .speculation_recovery
            .expect("typed recovery");
        assert_eq!(recovery.command_ids, vec![command.to_string()]);
        assert_eq!(recovery.next_offset, 4);
        assert_eq!(recovery.snapshot_id, batch.snapshot_id);
        batch.sample_target = 256;
        batch.batch_offset = 4;
        assert_eq!(
            budget
                .check(session, &batch, start)
                .expect_err("cooldown")
                .code,
            "automatic_generation_throttled"
        );
        for offset in (4..256).step_by(4) {
            batch.batch_offset = offset;
            let now = start + AUTOMATIC_BUDGET_WINDOW * (offset / 4);
            budget
                .check(session, &batch, now)
                .expect("one sequential batch");
            budget.commit(&batch, CommandId::new(), now);
        }
        batch.batch_offset = 0;
        let recovery = budget
            .check(session, &batch, start + Duration::from_secs(400))
            .expect_err("cannot restart exhausted snapshot")
            .speculation_recovery
            .expect("all families");
        assert_eq!(recovery.next_offset, 256);
        assert_eq!(recovery.command_ids.len(), 64);
        assert_eq!(recovery.command_ids[0], command.to_string());
        budget
            .check(CommandId::new(), &batch, start)
            .expect("new project session has new authority");
    }

    #[test]
    #[cfg(unix)]
    fn loompad_recovery_reads_immutable_registered_context_evidence() {
        let temp = tempfile::tempdir().expect("temporary project");
        let (mut store, _) =
            ProjectStore::initialize(temp.path().join("Writing"), "Writing").expect("store");
        store
            .create_document_if_absent(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("Exact prefix".into()),
                "initial",
            )
            .expect("document");
        let loaded = store
            .read_document(INITIAL_DOCUMENT)
            .expect("read document");
        let batch = LoompadBatch {
            admission_policy: llama_native_types::FirstWordChoicePolicy::DistinctV2,
            snapshot_id: BlobId::digest(b"exact prompt context and model").to_string(),
            sample_target: 64,
            batch_offset: 12,
        };
        let bytes = serde_json::to_vec(&serde_json::json!({"loompad": batch, "retrieval": []}))
            .expect("evidence");
        let blob = store.store_provenance_blob(&bytes).expect("evidence blob");
        let context = store
            .record_context_recipe(&ContextRecipe {
                source_revision_id: loaded.revision_id,
                ordered_source_artifact_ids: vec![],
                token_budget: 4096,
                retrieval_evidence_blob_id: Some(blob),
            })
            .expect("registered recipe");
        let root = store.root().to_path_buf();
        drop(store);
        let store = ProjectStore::open(&root).expect("reopen actual store");
        assert_eq!(
            recorded_loompad_batch(&store, context.artifact_id).expect("recover batch"),
            Some(batch)
        );
        assert!(
            recorded_loompad_batch(&store, loaded.artifact_id).is_err(),
            "a document artifact cannot impersonate a context recipe"
        );
    }

    #[test]
    fn automatic_policy_has_no_runtime_budget_fields() {
        for (kind, expected) in [
            ("automatic_v2", ValidatedWeavePolicy::AutomaticV2),
            ("automatic_v3", ValidatedWeavePolicy::AutomaticV3),
            (
                "automatic_visual_v4",
                ValidatedWeavePolicy::AutomaticVisualV4,
            ),
            (
                "automatic_visual_v5",
                ValidatedWeavePolicy::AutomaticVisualV5,
            ),
        ] {
            let parsed: WeavePolicySnapshot = serde_json::from_value(serde_json::json!({
                "kind": kind
            }))
            .expect("automatic policy");
            let validated = validate_weave_policy(parsed).expect("validate automatic");
            assert_eq!(validated, expected);
            assert_eq!(validated.branch_count(), 4);
            assert!(
                serde_json::from_value::<WeavePolicySnapshot>(serde_json::json!({
                    "kind": kind,
                    "max_tokens": 2048
                }))
                .is_err()
            );
        }
        assert_eq!(ValidatedWeavePolicy::AutomaticV2.first_word_choices(), None);
        assert_eq!(
            ValidatedWeavePolicy::AutomaticVisualV4.first_word_choices(),
            Some(llama_native_types::FirstWordChoicePolicy::DistinctVisualProseV4)
        );
        assert_eq!(
            ValidatedWeavePolicy::AutomaticVisualV5.first_word_choices(),
            Some(llama_native_types::FirstWordChoicePolicy::DistinctVisualProseV5)
        );
        assert_eq!(
            ValidatedWeavePolicy::AutomaticV3.first_word_choices(),
            Some(llama_native_types::FirstWordChoicePolicy::DistinctPlainTextV3)
        );
    }

    #[test]
    fn automatic_policy_is_bound_by_rust_to_the_authoritative_document_kind() {
        for policy in [
            ValidatedWeavePolicy::AutomaticV2,
            ValidatedWeavePolicy::AutomaticV3,
            ValidatedWeavePolicy::AutomaticVisualV4,
            ValidatedWeavePolicy::AutomaticVisualV5,
        ] {
            assert_eq!(
                policy
                    .bind_document_kind(DocumentKind::Prose)
                    .expect("prose")
                    .preset,
                WeavePreset::AutomaticProseV2
            );
            assert_eq!(
                policy
                    .bind_document_kind(DocumentKind::Verse)
                    .expect("verse")
                    .preset,
                WeavePreset::AutomaticVerseV2
            );
            assert_eq!(
                policy
                    .bind_document_kind(DocumentKind::Hybrid)
                    .expect_err("hybrid has no authoritative caret block")
                    .code,
                "automatic_hybrid_boundary_unresolved"
            );
        }
    }

    #[test]
    fn branch_snapshot_never_presents_an_orphan_as_live_generation() {
        let record = StoredBranchRecord {
            run_id: GenerationRunId::new(),
            branch_id: BranchId::new(),
            weave_command_id: Some(CommandId::new()),
            document_id: DocumentId::new(),
            source_revision_id: RevisionId::new(),
            target_range: ByteRange::new(7, 7).expect("target range"),
            model_identifier: "sha256:model".to_string(),
            seed: 42,
            status: StoredBranchStatus::Interrupted,
            candidate_id: None,
            output_text: None,
            output_blob_id: None,
            output_byte_len: None,
            error: None,
            selection: None,
            created_at_ms: 12,
        };
        let interrupted = branch_snapshot(record.clone(), false);
        assert_eq!(interrupted.status, "interrupted");
        assert_eq!(
            interrupted.weave_command_id.as_deref(),
            Some(
                record
                    .weave_command_id
                    .expect("weave command")
                    .to_string()
                    .as_str()
            )
        );
        let live = branch_snapshot(record, true);
        assert_eq!(live.status, "generating");
    }

    #[test]
    fn branch_cursor_preserves_u64_sequence_as_decimal_text() {
        let cursor = BranchPageCursor {
            sequence: u64::MAX,
            run_id: GenerationRunId::new(),
        };
        let snapshot = BranchCursorSnapshot::from(cursor);
        let json = serde_json::to_value(&snapshot).expect("serialize branch cursor");
        assert_eq!(json["sequence"], u64::MAX.to_string());
        assert_eq!(
            BranchPageCursor::try_from(snapshot).expect("parse branch cursor"),
            cursor
        );
    }

    #[test]
    fn app_local_override_routes_default_project_and_isolates_discovery() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join("isolated-app-local-data");
        std::fs::create_dir(&root).expect("isolated app data root");
        let state = PluginState::with_app_local_data_root(
            Some(root.clone()),
            true,
            BuildModelPolicy::default(),
        );

        assert_eq!(
            default_project_path(&state).expect("default project path"),
            root.join(DEFAULT_PROJECT_DIRECTORY)
        );
        assert!(state.isolate_model_discovery);
    }

    #[test]
    fn acceptance_discovery_excludes_user_hugging_face_cache_only() {
        let normal = base_desktop_model_discovery_options(false);
        let isolated = base_desktop_model_discovery_options(true);

        assert_eq!(
            normal.hugging_face_cache_roots,
            ModelDiscoveryOptions::default().hugging_face_cache_roots
        );
        assert!(isolated.hugging_face_cache_roots.is_empty());
        assert_eq!(isolated.max_entries, normal.max_entries);
        assert_eq!(isolated.max_depth, normal.max_depth);
    }

    #[test]
    fn acceptance_model_load_rejects_a_remembered_path_outside_its_library() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let model_library = temporary.path().join("models");
        std::fs::create_dir(&model_library).expect("isolated model library");
        let inside = model_library.join("writer.gguf");
        let outside = temporary.path().join("remembered.gguf");
        std::fs::write(&inside, b"GGUF").expect("inside model fixture");
        std::fs::write(&outside, b"GGUF").expect("outside model fixture");
        let inside = inside.canonicalize().expect("canonical inside model");
        let outside = outside.canonicalize().expect("canonical outside model");

        ensure_model_path_in_isolated_library_from(true, Some(temporary.path()), &inside)
            .expect("isolated library model is accepted");
        let error =
            ensure_model_path_in_isolated_library_from(true, Some(temporary.path()), &outside)
                .expect_err("remembered external model must be rejected");
        assert_eq!(error.code, "model_outside_isolated_library");
        ensure_model_path_in_isolated_library_from(false, Some(temporary.path()), &outside)
            .expect("normal mode preserves explicit local model loading");
    }

    #[cfg(unix)]
    #[test]
    fn acceptance_model_load_rejects_a_symlinked_model_library() {
        use std::os::unix::fs::symlink;

        let acceptance = tempfile::tempdir().expect("acceptance app data");
        let external = tempfile::tempdir().expect("external model library");
        let model = external.path().join("writer.gguf");
        std::fs::write(&model, b"GGUF").expect("model fixture");
        symlink(external.path(), acceptance.path().join("models"))
            .expect("symlinked model library");

        let error = ensure_model_path_in_isolated_library_from(
            true,
            Some(acceptance.path()),
            &model.canonicalize().expect("canonical model"),
        )
        .expect_err("symlinked acceptance model library must be rejected");
        assert_eq!(error.code, "isolated_model_library_unavailable");
    }

    #[test]
    #[cfg(not(unix))]
    fn unsupported_project_storage_returns_typed_ipc_failure_without_mutation() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let missing = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let existing = temporary.path().join("existing");
        std::fs::create_dir(&existing).expect("existing writing folder");
        let manuscript = existing.join(INITIAL_DOCUMENT);
        std::fs::write(&manuscript, b"Keep this exact prose.\r\n").expect("existing manuscript");

        for path in [&missing, &existing] {
            let error = open_or_initialize_default_project(path)
                .expect_err("default opening must reject unsupported storage");
            assert_eq!(error.code, "private_storage_unsupported");
            assert!(!error.retryable);
            let error = initialize_project(path, "Writing".into())
                .expect_err("initialization must reject unsupported storage");
            assert_eq!(error.code, "private_storage_unsupported");
            assert!(!error.retryable);
        }
        assert!(
            !missing.exists(),
            "rejection must not create the writing folder"
        );
        assert_eq!(
            std::fs::read(&manuscript).expect("preserved manuscript"),
            b"Keep this exact prose.\r\n"
        );
        assert_eq!(
            std::fs::read_dir(&existing)
                .expect("unchanged folder")
                .count(),
            1
        );
    }

    #[test]
    #[cfg(unix)]
    fn default_project_opens_directly_and_reuses_the_same_plain_text_workspace() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let first = open_or_initialize_default_project(&root).expect("create default project");
        let project_id = first.manifest().project_id;
        let document = first
            .read_document(INITIAL_DOCUMENT)
            .expect("read initial manuscript");
        assert_eq!(document.text, "");
        assert_eq!(
            std::fs::read_to_string(root.join(INITIAL_DOCUMENT)).expect("read visible manuscript"),
            ""
        );
        drop(first);

        let second = open_or_initialize_default_project(&root).expect("reopen default project");
        assert_eq!(second.manifest().project_id, project_id);
        assert_eq!(
            second
                .read_document(INITIAL_DOCUMENT)
                .expect("read reopened manuscript")
                .text,
            ""
        );
    }

    #[cfg(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "redox"
    ))]
    #[test]
    #[cfg(unix)]
    fn default_project_reopen_does_not_recreate_initial_after_rename() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let mut first = open_or_initialize_default_project(&root).expect("create default project");
        let mut authority = first
            .open_document_file(INITIAL_DOCUMENT)
            .expect("open initial document");
        first
            .rename_document(&mut authority, "Renamed")
            .expect("rename initial document");
        drop(first);

        let reopened = open_or_initialize_default_project(&root).expect("reopen renamed project");
        let documents = reopened.list_documents().expect("active catalogue");

        assert_eq!(documents.len(), 1);
        assert_eq!(documents[0].relative_path, "Renamed.md");
        assert!(!root.join(INITIAL_DOCUMENT).exists());
        assert!(root.join("Renamed.md").is_file());
    }

    #[test]
    #[cfg(unix)]
    fn default_project_repairs_interruption_after_manifest_before_document() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let (store, _) =
            ProjectStore::initialize(&root, "My Writing").expect("initialize sidecar only");
        let project_id = store.manifest().project_id;
        assert!(store.list_documents().expect("list documents").is_empty());
        drop(store);

        let repaired = open_or_initialize_default_project(&root)
            .expect("repair interrupted default initialization");
        assert_eq!(repaired.manifest().project_id, project_id);
        assert_eq!(
            repaired
                .read_document(INITIAL_DOCUMENT)
                .expect("read repaired manuscript")
                .text,
            ""
        );
        assert_eq!(
            std::fs::read(root.join(INITIAL_DOCUMENT)).expect("read visible manuscript"),
            b""
        );
    }

    #[test]
    #[cfg(unix)]
    fn default_project_adopts_exact_visible_bytes_when_sidecar_is_absent() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let manuscript = root.join(INITIAL_DOCUMENT);
        std::fs::create_dir_all(manuscript.parent().expect("manuscript parent"))
            .expect("create manuscript directory");
        let original = "  opening\r\n\r\ncafé\t \r\n".as_bytes();
        std::fs::write(&manuscript, original).expect("write surviving manuscript");

        let recovered =
            open_or_initialize_default_project(&root).expect("adopt surviving manuscript");
        assert_eq!(
            recovered
                .read_document(INITIAL_DOCUMENT)
                .expect("read adopted manuscript")
                .text
                .as_bytes(),
            original
        );
        assert_eq!(
            std::fs::read(&manuscript).expect("read unchanged visible manuscript"),
            original
        );
        assert!(root.join(".loom/project.json").is_file());
    }

    #[test]
    #[cfg(unix)]
    fn default_project_recovers_after_complete_sidecar_loss_without_rewriting_text() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let first = open_or_initialize_default_project(&root).expect("create default project");
        let first_project_id = first.manifest().project_id;
        drop(first);
        let original = "surviving\r\nexternal  text\r\n".as_bytes();
        std::fs::write(root.join(INITIAL_DOCUMENT), original).expect("write surviving text");
        std::fs::rename(root.join(".loom"), root.join("lost-sidecar"))
            .expect("preserve lost sidecar outside the active location");

        let recovered =
            open_or_initialize_default_project(&root).expect("recreate sidecar from manuscript");
        assert_ne!(recovered.manifest().project_id, first_project_id);
        assert_eq!(
            recovered
                .read_document(INITIAL_DOCUMENT)
                .expect("read recovered manuscript")
                .text
                .as_bytes(),
            original
        );
        assert_eq!(
            std::fs::read(root.join(INITIAL_DOCUMENT)).expect("read preserved manuscript"),
            original
        );
    }

    #[test]
    #[cfg(unix)]
    fn default_project_never_recreates_a_registered_external_deletion() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let store = open_or_initialize_default_project(&root).expect("create default project");
        let project_id = store.manifest().project_id;
        drop(store);
        std::fs::remove_file(root.join(INITIAL_DOCUMENT)).expect("simulate external deletion");

        let reopened =
            open_or_initialize_default_project(&root).expect("reopen deleted manuscript project");
        assert_eq!(reopened.manifest().project_id, project_id);
        assert!(
            reopened
                .list_documents()
                .expect("list registered document")
                .iter()
                .any(|document| document.relative_path == INITIAL_DOCUMENT)
        );
        assert!(!root.join(INITIAL_DOCUMENT).exists());
    }

    #[cfg(any(
        target_vendor = "apple",
        target_os = "linux",
        target_os = "android",
        target_os = "redox"
    ))]
    #[test]
    #[cfg(unix)]
    fn default_project_reopens_after_explicit_initial_document_deletion_without_resurrection() {
        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let mut store = open_or_initialize_default_project(&root).expect("create default project");
        let project_id = store.manifest().project_id;
        let initial = store
            .read_document(INITIAL_DOCUMENT)
            .expect("read initial document");
        store
            .delete_document_file_idempotent(
                CommandId::new(),
                initial.document_id,
                initial.revision_id,
                initial.blob_id,
            )
            .expect("explicitly delete initial document");
        drop(store);

        let reopened = open_or_initialize_default_project(&root)
            .expect("reopen explicitly empty default project");

        assert_eq!(reopened.manifest().project_id, project_id);
        assert!(
            reopened
                .list_documents()
                .expect("active catalogue")
                .is_empty()
        );
        assert!(
            reopened
                .registered_document(initial.document_id)
                .expect("historical registration")
                .is_some()
        );
        assert!(!root.join(INITIAL_DOCUMENT).exists());
    }

    #[cfg(unix)]
    #[test]
    fn existing_default_writing_ignores_unrelated_untitled_symlink() {
        use std::os::unix::fs::symlink;
        let temporary = tempfile::tempdir().expect("writing folder");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let mut store = open_or_initialize_default_project(&root).expect("create writing");
        let mut document = store
            .open_document_file(INITIAL_DOCUMENT)
            .expect("initial document");
        store
            .rename_document(&mut document, "Draft")
            .expect("rename");
        drop(document);
        drop(store);
        let outside = temporary.path().join("outside.md");
        std::fs::write(&outside, "Unrelated writing").expect("outside writing");
        symlink(&outside, root.join(INITIAL_DOCUMENT)).expect("unrelated symlink");
        let reopened = open_or_initialize_default_project(&root).expect("open registered writing");
        assert_eq!(reopened.list_documents().expect("documents").len(), 1);
        assert_eq!(
            reopened
                .read_document("Draft.md")
                .expect("registered draft")
                .text,
            ""
        );
        assert_eq!(
            std::fs::read_to_string(outside).expect("outside untouched"),
            "Unrelated writing"
        );
    }

    #[cfg(unix)]
    #[test]
    fn default_project_refuses_visible_symlink_before_creating_sidecar() {
        use std::os::unix::fs::symlink;

        let temporary = tempfile::tempdir().expect("temporary app data");
        let root = temporary.path().join(DEFAULT_PROJECT_DIRECTORY);
        let manuscript = root.join(INITIAL_DOCUMENT);
        std::fs::create_dir_all(manuscript.parent().expect("manuscript parent"))
            .expect("create manuscript directory");
        let outside = temporary.path().join("outside.md");
        let outside_bytes = b"outside remains untouched\n";
        std::fs::write(&outside, outside_bytes).expect("write outside target");
        symlink(&outside, &manuscript).expect("create visible symlink");

        let error = open_or_initialize_default_project(&root)
            .expect_err("default project must refuse visible symlink");
        assert_eq!(error.code, "default_document_symlink");
        assert!(!root.join(".loom").exists());
        assert_eq!(
            std::fs::read(&outside).expect("outside target survives"),
            outside_bytes
        );
    }

    fn append_completion_partial_text_fixture(
        store: &mut ProjectStore,
        document_id: DocumentId,
        run_id: GenerationRunId,
    ) -> u64 {
        for text in [" world", " grows"] {
            store
                .append_generation_event(
                    run_id,
                    GenerationEventKind::TextDelta {
                        text: text.to_owned(),
                    },
                )
                .expect("persist partial text");
        }
        store
            .generation_progress_text(document_id, run_id)
            .expect("replay fixture partial text")
            .last_text_delta_sequence
            .expect("fixture has partial text")
    }

    fn assert_completion_partial_text(
        branch: &CompletionOperationBranchSnapshot,
        run_id: GenerationRunId,
        branch_id: BranchId,
        expected_sequence: u64,
    ) {
        assert_eq!(branch.run_id, run_id.to_string());
        assert_eq!(branch.branch_id, branch_id.to_string());
        let partial = branch
            .partial_text
            .as_ref()
            .expect("active branch exposes durable partial text");
        assert_eq!(partial.sequence, expected_sequence.to_string());
        assert_eq!(partial.text, " world grows");
        assert_eq!(partial.utf8_byte_len, partial.text.len().to_string());
    }

    fn assert_active_failed_completion(snapshot: &CompletionSnapshot, error: &str) {
        assert_eq!(snapshot.active_operations.len(), 1);
        assert_eq!(snapshot.branches[0].status, "failed");
        assert_eq!(snapshot.branches[0].error.as_deref(), Some(error));
    }

    #[test]
    #[cfg(unix)]
    fn completion_snapshot_joins_scoped_supervisor_and_durable_terminal_facts() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Completion Snapshot Novel");
        let mut store =
            initialize_project(&root, "Completion Snapshot Novel".to_owned()).expect("initialize");
        let project_id = store.manifest().project_id;
        let session_id = CommandId::new();
        let (run_id, branch_id, document_id) = start_persisted_test_generation(&mut store);
        let last_text_delta_sequence =
            append_completion_partial_text_fixture(&mut store, document_id, run_id);
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
        }
        let identity = GenerationFamilyIdentity {
            request_id: "completion-snapshot-active".to_owned(),
            project_id,
            session_id,
            document_id,
        };
        state
            .generations
            .register(loom_host::GenerationFamilyRegistration {
                identity: identity.clone(),
                branches: vec![(run_id, branch_id)],
                cancellation: Arc::new(RecordingCancellation::default()),
            })
            .expect("register active family");
        let lifecycle =
            start_test_generation_lifecycle(&state.generation_lifecycle, &identity.request_id);
        state
            .generation_lifecycle
            .publish_progress(&lifecycle, u64::MAX)
            .expect("publish bounded supervisor progress");
        state
            .generation_lifecycle
            .request_cancel(lifecycle.identity())
            .expect("request supervisor cancellation");

        let active = completion_snapshot_for(
            &state,
            &project_id.to_string(),
            &session_id.to_string(),
            &document_id.to_string(),
            &[],
        )
        .expect("capture active completion snapshot");
        assert_eq!(active.project_id, project_id.to_string());
        assert_eq!(active.session_id, session_id.to_string());
        assert_eq!(active.document_id, document_id.to_string());
        assert_eq!(active.active_operations.len(), 1);
        let operation = &active.active_operations[0];
        assert_eq!(operation.request_id, identity.request_id);
        assert_eq!(operation.phase, "running");
        assert!(operation.cancellation_requested);
        assert_eq!(operation.progress_sequences, vec![u64::MAX.to_string()]);
        assert_eq!(operation.branches.len(), 1);
        assert_completion_partial_text(
            &operation.branches[0],
            run_id,
            branch_id,
            last_text_delta_sequence,
        );
        assert_eq!(active.branches.len(), 1);
        assert_eq!(active.branches[0].status, "generating");

        terminalize_open_runs(
            &state,
            &identity,
            &[(run_id, branch_id)],
            "fixture terminal failure",
        )
        .expect("persist authoritative terminal without releasing route");
        let terminal = completion_snapshot_for(
            &state,
            &project_id.to_string(),
            &session_id.to_string(),
            &document_id.to_string(),
            &[run_id.to_string()],
        )
        .expect("capture durable terminal completion snapshot");
        assert_active_failed_completion(&terminal, "fixture terminal failure");

        release_family_after_terminal_persistence(
            &state,
            &identity,
            &[(run_id, branch_id)],
            GenerationTerminalClass::Failed,
        )
        .expect("release terminal family after its durable write");
        let recovered = completion_snapshot_for(
            &state,
            &project_id.to_string(),
            &session_id.to_string(),
            &document_id.to_string(),
            &[run_id.to_string()],
        )
        .expect("recover the formerly active run by observed identity");
        assert!(recovered.active_operations.is_empty());
        assert_eq!(recovered.branches[0].status, "failed");
    }

    #[test]
    #[cfg(unix)]
    fn completion_snapshot_rejects_stale_session_and_foreign_document_scope() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Scoped Completion Snapshot Novel");
        let store = initialize_project(&root, "Scoped Completion Snapshot Novel".to_owned())
            .expect("initialize");
        let project_id = store.manifest().project_id;
        let document_id = store
            .list_documents()
            .expect("list documents")
            .first()
            .expect("initial document")
            .document_id;
        let session_id = CommandId::new();
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
        }

        let stale_session_error = completion_snapshot_for(
            &state,
            &project_id.to_string(),
            &CommandId::new().to_string(),
            &document_id.to_string(),
            &[],
        )
        .expect_err("stale renderer session must fail");
        assert_eq!(stale_session_error.code, "stale_project_session");

        let foreign_document = completion_snapshot_for(
            &state,
            &project_id.to_string(),
            &session_id.to_string(),
            &DocumentId::new().to_string(),
            &[],
        )
        .expect_err("foreign document identity must fail");
        assert_eq!(foreign_document.code, "document_not_found");
    }

    #[test]
    #[cfg(unix)]
    fn completion_snapshot_recovers_one_observed_terminal_beyond_the_first_page() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Paged Completion Snapshot Novel");
        let mut store = initialize_project(&root, "Paged Completion Snapshot Novel".to_owned())
            .expect("initialize");
        let project_id = store.manifest().project_id;
        let session_id = CommandId::new();
        let mut runs = Vec::with_capacity(COMPLETION_SNAPSHOT_BRANCH_LIMIT + 1);
        let mut expected_document_id = None;
        let mut first_branch_id = None;
        for index in 0..=COMPLETION_SNAPSHOT_BRANCH_LIMIT {
            let (run_id, branch_id, document_id) = start_persisted_test_generation(&mut store);
            assert!(expected_document_id.is_none_or(|expected| expected == document_id));
            expected_document_id = Some(document_id);
            if first_branch_id.is_none() {
                first_branch_id = Some(branch_id);
            }
            let error = format!("terminal failure {index}");
            store
                .finish_generation(run_id, GenerationTerminalStatus::Failed, Some(error))
                .expect("persist terminal generation");
            runs.push(run_id);
        }
        let document_id = expected_document_id.expect("one exact document");
        let observed_run_id = runs[0];
        let observed_branch_id = first_branch_id.expect("first branch identity");
        let observed_run_id_text = observed_run_id.to_string();
        let first_page = store
            .branch_page(document_id, None, COMPLETION_SNAPSHOT_BRANCH_LIMIT)
            .expect("read bounded first page");
        assert!(first_page.has_more);
        assert!(
            first_page
                .branches
                .iter()
                .all(|branch| branch.run_id != observed_run_id)
        );
        let expected_cursor = first_page.next_cursor.expect("first-page cursor");

        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
        }
        let snapshot = completion_snapshot_for(
            &state,
            &project_id.to_string(),
            &session_id.to_string(),
            &document_id.to_string(),
            std::slice::from_ref(&observed_run_id_text),
        )
        .expect("recover observed terminal beyond first page");

        assert!(snapshot.active_operations.is_empty());
        assert!(snapshot.has_more);
        assert_eq!(
            snapshot.branches.len(),
            COMPLETION_SNAPSHOT_BRANCH_LIMIT + 1
        );
        let snapshot_cursor = snapshot.next_cursor.expect("snapshot cursor");
        assert_eq!(
            snapshot_cursor.sequence,
            expected_cursor.sequence.to_string()
        );
        assert_eq!(snapshot_cursor.run_id, expected_cursor.run_id.to_string());
        let observed = snapshot
            .branches
            .iter()
            .filter(|branch| branch.run_id == observed_run_id_text)
            .collect::<Vec<_>>();
        assert_eq!(observed.len(), 1);
        assert_eq!(observed[0].branch_id, observed_branch_id.to_string());
        assert_eq!(observed[0].status, "failed");
        assert_eq!(observed[0].error.as_deref(), Some("terminal failure 0"));
    }

    #[test]
    #[cfg(unix)]
    fn close_cancels_active_family_waits_for_terminal_release_and_replays() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Closing Novel");
        let mut store = initialize_project(&root, "Closing Novel".to_owned()).expect("initialize");
        let project_id = store.manifest().project_id;
        let session_id = CommandId::new();
        let (run_id, branch_id, document_id) = start_persisted_test_generation(&mut store);
        let state = Arc::new(PluginState::default());
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
            session.agency.set_automation_enabled(true);
        }
        let request_id = "close-active-family".to_owned();
        let (signal, cancelled) = std::sync::mpsc::channel();
        let cancellation = Arc::new(RecordingCancellation {
            branches: Mutex::new(Vec::new()),
            signal: Mutex::new(Some(signal)),
        });
        state
            .generations
            .register(loom_host::GenerationFamilyRegistration {
                identity: GenerationFamilyIdentity {
                    request_id: request_id.clone(),
                    project_id,
                    session_id,
                    document_id,
                },
                branches: vec![(run_id, branch_id)],
                cancellation: cancellation.clone(),
            })
            .expect("register active family");
        let _lifecycle = start_test_generation_lifecycle(&state.generation_lifecycle, &request_id);
        let completing_identity = GenerationFamilyIdentity {
            request_id: request_id.clone(),
            project_id,
            session_id,
            document_id,
        };
        let command_id = CommandId::new();
        let closing_state = Arc::clone(&state);
        let close = std::thread::spawn(move || {
            close_project_with_wait(
                &closing_state,
                project_id.to_string(),
                session_id.to_string(),
                command_id,
                PROJECT_CLOSE_GENERATION_WAIT,
            )
        });

        cancelled
            .recv_timeout(PROJECT_CLOSE_GENERATION_WAIT)
            .expect("close must request cancellation");
        assert!(
            !close.is_finished(),
            "close must remain pending while terminal evidence is absent"
        );
        persist_cancelled_test_generation_and_release(
            &state,
            &completing_identity,
            &[(run_id, branch_id)],
        );

        let receipt = close
            .join()
            .expect("close thread")
            .expect("close after cancellation terminalizes");
        assert_eq!(
            *cancellation.branches.lock().expect("cancelled branches"),
            vec![branch_id]
        );
        assert_eq!(receipt.command_id, command_id.to_string());
        assert_eq!(
            state.session.lock().expect("session lock").phase,
            SessionPhase::Closed
        );
        let reopened = ProjectStore::open(&root).expect("reopen closed project");
        assert_eq!(
            reopened
                .generation_terminal_count(run_id)
                .expect("count durable terminal"),
            1
        );
        drop(reopened);

        let replay = close_project_with_wait(
            &state,
            project_id.to_string(),
            session_id.to_string(),
            command_id,
            Duration::ZERO,
        )
        .expect("same close command replays");
        assert_eq!(replay.command_id, receipt.command_id);
        assert_eq!(replay.closed_at_unix_ms, receipt.closed_at_unix_ms);
    }

    #[test]
    #[cfg(unix)]
    fn close_timeout_is_bounded_and_leaves_session_revoked_for_exact_retry() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Slow Closing Novel");
        let store = initialize_project(&root, "Slow Closing Novel".to_owned()).expect("initialize");
        let project_id = store.manifest().project_id;
        let session_id = CommandId::new();
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
            session.agency.set_automation_enabled(true);
        }
        let run_id = GenerationRunId::new();
        let branch_id = BranchId::new();
        let cancellation = Arc::new(RecordingCancellation::default());
        state
            .generations
            .register(loom_host::GenerationFamilyRegistration {
                identity: GenerationFamilyIdentity {
                    request_id: "slow-close".to_owned(),
                    project_id,
                    session_id,
                    document_id: DocumentId::new(),
                },
                branches: vec![(run_id, branch_id)],
                cancellation: cancellation.clone(),
            })
            .expect("register active family");
        let error = close_project_with_wait(
            &state,
            project_id.to_string(),
            session_id.to_string(),
            CommandId::new(),
            Duration::ZERO,
        )
        .expect_err("zero wait must return a retryable bounded result");
        assert_eq!(error.code, "generation_cancellation_in_progress");
        assert!(error.retryable);
        let session = state.session.lock().expect("session lock");
        assert_eq!(session.phase, SessionPhase::Open);
        assert!(session.agency.focus_mode());
        assert!(!session.agency.automation_enabled());
        drop(session);
        assert_eq!(
            *cancellation.branches.lock().expect("cancelled branches"),
            vec![branch_id]
        );
        state
            .generations
            .complete_family("slow-close")
            .expect("release test family");
    }

    #[test]
    #[cfg(unix)]
    fn close_repairs_recorded_terminal_persistence_failure_before_releasing_store() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Persistence Repair Novel");
        let mut store =
            initialize_project(&root, "Persistence Repair Novel".to_owned()).expect("initialize");
        let project_id = store.manifest().project_id;
        let session_id = CommandId::new();
        let (run_id, branch_id, document_id) = start_persisted_test_generation(&mut store);
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
            session.agency.set_automation_enabled(true);
        }
        let request_id = "persistence-repair";
        state
            .generations
            .register(loom_host::GenerationFamilyRegistration {
                identity: GenerationFamilyIdentity {
                    request_id: request_id.to_owned(),
                    project_id,
                    session_id,
                    document_id,
                },
                branches: vec![(run_id, branch_id)],
                cancellation: Arc::new(RecordingCancellation::default()),
            })
            .expect("register failed-persistence family");
        let _lifecycle = start_test_generation_lifecycle(&state.generation_lifecycle, request_id);
        state
            .generations
            .mark_terminal_persistence_failure(request_id, "simulated SQLite interruption")
            .expect("record persistence failure");

        close_project_with_wait(
            &state,
            project_id.to_string(),
            session_id.to_string(),
            CommandId::new(),
            Duration::ZERO,
        )
        .expect("close repairs terminal before releasing project");
        assert_eq!(
            state.session.lock().expect("session lock").phase,
            SessionPhase::Closed
        );
        let reopened = ProjectStore::open(&root).expect("reopen repaired project");
        assert_eq!(
            reopened
                .generation_terminal_count(run_id)
                .expect("count repaired terminal"),
            1
        );
    }

    #[test]
    #[cfg(unix)]
    fn project_commands_reject_stale_session_and_cross_project_identity() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Bound Novel");
        let store = initialize_project(&root, "Bound Novel".to_owned()).expect("initialize");
        let project_id = store.manifest().project_id.to_string();
        let session_id = CommandId::new();
        let mut session = Session {
            phase: SessionPhase::Open,
            document_filesystem_watcher: None,
            store: Some(store),
            workspace: None,
            active_session_id: Some(session_id),
            agency: AgencyGate::default(),
            last_close: None,
        };

        assert!(require_bound_store(&mut session, &project_id, &session_id.to_string()).is_ok());
        let stale = require_bound_store(&mut session, &project_id, &CommandId::new().to_string())
            .expect_err("stale session must fail");
        assert_eq!(stale.code, "stale_project_session");
        let foreign = require_bound_store(
            &mut session,
            &loom_types::ProjectId::new().to_string(),
            &session_id.to_string(),
        )
        .expect_err("foreign project must fail");
        assert_eq!(foreign.code, "project_identity_mismatch");
    }

    #[test]
    #[cfg(unix)]
    fn attachment_ingest_requires_exact_session_and_returns_only_bounded_paths() {
        use base64::Engine as _;

        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Attachment Novel");
        let store = initialize_project(&root, "Attachment Novel".to_owned()).expect("initialize");
        let project_id = store.manifest().project_id.to_string();
        let session_id = CommandId::new();
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
        }
        let png = png_attachment_fixture(7);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);

        let stale_failure = ingest_image_attachment_for_session(
            &state,
            &project_id,
            &CommandId::new().to_string(),
            "image/png",
            &encoded,
        )
        .expect_err("stale session must fail before storage");
        assert_eq!(stale_failure.code, "stale_project_session");
        assert!(
            !root.join("assets").exists(),
            "stale request must not create asset storage"
        );

        let first = ingest_image_attachment_for_session(
            &state,
            &project_id,
            &session_id.to_string(),
            "image/png",
            &encoded,
        )
        .expect("first ingest");
        let second = ingest_image_attachment_for_session(
            &state,
            &project_id,
            &session_id.to_string(),
            "image/png",
            &encoded,
        )
        .expect("idempotent ingest");
        assert_eq!(first, second);
        assert!(first.relative_path.starts_with("assets/"));
        assert!(first.markdown_path.starts_with("../assets/"));
        assert!(!first.relative_path.starts_with('/'));
        assert!(
            !first
                .markdown_path
                .contains(&root.to_string_lossy().into_owned())
        );
        assert_eq!(
            std::fs::read(root.join(&first.relative_path)).expect("image"),
            png
        );

        let foreign = ingest_image_attachment_for_session(
            &state,
            &ProjectId::new().to_string(),
            &session_id.to_string(),
            "image/png",
            &encoded,
        )
        .expect_err("foreign project must fail");
        assert_eq!(foreign.code, "project_identity_mismatch");
    }

    #[test]
    #[cfg(unix)]
    fn attachment_ingest_releases_session_lock_during_bounded_storage_and_revalidates() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Attachment Contention");
        let store =
            initialize_project(&root, "Attachment Contention".to_owned()).expect("initialize");
        let expected_root = store.root().to_path_buf();
        let project_id = store.manifest().project_id.to_string();
        let session_id = CommandId::new();
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
        }

        let failure = ingest_image_attachment_for_session_with(
            &state,
            &project_id,
            &session_id.to_string(),
            "image/png",
            "fixture",
            |observed_root, _, _| {
                assert_eq!(observed_root, expected_root);
                let mut session = state
                    .session
                    .try_lock()
                    .expect("bounded image storage must not hold the session lock");
                session.active_session_id = Some(CommandId::new());
                drop(session);
                assert!(
                    state.application.try_lock().is_err(),
                    "application lifecycle admission remains reserved until storage settles"
                );
                Ok(StoredImageAsset {
                    relative_path: format!("assets/{}.png", "a".repeat(64)),
                    markdown_path: format!("../assets/{}.png", "a".repeat(64)),
                    media_type: "image/png".to_owned(),
                    byte_count: 1,
                    sha256: "a".repeat(64),
                })
            },
        )
        .expect_err("revoked session cannot receive the stored asset");
        assert_eq!(failure.code, "stale_project_session");
    }

    #[test]
    #[cfg(unix)]
    fn asset_read_releases_session_lock_and_revalidates_authority() {
        let temporary = tempfile::tempdir().expect("temporary parent");
        let root = temporary.path().join("Asset Read Authority");
        let mut store =
            initialize_project(&root, "Asset Read Authority".to_owned()).expect("initialize");
        store
            .create_document_if_absent(
                "picture.md",
                DocumentContent::Prose(format!("![Image](../assets/{}.png)", "a".repeat(64))),
                "fixture",
            )
            .unwrap();
        let document_id = store.read_document("picture.md").unwrap().document_id;
        let project_id = store.manifest().project_id;
        let expected_root = store.root().to_path_buf();
        let session_id = CommandId::new();
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store);
            session.active_session_id = Some(session_id);
        }
        let request = LoomAssetRequest {
            project_id,
            session_id,
            document_id,
            file_name: format!("{}.png", "a".repeat(64)),
        };

        let asset =
            read_authorized_loom_asset_with(&state, &request, |observed_root, file_name| {
                let session = state
                    .session
                    .try_lock()
                    .expect("asset reader must not hold the session lock");
                assert_eq!(session.phase, SessionPhase::Open);
                assert_eq!(observed_root, expected_root);
                assert_eq!(file_name, request.file_name);
                drop(session);
                Ok(LoadedImageAsset {
                    bytes: vec![1, 2, 3],
                    media_type: "image/png",
                })
            })
            .expect("unchanged authority returns the loaded asset");
        assert_eq!(asset.bytes, vec![1, 2, 3]);

        let revoked = read_authorized_loom_asset_with(&state, &request, |_, _| {
            let mut session = state
                .session
                .try_lock()
                .expect("asset reader must be able to revoke session authority");
            session.active_session_id = Some(CommandId::new());
            drop(session);
            Ok(LoadedImageAsset {
                bytes: vec![4, 5, 6],
                media_type: "image/png",
            })
        });
        assert_eq!(revoked, Err(LoomAssetReadFailure::NotFound));
    }

    #[test]
    #[allow(clippy::too_many_lines)]
    #[cfg(unix)]
    fn asset_protocol_authority_is_exact_across_close_switch_and_reopen() {
        use base64::Engine as _;

        fn request(uri: &str, method: http::Method) -> http::Request<Vec<u8>> {
            http::Request::builder()
                .method(method)
                .uri(uri)
                .body(Vec::new())
                .expect("asset protocol request")
        }

        let temporary = tempfile::tempdir().expect("temporary parent");
        let root_a = temporary.path().join("Project A");
        let store_a = initialize_project(&root_a, "Project A".to_owned()).expect("project A");
        let project_a = store_a.manifest().project_id;
        let session_a = CommandId::new();
        let state = PluginState::default();
        {
            let mut session = state.session.lock().expect("session lock");
            session.phase = SessionPhase::Open;
            session.store = Some(store_a);
            session.active_session_id = Some(session_a);
        }

        let png = png_attachment_fixture(9);
        let encoded = base64::engine::general_purpose::STANDARD.encode(&png);
        let stored = ingest_image_attachment_for_session(
            &state,
            &project_a.to_string(),
            &session_a.to_string(),
            "image/png",
            &encoded,
        )
        .expect("store project A image");
        let file_name = Path::new(&stored.relative_path)
            .file_name()
            .and_then(std::ffi::OsStr::to_str)
            .expect("asset file name");
        let document_id = {
            let mut session = state.session.lock().unwrap();
            let store = session.store.as_mut().unwrap();
            store
                .create_document_if_absent(
                    "picture.md",
                    DocumentContent::Prose(format!("![Image]({})", stored.markdown_path)),
                    "fixture",
                )
                .unwrap();
            store.read_document("picture.md").unwrap().document_id
        };
        let token_a =
            loom_asset_token(project_a, session_a, document_id, file_name).expect("asset token");
        let mac_uri_a = format!("loom-asset://localhost/{token_a}");
        let windows_uri_a = format!("http://loom-asset.localhost/{token_a}");

        let first =
            loom_asset_protocol_response(&state, "main", &request(&mac_uri_a, http::Method::GET));
        assert_eq!(first.status(), http::StatusCode::OK);
        assert_eq!(first.body(), &png);
        assert_eq!(first.headers()[http::header::CONTENT_TYPE], "image/png");
        assert_eq!(
            first.headers()[http::header::CONTENT_LENGTH],
            png.len().to_string()
        );
        assert_eq!(first.headers()[http::header::CACHE_CONTROL], "no-store");
        assert_eq!(first.headers()["x-content-type-options"], "nosniff");

        let windows_head = loom_asset_protocol_response(
            &state,
            "main",
            &request(&windows_uri_a, http::Method::HEAD),
        );
        assert_eq!(windows_head.status(), http::StatusCode::OK);
        assert!(windows_head.body().is_empty());
        assert_eq!(
            windows_head.headers()[http::header::CONTENT_LENGTH],
            png.len().to_string()
        );

        assert_eq!(
            loom_asset_protocol_response(
                &state,
                "auxiliary",
                &request(&mac_uri_a, http::Method::GET),
            )
            .status(),
            http::StatusCode::FORBIDDEN
        );
        let ranged = http::Request::builder()
            .method(http::Method::GET)
            .uri(&mac_uri_a)
            .header(http::header::RANGE, "bytes=0-1")
            .body(Vec::new())
            .expect("range request");
        let ranged = loom_asset_protocol_response(&state, "main", &ranged);
        assert_eq!(ranged.status(), http::StatusCode::PARTIAL_CONTENT);
        assert_eq!(ranged.body(), &png[..2]);
        assert_eq!(
            ranged.headers()[http::header::CONTENT_RANGE],
            format!("bytes 0-1/{}", png.len())
        );
        assert_eq!(ranged.headers()[http::header::ACCEPT_RANGES], "bytes");
        assert_eq!(
            loom_asset_protocol_response(&state, "main", &request(&mac_uri_a, http::Method::POST),)
                .status(),
            http::StatusCode::METHOD_NOT_ALLOWED
        );

        close_project_with_wait(
            &state,
            project_a.to_string(),
            session_a.to_string(),
            CommandId::new(),
            Duration::ZERO,
        )
        .expect("close project A");
        assert_eq!(
            loom_asset_protocol_response(&state, "main", &request(&mac_uri_a, http::Method::GET),)
                .status(),
            http::StatusCode::NOT_FOUND
        );

        let root_b = temporary.path().join("Project B");
        let store_b = initialize_project(&root_b, "Project B".to_owned()).expect("project B");
        let project_b = store_b.manifest().project_id;
        let snapshot_b = reserve_project_choice(&state)
            .expect("reserve project B open")
            .finish_without_document_filesystem_watcher(Ok(store_b))
            .expect("open project B");
        let session_b = snapshot_b
            .session_id
            .parse::<CommandId>()
            .expect("project B session");
        assert_eq!(
            loom_asset_protocol_response(&state, "main", &request(&mac_uri_a, http::Method::GET),)
                .status(),
            http::StatusCode::NOT_FOUND,
            "switching projects must not accumulate project A authority"
        );
        close_project_with_wait(
            &state,
            project_b.to_string(),
            session_b.to_string(),
            CommandId::new(),
            Duration::ZERO,
        )
        .expect("close project B");

        // A fresh plugin state models process relaunch: no prior filesystem
        // scope or in-memory admission can help this read succeed.
        let relaunched_state = PluginState::default();
        let reopened_a = ProjectStore::open(&root_a).expect("reopen project A from disk");
        let snapshot_a2 = reserve_project_choice(&relaunched_state)
            .expect("reserve project A reopen")
            .finish_without_document_filesystem_watcher(Ok(reopened_a))
            .expect("reopen project A");
        let session_a2 = snapshot_a2
            .session_id
            .parse::<CommandId>()
            .expect("new project A session");
        assert_ne!(session_a2, session_a);
        assert_eq!(
            loom_asset_protocol_response(
                &relaunched_state,
                "main",
                &request(&mac_uri_a, http::Method::GET),
            )
            .status(),
            http::StatusCode::NOT_FOUND,
            "the old project A session token stays revoked after reopen"
        );
        let token_a2 =
            loom_asset_token(project_a, session_a2, document_id, file_name).expect("reopen token");
        let reopened_response = loom_asset_protocol_response(
            &relaunched_state,
            "main",
            &request(
                &format!("loom-asset://localhost/{token_a2}"),
                http::Method::GET,
            ),
        );
        assert_eq!(reopened_response.status(), http::StatusCode::OK);
        assert_eq!(reopened_response.body(), &png);
    }

    #[test]
    fn asset_protocol_parser_rejects_noncanonical_tokens_origins_and_paths() {
        let project_id = ProjectId::new();
        let session_id = CommandId::new();
        let document_id = DocumentId::new();
        let file_name = format!("{}.png", "a".repeat(64));
        let token = loom_asset_token(project_id, session_id, document_id, &file_name)
            .expect("canonical token");
        let mac_uri = format!("loom-asset://localhost/{token}")
            .parse::<http::Uri>()
            .expect("mac URI");
        let windows_uri = format!("http://loom-asset.localhost/{token}")
            .parse::<http::Uri>()
            .expect("Windows URI");
        assert_eq!(
            parse_loom_asset_uri(&mac_uri),
            parse_loom_asset_uri(&windows_uri)
        );
        for rejected in [
            format!("https://loom-asset.localhost/{token}"),
            format!("loom-asset://not-localhost/{token}"),
            format!("loom-asset://localhost/{token}?cache=1"),
            format!("loom-asset://localhost/{token}/extra"),
            format!("loom-asset://localhost/%25{token}"),
            format!("loom-asset://localhost/{project_id}/{session_id}/{file_name}"),
            format!("loom-asset://localhost/v1-{project_id}-{session_id}-../{file_name}"),
            format!("loom-asset://localhost/V3-{project_id}-{session_id}-{file_name}"),
            format!(
                "loom-asset://localhost/v1-{}-{session_id}-{file_name}",
                project_id.to_string().to_ascii_lowercase()
            ),
        ] {
            let uri = rejected
                .parse::<http::Uri>()
                .expect("syntactically valid URI");
            assert_eq!(parse_loom_asset_uri(&uri), None, "accepted {rejected}");
        }
    }

    #[test]
    #[cfg(unix)]
    fn inline_media_authority_requires_current_document_membership_and_session() {
        use sha2::Digest as _;
        let mut fixture = document_action_fixture();
        let source = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/native.png");
        let attachment = import_context_attachment_path(&fixture.root, &source).expect("import");
        fixture
            .store
            .save_document(
                INITIAL_DOCUMENT,
                DocumentContent::Prose(attachment.media_markdown.expect("image Markdown")),
                "insert image",
            )
            .expect("save image");
        let state = PluginState::default();
        let request = LoomContextMediaRequest {
            project_id: fixture.store.manifest().project_id,
            session_id: CommandId::new(),
            document_id: fixture.identity.document,
            attachment_id: attachment.id,
            media_sha256: format!(
                "{:x}",
                sha2::Sha256::digest(std::fs::read(&source).expect("fixture bytes"))
            ),
        };
        {
            let mut session = state.session.lock().expect("session");
            session.phase = SessionPhase::Open;
            session.active_session_id = Some(request.session_id);
            session.store = Some(fixture.store);
        }
        assert_eq!(
            read_authorized_context_media(&state, &request)
                .expect("selected image")
                .bytes,
            std::fs::read(&source).expect("fixture bytes"),
        );
        let other_document = LoomContextMediaRequest {
            document_id: DocumentId::new(),
            ..request.clone()
        };
        assert!(matches!(
            read_authorized_context_media(&state, &other_document),
            Err(LoomAssetReadFailure::NotFound)
        ));
        let other_session = LoomContextMediaRequest {
            session_id: CommandId::new(),
            ..request.clone()
        };
        assert!(matches!(
            read_authorized_context_media(&state, &other_session),
            Err(LoomAssetReadFailure::NotFound)
        ));
        state
            .session
            .lock()
            .expect("session")
            .store
            .as_mut()
            .expect("store")
            .save_document(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("image removed\n".to_owned()),
                "remove image",
            )
            .expect("save removal");
        assert!(matches!(
            read_authorized_context_media(&state, &request),
            Err(LoomAssetReadFailure::NotFound)
        ));
    }

    #[test]
    fn context_media_protocol_token_binds_every_authority_dimension() {
        let project_id = ProjectId::new();
        let session_id = CommandId::new();
        let document_id = DocumentId::new();
        let attachment_id = "a".repeat(64);
        let media_sha256 = "b".repeat(64);
        let token = loom_context_media_token(
            project_id,
            session_id,
            document_id,
            &attachment_id,
            &media_sha256,
        )
        .expect("canonical context media token");
        let uri = format!("loom-asset://localhost/{token}")
            .parse::<http::Uri>()
            .expect("context media URI");
        assert_eq!(
            parse_loom_context_media_uri(&uri),
            Some(LoomContextMediaRequest {
                project_id,
                session_id,
                document_id,
                attachment_id: attachment_id.clone(),
                media_sha256: media_sha256.clone(),
            })
        );
        let tampered = format!(
            "loom-asset://localhost/v2-{project_id}-{session_id}-{document_id}-{attachment_id}-{}",
            "B".repeat(64)
        )
        .parse::<http::Uri>()
        .expect("syntactically valid tampered URI");
        assert_eq!(parse_loom_context_media_uri(&tampered), None);
    }

    #[test]
    fn asset_protocol_accepts_only_one_satisfiable_byte_range() {
        assert_eq!(parse_single_byte_range("bytes=2-4", 10), Some((2, 4)));
        assert_eq!(parse_single_byte_range("bytes=8-", 10), Some((8, 9)));
        assert_eq!(parse_single_byte_range("bytes=-3", 10), Some((7, 9)));
        assert_eq!(parse_single_byte_range("bytes=2-99", 10), Some((2, 9)));
        for invalid in [
            "bytes=",
            "bytes=-0",
            "bytes=10-11",
            "bytes=7-2",
            "bytes=0-1,4-5",
            "items=0-1",
        ] {
            assert_eq!(parse_single_byte_range(invalid, 10), None, "{invalid}");
        }
    }

    #[test]
    fn checkpoint_draft_version_preserves_decimal_u64_and_allows_lost_first_reply() {
        let first = parse_checkpoint_draft_version(Some("0".to_owned()))
            .expect("parse lost first acknowledgement")
            .expect("draft version");
        assert_eq!(first, 0);

        let maximum = parse_checkpoint_draft_version(Some(u64::MAX.to_string()))
            .expect("parse maximum u64")
            .expect("maximum version");
        assert_eq!(maximum, u64::MAX);
        assert!(parse_checkpoint_draft_version(Some("-1".to_owned())).is_err());
        assert_eq!(
            parse_checkpoint_draft_version(None).expect("no draft claim"),
            None
        );
    }

    #[test]
    #[cfg(unix)]
    fn project_summary_keeps_active_identity_across_external_change_and_omits_deletion() {
        let fixture = ReconciliationFixture::new("one two\n");
        fixture.set_external("one two three\n");

        let changed = snapshot_for(&fixture.store, CommandId::new()).expect("changed snapshot");
        let summary = &changed.documents[0];
        assert_eq!(
            summary.active_blob_id.as_deref(),
            Some(fixture.base.blob_id.to_string().as_str())
        );
        assert_eq!(
            summary.revision_id.as_deref(),
            Some(fixture.base.revision_id.to_string().as_str())
        );
        assert_eq!(summary.word_count, 3);
        assert!(summary.externally_modified);
        let serialized = serde_json::to_value(summary).expect("serialize document summary");
        assert_eq!(
            serialized
                .get("active_blob_id")
                .and_then(|value| value.as_str()),
            Some(fixture.base.blob_id.to_string().as_str())
        );
        assert!(serialized.get("activeBlobId").is_none());

        std::fs::remove_file(fixture.store.root().join(INITIAL_DOCUMENT))
            .expect("delete visible document");
        let deleted = snapshot_for(&fixture.store, CommandId::new()).expect("deleted snapshot");
        assert!(deleted.documents.is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn reconciliation_preview_returns_exact_authored_inputs_and_bound_hashes() {
        let fixture = ReconciliationFixture::new("alpha\nmiddle\nomega\n");
        let external_visible = "alpha\r\nmiddle\r\nOMEGA\r\n";
        let external_visible_blob_id = fixture.set_external(external_visible);

        let preview = reconciliation_preview_for_store(
            &fixture.store,
            fixture.preview_request(Some("ALPHA\nmiddle\nomega\n")),
        )
        .expect("preview non-overlapping edits");

        assert_eq!(preview.project_id, fixture.project_id);
        assert_eq!(preview.session_id, fixture.session_id);
        assert_eq!(preview.document_id, fixture.base.document_id.to_string());
        assert_eq!(
            preview.active_revision_id,
            fixture.base.revision_id.to_string()
        );
        assert_eq!(preview.base_blob_id, fixture.base.blob_id.to_string());
        assert_eq!(preview.base_text, "alpha\nmiddle\nomega\n");
        assert_eq!(preview.app_text, "ALPHA\nmiddle\nomega\n");
        assert_eq!(preview.external_visible_text, external_visible);
        assert_eq!(preview.external_text, external_visible);
        assert_eq!(
            preview.external_visible_blob_id,
            external_visible_blob_id.to_string()
        );
        assert_eq!(
            preview.external_blob_id,
            BlobId::digest(preview.external_text.as_bytes()).to_string()
        );
        assert_eq!(preview.app_source, ReconciliationAppSource::Caller);
        assert_eq!(preview.draft_version, None);
        assert_eq!(
            preview.outcome,
            MergeOutcome::Merged {
                content: "ALPHA\r\nmiddle\r\nOMEGA\r\n".to_owned()
            }
        );
        let serialized = serde_json::to_value(&preview).expect("serialize preview contract");
        assert_eq!(
            serialized
                .get("project_id")
                .and_then(|value| value.as_str()),
            Some(fixture.project_id.as_str())
        );
        assert_eq!(
            serialized
                .get("app_source")
                .and_then(|value| value.as_str()),
            Some("caller")
        );
        assert!(serialized.get("projectId").is_none());
        assert!(serialized.get("appSource").is_none());
    }

    #[test]
    #[cfg(unix)]
    fn reconciliation_preview_rejects_deleted_hybrid_and_unbound_inputs() {
        let fixture = ReconciliationFixture::new("bound base\n");
        fixture.set_external("bound external\n");

        let mut wrong_revision = fixture.preview_request(None);
        wrong_revision.expected_revision_id = RevisionId::new();
        assert_eq!(
            reconciliation_preview_for_store(&fixture.store, wrong_revision)
                .expect_err("wrong revision must fail")
                .code,
            "source_revision_conflict"
        );

        let mut unsafe_path = fixture.preview_request(None);
        unsafe_path.relative_path = "../outside.md".to_owned();
        assert_eq!(
            reconciliation_preview_for_store(&fixture.store, unsafe_path)
                .expect_err("path authority must not expand")
                .code,
            "unsafe_relative_path"
        );

        std::fs::remove_file(fixture.store.root().join(INITIAL_DOCUMENT))
            .expect("delete external document");
        assert_eq!(
            reconciliation_preview_for_store(&fixture.store, fixture.preview_request(None))
                .expect_err("deleted external document must fail")
                .code,
            "external_file_deleted"
        );

        let temporary = tempfile::tempdir().expect("hybrid project parent");
        let root = temporary.path().join("Hybrid Novel");
        let mut store = initialize_project(&root, "Hybrid Novel".to_owned()).expect("initialize");
        store
            .create_document_if_absent(
                "manuscript/mixed.md",
                DocumentContent::Hybrid(vec![loom_document::HybridBlock {
                    kind: loom_document::HybridBlockKind::Prose,
                    text: "mixed base\n".to_owned(),
                }]),
                "create hybrid fixture",
            )
            .expect("create hybrid document");
        let hybrid = store
            .read_document("manuscript/mixed.md")
            .expect("read hybrid document");
        std::fs::write(root.join("manuscript/mixed.md"), "mixed external\n")
            .expect("write hybrid external edit");
        let project_id = store.manifest().project_id.to_string();
        let error = reconciliation_preview_for_store(
            &store,
            PreviewRequest {
                project_id,
                session_id: CommandId::new().to_string(),
                document_id: hybrid.document_id.to_string(),
                relative_path: "manuscript/mixed.md".to_owned(),
                expected_revision_id: hybrid.revision_id,
                expected_base_blob_id: hybrid.blob_id,
                app_text: None,
            },
        )
        .expect_err("hybrid reconciliation must fail closed");
        assert_eq!(error.code, "hybrid_reconciliation_unsupported");
    }

    #[test]
    #[cfg(unix)]
    fn preview_uses_current_draft_and_reports_conflicts_without_writing() {
        let mut fixture = ReconciliationFixture::new("dawn over water\n");
        let draft = fixture
            .store
            .upsert_transient_draft(
                INITIAL_DOCUMENT,
                fixture.base.revision_id,
                0,
                DocumentContent::Prose("winter over water\n".to_owned()),
            )
            .expect("write current draft")
            .draft;
        let external = "summer over water\n";
        fixture.set_external(external);

        let preview =
            reconciliation_preview_for_store(&fixture.store, fixture.preview_request(None))
                .expect("preview competing edits");

        assert_eq!(preview.app_source, ReconciliationAppSource::TransientDraft);
        assert_eq!(preview.draft_version, Some(draft.version.to_string()));
        assert!(matches!(
            preview.outcome,
            MergeOutcome::Conflict { ref conflicts } if !conflicts.is_empty()
        ));
        assert_eq!(
            std::fs::read_to_string(fixture.store.root().join(INITIAL_DOCUMENT))
                .expect("read untouched external file"),
            external
        );
        assert_eq!(
            fixture
                .store
                .reconciliation_snapshot(INITIAL_DOCUMENT)
                .expect("snapshot after preview")
                .active_revision_id,
            fixture.base.revision_id
        );
        assert_eq!(
            fixture
                .store
                .load_transient_draft(INITIAL_DOCUMENT)
                .expect("load draft after preview")
                .expect("draft remains")
                .version,
            draft.version
        );
    }

    #[test]
    #[cfg(unix)]
    fn preview_rejects_a_draft_from_an_old_active_revision() {
        let mut fixture = ReconciliationFixture::new("first base\n");
        fixture
            .store
            .upsert_transient_draft(
                INITIAL_DOCUMENT,
                fixture.base.revision_id,
                0,
                DocumentContent::Prose("old-source draft\n".to_owned()),
            )
            .expect("write draft");
        fixture
            .store
            .save_document_if_source(
                INITIAL_DOCUMENT,
                DocumentContent::Prose("new active base\n".to_owned()),
                "advance active revision",
                fixture.base.revision_id,
                fixture.base.blob_id,
            )
            .expect("advance revision without clearing draft");
        fixture.base = fixture
            .store
            .read_document(INITIAL_DOCUMENT)
            .expect("load new active revision");
        fixture.set_external("external against new base\n");

        let error = reconciliation_preview_for_store(&fixture.store, fixture.preview_request(None))
            .expect_err("stale draft must block reconciliation preview");

        assert_eq!(error.code, "stale_transient_draft");
    }

    #[test]
    #[cfg(unix)]
    fn reconciliation_apply_is_replay_safe_and_never_clears_the_draft() {
        let mut fixture = ReconciliationFixture::new("base manuscript\n");
        let draft = fixture
            .store
            .upsert_transient_draft(
                INITIAL_DOCUMENT,
                fixture.base.revision_id,
                0,
                DocumentContent::Prose("recoverable app draft\n".to_owned()),
            )
            .expect("write recoverable draft")
            .draft;
        let external_blob_id = fixture.set_external("external manuscript\n");
        let command_id = CommandId::new();
        let wrong_hash_request = fixture.apply_request(
            BlobId::digest(b"not the external document"),
            "author resolved manuscript\n",
            CommandId::new(),
        );
        let wrong_hash = reconcile_apply_for_store(&mut fixture.store, wrong_hash_request)
            .expect_err("apply must bind the exact external visible hash");
        assert_eq!(wrong_hash.code, "external_file_conflict");
        assert_eq!(
            std::fs::read_to_string(fixture.store.root().join(INITIAL_DOCUMENT))
                .expect("read external file after rejected apply"),
            "external manuscript\n"
        );

        let first_request =
            fixture.apply_request(external_blob_id, "author resolved manuscript\n", command_id);
        let first = reconcile_apply_for_store(&mut fixture.store, first_request)
            .expect("apply explicit resolution");

        assert_eq!(first.command_kind, "reconcile_external");
        assert!(!first.replayed);
        assert_eq!(
            first.visible_projection,
            Some(VisibleProjectionState::Applied)
        );
        assert_eq!(
            fixture
                .store
                .read_document(INITIAL_DOCUMENT)
                .expect("read reconciled document")
                .text,
            "author resolved manuscript\n"
        );
        assert_eq!(
            fixture
                .store
                .load_transient_draft(INITIAL_DOCUMENT)
                .expect("load preserved draft")
                .expect("draft must remain explicit")
                .version,
            draft.version
        );

        let replay_request =
            fixture.apply_request(external_blob_id, "author resolved manuscript\n", command_id);
        let replay = reconcile_apply_for_store(&mut fixture.store, replay_request)
            .expect("replay a committed apply after a lost reply");
        assert!(replay.replayed);
        assert_eq!(
            replay.visible_projection,
            Some(VisibleProjectionState::Applied)
        );
        assert_eq!(replay.result_revision_id, first.result_revision_id);
        assert_eq!(replay.result_blob_id, first.result_blob_id);
        assert_eq!(
            fixture
                .store
                .load_transient_draft(INITIAL_DOCUMENT)
                .expect("load draft after replay")
                .expect("replay must not clear draft")
                .version,
            draft.version
        );
    }

    #[test]
    fn receipt_json_exposes_pending_projection_without_discarding_semantic_identity() {
        let receipt = Receipt {
            command_id: "01COMMAND".into(),
            command_kind: "checkpoint".into(),
            project_id: "01PROJECT".into(),
            schema_version: 4,
            source_revision_id: Some("01SOURCE".into()),
            result_revision_id: Some("01RESULT".into()),
            result_blob_id: Some("abc123".into()),
            request_fingerprint: Some("def456".into()),
            replayed: false,
            visible_projection: Some(VisibleProjectionState::PendingConflict {
                outbox_id: 17,
                relative_path: "manuscript/001-opening.md".into(),
            }),
            artifact_ids: vec!["01ARTIFACT".into()],
            completed_at_unix_ms: 42,
        };

        let value = serde_json::to_value(receipt).expect("serialize IPC receipt");
        assert_eq!(value["result_revision_id"], "01RESULT");
        assert_eq!(value["visible_projection"]["status"], "pending_conflict");
        assert_eq!(value["visible_projection"]["outbox_id"], 17);
        assert_eq!(
            value["visible_projection"]["relative_path"],
            "manuscript/001-opening.md"
        );
    }

    mod tauri016_persistence {
        use super::*;
        use loom_store::StoreError;

        struct Fixture {
            app: tauri::App<tauri::test::MockRuntime>,
            identity: GenerationFamilyIdentity,
            runs: Vec<(GenerationRunId, BranchId)>,
            lease: loom_host::GenerationOperationLease,
            root: PathBuf,
            _temporary: tempfile::TempDir,
        }

        impl Fixture {
            fn new(branches: usize) -> Self {
                let temporary = tempfile::tempdir().expect("owned fixture directory");
                let root = temporary.path().join("Persistence Outcome");
                let mut store = initialize_project(&root, "Persistence Outcome".to_owned())
                    .expect("initialize owned fixture");
                let project_id = store.manifest().project_id;
                let session_id = CommandId::new();
                let mut runs = Vec::new();
                let mut document_id = None;
                for _ in 0..branches {
                    let (run_id, branch_id, document) = start_persisted_test_generation(&mut store);
                    if let Some(previous) = document_id {
                        assert_eq!(previous, document);
                    }
                    document_id = Some(document);
                    runs.push((run_id, branch_id));
                }
                let identity = GenerationFamilyIdentity {
                    request_id: CommandId::new().to_string(),
                    project_id,
                    session_id,
                    document_id: document_id.expect("at least one fixture branch"),
                };
                let state = PluginState::default();
                {
                    let mut session = state.session.lock().expect("session lock");
                    session.phase = SessionPhase::Open;
                    session.store = Some(store);
                    session.active_session_id = Some(session_id);
                }
                state
                    .generations
                    .register(loom_host::GenerationFamilyRegistration {
                        identity: identity.clone(),
                        branches: runs.clone(),
                        cancellation: Arc::new(RecordingCancellation::default()),
                    })
                    .expect("register actual family");
                let lease = start_test_generation_lifecycle(
                    &state.generation_lifecycle,
                    &identity.request_id,
                );
                let app = tauri::test::mock_builder()
                    .manage(state)
                    .build(tauri::test::mock_context(tauri::test::noop_assets()))
                    .expect("build existing Tauri fixture runtime");
                assert!(matches!(
                    *app.state::<PluginState>().model.lock().expect("model lock"),
                    ModelRegistry::Empty
                ));
                Self {
                    app,
                    identity,
                    runs,
                    lease,
                    root,
                    _temporary: temporary,
                }
            }

            fn state(&self) -> State<'_, PluginState> {
                self.app.state::<PluginState>()
            }

            fn terminal_insert_fault(&self, enabled: bool) {
                let connection = rusqlite::Connection::open(self.root.join(".loom/loom.sqlite3"))
                    .expect("open only the owned fixture database");
                if enabled {
                    connection
                        .execute_batch(
                            "CREATE TRIGGER owned_terminal_fault
                             BEFORE INSERT ON generation_terminals
                             BEGIN SELECT RAISE(ABORT, 'owned terminal insertion failure'); END;",
                        )
                        .expect("install bounded terminal-write fault");
                } else {
                    connection
                        .execute_batch("DROP TRIGGER owned_terminal_fault")
                        .expect("retire only the owned fixture fault");
                }
            }

            fn persist(
                &self,
                index: usize,
                status: GenerationTerminalStatus,
                bytes: &[u8],
            ) -> Result<(), StoreError> {
                let state = self.state();
                let mut session = state.session.lock().expect("session lock");
                let store = session.store.as_mut().expect("leased fixture Store");
                let raw_event_stream_blob_id = store.store_provenance_blob(b"[]")?;
                let token_trace = loom_types::TokenTrace {
                    generated_token_ids: Vec::new(),
                    observations: Vec::new(),
                    raw_event_stream_blob_id,
                    provenance: None,
                };
                let run_id = self.runs[index].0;
                if status == GenerationTerminalStatus::Completed {
                    // Diagnostic fixture data is never native or strict research evidence.
                    store
                        .finish_unverified_generation_candidate_for_diagnostics(
                            run_id,
                            TerminalCandidateInput {
                                output_bytes: bytes.to_vec(),
                                token_trace,
                            },
                        )
                        .map(|_| ())
                } else {
                    store
                        .finish_generation_with_evidence(
                            run_id,
                            TerminalGenerationInput {
                                status,
                                error: (status == GenerationTerminalStatus::Failed)
                                    .then(|| "owned selected failure".to_owned()),
                                evidence: TerminalEvidenceInput {
                                    partial_output_bytes: bytes.to_vec(),
                                    token_trace,
                                },
                            },
                        )
                        .map(|_| ())
                }
            }

            fn evidence(&self, index: usize) -> loom_store::StoredGenerationTerminalEvidence {
                self.state()
                    .session
                    .lock()
                    .expect("session lock")
                    .store
                    .as_ref()
                    .expect("leased fixture Store")
                    .generation_terminal_evidence(self.runs[index].0)
                    .expect("load actual durable terminal evidence")
                    .expect("one durable terminal evidence object")
            }

            fn finish(&self, persistence: Result<(), IpcFailure>, class: GenerationTerminalClass) {
                finish_desktop_generation_persistence(
                    self.app.handle(),
                    &self.state(),
                    &self.identity,
                    &self.runs,
                    persistence,
                    class,
                );
            }

            fn assert_released(&self, class: GenerationTerminalClass) {
                let state = self.state();
                let snapshot = state
                    .generation_lifecycle
                    .snapshot(&self.lease)
                    .expect("observe public operation lease")
                    .expect("retained final snapshot");
                assert_eq!(snapshot.phase, GenerationOperationPhase::Released);
                assert_eq!(snapshot.authoritative_terminal, snapshot.final_projection);
                assert_eq!(
                    snapshot
                        .authoritative_terminal
                        .expect("selected terminal")
                        .class,
                    class
                );
                assert_eq!(
                    state
                        .generation_lifecycle
                        .active_count()
                        .expect("active count"),
                    0
                );
                assert!(
                    state
                        .generations
                        .route_for_run(self.runs[0].0)
                        .expect("observe public route")
                        .is_none()
                );
            }
        }

        #[test]
        fn failed_persistence_releases_failed_family() {
            let fixture = Fixture::new(1);
            fixture.terminal_insert_fault(true);
            let error = fixture
                .persist(
                    0,
                    GenerationTerminalStatus::Completed,
                    b"owned diagnostic output",
                )
                .expect_err("real candidate persistence must reach the injected SQLite fault");
            assert!(
                error
                    .to_string()
                    .contains("owned terminal insertion failure")
            );
            fixture.terminal_insert_fault(false);
            fixture.finish(
                Err(IpcFailure::store(error)),
                GenerationTerminalClass::Completed,
            );

            let durable = fixture.evidence(0);
            assert_eq!(durable.evidence.status, GenerationTerminalStatus::Failed);
            assert_eq!(durable.evidence.candidate_id, None);
            fixture.assert_released(GenerationTerminalClass::Failed);
            assert_eq!(
                std::fs::read(fixture.root.join(INITIAL_DOCUMENT)).unwrap(),
                b"Once "
            );
        }

        #[test]
        fn success_preserves_completed_cancelled_and_failed_outcomes() {
            for (status, class) in [
                (
                    GenerationTerminalStatus::Completed,
                    GenerationTerminalClass::Completed,
                ),
                (
                    GenerationTerminalStatus::Cancelled,
                    GenerationTerminalClass::Cancelled,
                ),
                (
                    GenerationTerminalStatus::Failed,
                    GenerationTerminalClass::Failed,
                ),
            ] {
                let fixture = Fixture::new(1);
                fixture
                    .persist(0, status, b"owned exact evidence")
                    .expect("persist selected outcome");
                let before = fixture.evidence(0);
                fixture.finish(Ok(()), class);
                assert_eq!(fixture.evidence(0), before);
                assert_eq!(before.output_bytes, b"owned exact evidence");
                assert_eq!(before.evidence.status, status);
                fixture.assert_released(class);
                if let Some(candidate_id) = before.evidence.candidate_id {
                    let state = fixture.state();
                    let mut session = state.session.lock().expect("session lock");
                    let store = session.store.as_mut().expect("leased fixture Store");
                    let source = store
                        .read_document(INITIAL_DOCUMENT)
                        .expect("actual source");
                    assert!(matches!(
                        store.promote_candidate(loom_types::PromoteCandidateCommand {
                            candidate_id,
                            expected_source_revision_id: source.revision_id,
                            expected_visible_blob_id: source.blob_id,
                        }),
                        Err(StoreError::LegacyCandidateNotAdmitted)
                    ));
                }
            }
        }

        #[test]
        fn failed_persistence_preserves_durable_completed_or_cancelled_sibling() {
            for (status, selected_class) in [
                (
                    GenerationTerminalStatus::Completed,
                    GenerationTerminalClass::Completed,
                ),
                (
                    GenerationTerminalStatus::Cancelled,
                    GenerationTerminalClass::Cancelled,
                ),
            ] {
                let fixture = Fixture::new(2);
                fixture
                    .persist(0, status, b"preserved partial or completed bytes")
                    .expect("persist sibling");
                let before = fixture.evidence(0);
                fixture.terminal_insert_fault(true);
                let error = fixture
                    .persist(
                        1,
                        GenerationTerminalStatus::Completed,
                        b"unpublished diagnostic output",
                    )
                    .expect_err("real second-result persistence fails");
                fixture.terminal_insert_fault(false);
                fixture.finish(Err(IpcFailure::store(error)), selected_class);
                assert_eq!(fixture.evidence(0), before);
                assert_eq!(
                    fixture.evidence(1).evidence.status,
                    GenerationTerminalStatus::Failed
                );
                fixture.assert_released(GenerationTerminalClass::Failed);
            }
        }

        #[test]
        fn success_preserves_mixed_completed_cancelled_family() {
            let fixture = Fixture::new(2);
            fixture
                .persist(0, GenerationTerminalStatus::Completed, b"completed sibling")
                .expect("persist completed sibling");
            fixture
                .persist(
                    1,
                    GenerationTerminalStatus::Cancelled,
                    b"cancelled partial bytes",
                )
                .expect("persist cancelled evidence");
            let before = [fixture.evidence(0), fixture.evidence(1)];
            fixture.finish(Ok(()), GenerationTerminalClass::Cancelled);
            assert_eq!([fixture.evidence(0), fixture.evidence(1)], before);
            fixture.assert_released(GenerationTerminalClass::Cancelled);
        }

        #[test]
        fn fallback_error_retains_live_family_and_lease() {
            let fixture = Fixture::new(1);
            fixture.terminal_insert_fault(true);
            let error = fixture
                .persist(
                    0,
                    GenerationTerminalStatus::Completed,
                    b"owned diagnostic output",
                )
                .expect_err("real candidate persistence fails");
            fixture.finish(
                Err(IpcFailure::store(error)),
                GenerationTerminalClass::Completed,
            );

            let state = fixture.state();
            let snapshot = state
                .generation_lifecycle
                .snapshot(&fixture.lease)
                .expect("snapshot")
                .expect("live authority");
            assert_eq!(snapshot.phase, GenerationOperationPhase::Running);
            assert_eq!(snapshot.authoritative_terminal, None);
            assert_eq!(snapshot.final_projection, None);
            assert_eq!(
                state
                    .generation_lifecycle
                    .active_count()
                    .expect("active count"),
                1
            );
            assert!(
                state
                    .generations
                    .route_for_run(fixture.runs[0].0)
                    .expect("route")
                    .is_some()
            );
            let failures = state
                .generations
                .terminal_persistence_failures(
                    fixture.identity.project_id,
                    fixture.identity.session_id,
                )
                .expect("retained failure evidence");
            assert_eq!(failures.len(), 1);
            assert!(
                failures[0]
                    .error
                    .contains("fallback terminal persistence also failed")
            );
            assert!(
                failures[0]
                    .error
                    .contains("owned terminal insertion failure")
            );
            assert_eq!(
                state
                    .session
                    .lock()
                    .expect("session lock")
                    .store
                    .as_ref()
                    .expect("Store remains leased")
                    .generation_terminal_count(fixture.runs[0].0)
                    .expect("rolled-back terminal count"),
                0
            );
            assert!(matches!(
                ProjectStore::open(&fixture.root),
                Err(StoreError::ProjectAlreadyOpen(_))
            ));
            fixture.terminal_insert_fault(false);
        }
    }
}
