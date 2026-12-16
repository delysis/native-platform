#[cfg(test)]
mod build_identity;
pub mod control_math;
mod controlled_runtime;
mod cooperative;
pub use cooperative::{DecodeMember, DecodeObserver, DecodeSample};
mod embedding_runtime;
mod first_word_choices;
mod first_word_runtime;
mod generation_admission;
mod memory_estimate;
mod operation_registry;
pub use memory_estimate::{
    MemoryEstimateBasis, NativeMemoryEstimate, estimate_memory_reservation, model_context_capacity,
};
mod residual_evaluation;
mod residual_training;
mod residual_training_math;
pub use residual_evaluation::{ResidualEvaluationTicket, VerifiedResidualEvaluation};
pub use residual_training::{ResidualTrainingTicket, VerifiedResidualTraining};
mod state_buffer;
mod token_choices;
pub use token_choices::{TokenChoice, TokenChoicesOutput, TokenChoicesRequest, TokenChoicesTicket};

pub use controlled_runtime::{
    ControlledGenerationSubmission, ControlledGenerationTicket, ControlledRuntimeCostEvidence,
    VerifiedControlledGenerationBatch, VerifiedControlledGenerationTerminal,
};
pub use embedding_runtime::{VerifiedEmbeddingBatch, VerifiedEmbeddingTerminal};
pub use generation_admission::SpeculativeAdmissionStatus;

use generation_admission::{SpeculativeAdmission, SpeculativePermit, SystemAdmissionClock};

use operation_registry::{
    ActiveRequest, RequestClass, RequestControls, RequestLease, RequestRegistry,
};

use crossbeam_channel::{Receiver, Sender, bounded};
use encoding_rs::{CoderResult, UTF_8};
use fs4::FileExt as Fs4FileExt;
use llama_cpp_2::context::LlamaContext;
use llama_cpp_2::context::params::{LlamaContextParams, LlamaPoolingType};
use llama_cpp_2::llama_backend::LlamaBackend;
use llama_cpp_2::llama_batch::LlamaBatch;
use llama_cpp_2::model::params::LlamaModelParams;
use llama_cpp_2::model::{AddBos, LlamaChatMessage, LlamaChatTemplate, LlamaModel};
use llama_cpp_2::mtmd::{
    MtmdBitmap, MtmdContext, MtmdContextParams, MtmdInputChunk, MtmdInputChunkType,
    MtmdInputChunks, MtmdInputText, mtmd_default_marker,
};
use llama_cpp_2::sampling::LlamaSampler;
use llama_cpp_2::token::LlamaToken;
use llama_native_types::{
    BranchRequest, CacheOperationCapabilities, CapabilityDeclarationStatus, ChatMessage, ChatRole,
    ChatTemplateChoice, CompletionPrompt, EmbeddingBatchOutput, EmbeddingBatchRequest,
    EmbeddingCapabilities, EmbeddingNormalization, EmbeddingNormalizationSupport,
    EmbeddingOutputConfig, EmbeddingPooling, EmbeddingPoolingSupport, EmbeddingTransportEvidence,
    EmbeddingVectorOutput, ExactModelCapabilities, ExactTokenBatchBudgetError,
    ExactTokenBatchCellBudget, FIRST_WORD_CHOICE_MAX_CASES, FirstWordChoiceEvidence,
    FirstWordChoicePolicy, GenerationBatchCapabilities, GenerationBatchRequest,
    GenerationCacheMetrics, GenerationCase, GenerationEvent, GenerationEventKind, GenerationInput,
    GenerationMetrics, GenerationOutput, GenerationOutputCapabilities, GenerationRequest,
    GenerationState, MAX_EMBEDDING_BATCH_INPUTS, MAX_EMBEDDING_BATCH_VALUES,
    MAX_EMBEDDING_DIMENSIONS, MAX_EMBEDDING_INPUT_TOKENS, MAX_EMBEDDING_VALUES_PER_OUTPUT,
    MAX_GENERATED_OUTPUT_BYTES, MAX_PARALLEL_SEQUENCES, MAX_TOKEN_PIECE_BYTES, MediaInput,
    MediaInputCapability, MediaKind, ModelCapabilities, ModelFingerprint, ModelRuntimeState,
    NativeDevice, NativeError, NativeErrorCode, NativeEvidenceCapabilities, NativeModelConfig,
    NativeModelDescriptor, NativeModelLoadMetrics, NativeTransport, PreparedPrompt,
    ProjectorRequirement, PromptForm, PromptInputCapabilities, PromptTokenPolicy,
    ResidentModelStatus, SamplerKind, SamplingConfig, SamplingParameter, SequenceRestoreKind,
    SequenceStateBlob, SequenceStateCell as MultimodalPrefixCell, SharedPrefixBatchRequest,
    SpecialTokenPolicy, TokenizedPrompt, exact_token_batch_cell_budget,
};
use sha2::{Digest, Sha256};

use std::collections::{HashMap, VecDeque};
use std::fs::{File, Metadata};
use std::io::Read as _;
use std::num::NonZeroU32;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const LLAMA_CPP_BINDING_VERSION: &str = "0.1.154";
pub const LLAMA_CPP_BINDING_REV: &str = "ce39455a799de9e96e3cbd509dd117b3a6a55e9f";
pub const LLAMA_CPP_REV: &str = "5f55650a78f92aff4d48d671423e888fac0469ff";
/// SHA-256 of a private, domain-separated build-input accumulator. The raw
/// inputs are deliberately neither compiled into this crate nor exposed.
///
/// ```compile_fail
/// let _ = llama_native_engine::LLAMA_NATIVE_BUILD_MANIFEST;
/// ```
pub const LLAMA_NATIVE_BUILD_MANIFEST_SHA256: &str = env!("LLAMA_NATIVE_BUILD_MANIFEST_SHA256");
const COMMAND_CAPACITY: usize = 32;
const SPECULATIVE_COMMAND_CAPACITY: usize = 1;
const EVENT_CAPACITY: usize = 256;

static BACKEND: OnceLock<Result<LlamaBackend, String>> = OnceLock::new();
static REALTIME_COMPUTE_LEASES: AtomicUsize = AtomicUsize::new(0);
static REALTIME_COMPUTE_YIELDS: AtomicU64 = AtomicU64::new(0);
static REALTIME_COMPUTE_YIELD_US: AtomicU64 = AtomicU64::new(0);
static REALTIME_COMPUTE_FAIR_PASSES: AtomicU64 = AtomicU64::new(0);
static REALTIME_COMPUTE_PRIORITY_UNTIL_US: AtomicU64 = AtomicU64::new(0);
static REALTIME_COMPUTE_CLOCK: OnceLock<Instant> = OnceLock::new();
static REALTIME_COMPUTE_CHANGED: OnceLock<(Mutex<()>, Condvar)> = OnceLock::new();
static GENERATION_BACKPRESSURE_LEASES: AtomicUsize = AtomicUsize::new(0);
static GENERATION_BACKPRESSURE_YIELDS: AtomicU64 = AtomicU64::new(0);
static GENERATION_BACKPRESSURE_YIELD_US: AtomicU64 = AtomicU64::new(0);
static GENERATION_BACKPRESSURE: OnceLock<Mutex<HashMap<String, usize>>> = OnceLock::new();

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RealtimeComputeMetrics {
    pub generation_yields: u64,
    pub generation_yield_us: u64,
    pub generation_fair_passes: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct GenerationBackpressureMetrics {
    pub generation_yields: u64,
    pub generation_yield_us: u64,
}

/// An exact-request flow-control claim. The matching generation waits at its
/// next token boundary without discarding its context or KV state; unrelated
/// requests continue normally.
#[derive(Debug)]
pub struct GenerationBackpressureLease {
    request_id: String,
    started_yields: u64,
    started_yield_us: u64,
    active: bool,
}

pub fn acquire_generation_backpressure(
    request_id: impl Into<String>,
) -> Result<GenerationBackpressureLease, NativeError> {
    let request_id = request_id.into();
    if request_id.is_empty() || request_id.len() > 256 || request_id.chars().any(char::is_control) {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "generation backpressure requires a bounded opaque request identifier",
        ));
    }
    let started_yields = GENERATION_BACKPRESSURE_YIELDS.load(Ordering::Acquire);
    let started_yield_us = GENERATION_BACKPRESSURE_YIELD_US.load(Ordering::Acquire);
    let registry = GENERATION_BACKPRESSURE.get_or_init(|| Mutex::new(HashMap::new()));
    let mut registry = registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let count = registry.entry(request_id.clone()).or_default();
    *count = count.saturating_add(1);
    GENERATION_BACKPRESSURE_LEASES.fetch_add(1, Ordering::AcqRel);
    Ok(GenerationBackpressureLease {
        request_id,
        started_yields,
        started_yield_us,
        active: true,
    })
}

impl GenerationBackpressureLease {
    fn release(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if let Some(registry) = GENERATION_BACKPRESSURE.get() {
            let mut registry = registry
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if let Some(count) = registry.get_mut(&self.request_id) {
                *count = count.saturating_sub(1);
                if *count == 0 {
                    registry.remove(&self.request_id);
                }
            }
        }
        GENERATION_BACKPRESSURE_LEASES.fetch_sub(1, Ordering::AcqRel);
        if let Some((_, changed)) = REALTIME_COMPUTE_CHANGED.get() {
            changed.notify_all();
        }
    }

    #[must_use]
    pub fn finish(mut self) -> GenerationBackpressureMetrics {
        self.release();
        GenerationBackpressureMetrics {
            generation_yields: GENERATION_BACKPRESSURE_YIELDS
                .load(Ordering::Acquire)
                .saturating_sub(self.started_yields),
            generation_yield_us: GENERATION_BACKPRESSURE_YIELD_US
                .load(Ordering::Acquire)
                .saturating_sub(self.started_yield_us),
        }
    }
}

impl Drop for GenerationBackpressureLease {
    fn drop(&mut self) {
        self.release();
    }
}

/// A short-lived priority claim for a real-time producer sharing Metal with
/// llama.cpp. Generation observes this claim only between token decode calls,
/// preserving its KV state while keeping urgent PCM off the starvation path.
#[derive(Debug)]
pub struct RealtimeComputeLease {
    started_yields: u64,
    started_yield_us: u64,
    started_fair_passes: u64,
    active: bool,
}

const REALTIME_COMPUTE_STARTUP_PRIORITY: Duration = Duration::from_millis(300);
const REALTIME_COMPUTE_REFILL_QUANTUM: Duration = Duration::from_millis(100);

fn realtime_compute_clock_us() -> u64 {
    REALTIME_COMPUTE_CLOCK
        .get_or_init(Instant::now)
        .elapsed()
        .as_micros()
        .min(u128::from(u64::MAX)) as u64
}

fn extend_realtime_priority(duration: Duration) {
    let until = realtime_compute_clock_us()
        .saturating_add(duration.as_micros().min(u128::from(u64::MAX)) as u64);
    REALTIME_COMPUTE_PRIORITY_UNTIL_US.fetch_max(until, Ordering::AcqRel);
}

#[must_use]
pub fn acquire_realtime_compute() -> RealtimeComputeLease {
    let started_yields = REALTIME_COMPUTE_YIELDS.load(Ordering::Acquire);
    let started_yield_us = REALTIME_COMPUTE_YIELD_US.load(Ordering::Acquire);
    let started_fair_passes = REALTIME_COMPUTE_FAIR_PASSES.load(Ordering::Acquire);
    REALTIME_COMPUTE_LEASES.fetch_add(1, Ordering::AcqRel);
    extend_realtime_priority(REALTIME_COMPUTE_STARTUP_PRIORITY);
    RealtimeComputeLease {
        started_yields,
        started_yield_us,
        started_fair_passes,
        active: true,
    }
}

impl RealtimeComputeLease {
    /// Renews the producer's uninterrupted window after observable progress.
    /// A live PCM producer calls this for each packet so generation cannot
    /// preempt the very next packet; a wedged producer stops renewing and the
    /// bounded fair-pass fallback still lets generation advance.
    pub fn renew_priority(&self) {
        if self.active {
            extend_realtime_priority(REALTIME_COMPUTE_STARTUP_PRIORITY);
        }
    }

    fn release(&mut self) {
        if !self.active {
            return;
        }
        self.active = false;
        if REALTIME_COMPUTE_LEASES.fetch_sub(1, Ordering::AcqRel) == 1
            && let Some((_, changed)) = REALTIME_COMPUTE_CHANGED.get()
        {
            changed.notify_all();
        }
    }

    #[must_use]
    pub fn finish(mut self) -> RealtimeComputeMetrics {
        self.release();
        RealtimeComputeMetrics {
            generation_yields: REALTIME_COMPUTE_YIELDS
                .load(Ordering::Acquire)
                .saturating_sub(self.started_yields),
            generation_yield_us: REALTIME_COMPUTE_YIELD_US
                .load(Ordering::Acquire)
                .saturating_sub(self.started_yield_us),
            generation_fair_passes: REALTIME_COMPUTE_FAIR_PASSES
                .load(Ordering::Acquire)
                .saturating_sub(self.started_fair_passes),
        }
    }
}

impl Drop for RealtimeComputeLease {
    fn drop(&mut self) {
        self.release();
    }
}

fn generation_backpressure_active(request_id: &str) -> bool {
    if GENERATION_BACKPRESSURE_LEASES.load(Ordering::Acquire) == 0 {
        return false;
    }
    GENERATION_BACKPRESSURE
        .get()
        .and_then(|registry| registry.lock().ok())
        .is_some_and(|registry| registry.contains_key(request_id))
}

fn yield_to_scheduled_compute(request_id: &str, cancellation: &AtomicBool) -> bool {
    if REALTIME_COMPUTE_LEASES.load(Ordering::Acquire) == 0
        && !generation_backpressure_active(request_id)
    {
        return true;
    }
    let (lock, changed) = REALTIME_COMPUTE_CHANGED.get_or_init(|| (Mutex::new(()), Condvar::new()));
    let mut guard = lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut counted_realtime = false;
    let mut counted_backpressure = false;
    loop {
        let realtime = REALTIME_COMPUTE_LEASES.load(Ordering::Acquire) != 0;
        let backpressure = generation_backpressure_active(request_id);
        if !realtime && !backpressure {
            break;
        }
        // Semantic backpressure is an exact-request stop and remains in force
        // until its owner releases it. A real-time lease instead grants Qwen
        // bounded priority: after the startup/refill quantum expires, exactly
        // one generation worker claims a decode opportunity and renews the
        // Qwen window. This avoids starving Gemma for an entire utterance while
        // keeping context switches coarse enough for Metal throughput.
        if realtime && !backpressure {
            let now_us = realtime_compute_clock_us();
            let priority_until_us = REALTIME_COMPUTE_PRIORITY_UNTIL_US.load(Ordering::Acquire);
            if now_us >= priority_until_us {
                let next_until_us = now_us.saturating_add(
                    REALTIME_COMPUTE_REFILL_QUANTUM
                        .as_micros()
                        .min(u128::from(u64::MAX)) as u64,
                );
                if REALTIME_COMPUTE_PRIORITY_UNTIL_US
                    .compare_exchange(
                        priority_until_us,
                        next_until_us,
                        Ordering::AcqRel,
                        Ordering::Acquire,
                    )
                    .is_ok()
                {
                    REALTIME_COMPUTE_FAIR_PASSES.fetch_add(1, Ordering::AcqRel);
                    break;
                }
                continue;
            }
        }
        if realtime && !counted_realtime {
            REALTIME_COMPUTE_YIELDS.fetch_add(1, Ordering::AcqRel);
            counted_realtime = true;
        }
        if backpressure && !counted_backpressure {
            GENERATION_BACKPRESSURE_YIELDS.fetch_add(1, Ordering::AcqRel);
            counted_backpressure = true;
        }
        if cancellation.load(Ordering::Acquire) {
            return false;
        }
        let wait_started = Instant::now();
        let (next, _) = changed
            .wait_timeout(guard, Duration::from_millis(2))
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let waited_us = wait_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        if realtime {
            REALTIME_COMPUTE_YIELD_US.fetch_add(waited_us, Ordering::AcqRel);
        }
        if backpressure {
            GENERATION_BACKPRESSURE_YIELD_US.fetch_add(waited_us, Ordering::AcqRel);
        }
        guard = next;
    }
    true
}

type NativeResult<T> = Result<T, NativeError>;

/// A bounded wait observes a running operation without discarding its only
/// completion handle. Timeout is not an operation terminal.
#[derive(Debug)]
#[must_use]
pub enum WaitOutcome<Ticket, Output> {
    Ready(Output),
    TimedOut(Ticket),
}

/// A nonblocking wait consumes the ticket without discarding the caller's only
/// completion handle when the operation is still pending.
#[derive(Debug)]
#[must_use]
pub enum TryWaitOutcome<Ticket, Output> {
    Ready(Output),
    Pending(Ticket),
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArtifactFileState {
    device: u64,
    inode: u64,
    length: u64,
    modified_seconds: i64,
    modified_nanoseconds: i64,
    changed_seconds: i64,
    changed_nanoseconds: i64,
}

#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArtifactFileState {
    length: u64,
    created: u64,
    modified: u64,
    attributes: u32,
}

#[cfg(not(any(unix, windows)))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct ArtifactFileState {
    length: u64,
    modified: Option<std::time::SystemTime>,
    readonly: bool,
}

impl ArtifactFileState {
    const fn length(&self) -> u64 {
        self.length
    }
}

#[derive(Debug)]
struct ModelArtifactGuard {
    label: &'static str,
    original_path: std::path::PathBuf,
    load_path: std::path::PathBuf,
    file: File,
    initial_state: ArtifactFileState,
    expected_sha256: String,
    #[cfg(all(test, unix))]
    payload_bytes_read: std::sync::atomic::AtomicU64,
    strict_binding_error: Option<String>,
}

#[derive(Debug)]
struct ModelArtifactGuards {
    model: ModelArtifactGuard,
    projector: Option<ModelArtifactGuard>,
}

/// Owner-worker authority proving one exact-token generation batch completed
/// through the live in-process engine.
///
/// The seal deliberately has no public constructor and implements neither
/// `Clone`, `Default`, nor Serde traits. Callers may inspect its evidence but
/// cannot reconstruct authority from caller-authored JSON or copied outputs.
/// On supported Unix hosts, model artifacts are reopened through a pinned file
/// descriptor, the held bytes are hashed once before the load attempt, and
/// identity plus high-resolution mutation metadata is checked before and after
/// strict generation. Unix file locks are advisory: the checks revoke authority
/// after detected mutation, but do not claim that llama.cpp could never parse
/// raced bytes. This is not a defense against an OS-compromised process or an
/// exotic filesystem that can hide and restore mutation metadata entirely
/// between checks. Strict artifact authority is currently unavailable on
/// Windows and other hosts without a verified handle-derived reopen path.
///
/// ```compile_fail
/// use llama_native_engine::VerifiedGenerationBatch;
/// fn clone_authority(seal: &VerifiedGenerationBatch) -> VerifiedGenerationBatch {
///     seal.clone()
/// }
/// ```
///
/// ```compile_fail
/// use llama_native_engine::VerifiedGenerationBatch;
/// fn require_default<T: Default>() {}
/// require_default::<VerifiedGenerationBatch>();
/// ```
///
/// ```compile_fail
/// use llama_native_engine::VerifiedGenerationBatch;
/// fn require_serialize<T: serde::Serialize>() {}
/// require_serialize::<VerifiedGenerationBatch>();
/// ```
///
/// ```compile_fail
/// use llama_native_engine::VerifiedGenerationBatch;
/// fn require_deserialize<T: for<'de> serde::Deserialize<'de>>() {}
/// require_deserialize::<VerifiedGenerationBatch>();
/// ```
pub struct VerifiedGenerationBatch {
    request: GenerationBatchRequest,
    model_fingerprint: ModelFingerprint,
    outputs: Vec<GenerationOutput>,
    terminal_sampled_token_ids: Vec<Option<i32>>,
    events: Vec<GenerationEvent>,
    token_piece_traces: Vec<TokenPieceTrace>,
}

/// Exact token-piece bytes captured at the live sampled-token decode site.
///
/// Boundaries are cumulative byte offsets. They always begin at zero, contain
/// one entry beyond the generated token count, are nondecreasing, and end at
/// `raw_piece_bytes().len()`. Equal adjacent boundaries represent a zero-byte
/// token piece. Individual pieces are raw bytes and need not be valid UTF-8.
///
/// This type has no public constructor and deliberately implements neither
/// `Clone` nor Serde traits. It is inspectable evidence held by a live
/// [`VerifiedGenerationBatch`], not independently reconstructable authority.
///
/// ```compile_fail
/// use llama_native_engine::TokenPieceTrace;
/// fn clone_trace(trace: &TokenPieceTrace) -> TokenPieceTrace { trace.clone() }
/// ```
///
/// ```compile_fail
/// use llama_native_engine::TokenPieceTrace;
/// fn require_serialize<T: serde::Serialize>() {}
/// require_serialize::<TokenPieceTrace>();
/// ```
///
/// ```compile_fail
/// use llama_native_engine::TokenPieceTrace;
/// let _ = TokenPieceTrace {
///     raw_piece_bytes: Vec::new(),
///     cumulative_boundaries: vec![0],
/// };
/// ```
#[derive(Debug)]
pub struct TokenPieceTrace {
    raw_piece_bytes: Vec<u8>,
    cumulative_boundaries: Vec<u64>,
}

impl TokenPieceTrace {
    fn with_token_capacity(token_capacity: usize) -> Self {
        let mut cumulative_boundaries = Vec::with_capacity(token_capacity.saturating_add(1));
        cumulative_boundaries.push(0);
        Self {
            raw_piece_bytes: Vec::new(),
            cumulative_boundaries,
        }
    }

    fn push_piece(&mut self, piece: &[u8]) -> NativeResult<()> {
        let next_len = checked_generated_output_len(self.raw_piece_bytes.len(), piece.len())?;
        let boundary = u64::try_from(next_len).map_err(|_| {
            generation_verification_error("token-piece byte boundary does not fit u64")
        })?;
        self.raw_piece_bytes.extend_from_slice(piece);
        self.cumulative_boundaries.push(boundary);
        Ok(())
    }

    fn validate(&self, token_count: usize) -> NativeResult<()> {
        let expected_boundary_count = token_count.checked_add(1).ok_or_else(|| {
            generation_verification_error("token-piece boundary count overflowed")
        })?;
        if self.cumulative_boundaries.len() != expected_boundary_count
            || self.cumulative_boundaries.first() != Some(&0)
            || !self
                .cumulative_boundaries
                .windows(2)
                .all(|pair| pair[0] <= pair[1])
            || self.cumulative_boundaries.last().copied()
                != u64::try_from(self.raw_piece_bytes.len()).ok()
        {
            return Err(generation_verification_error(
                "token-piece bytes and cumulative boundaries are inconsistent",
            ));
        }
        Ok(())
    }

    #[must_use]
    pub fn raw_piece_bytes(&self) -> &[u8] {
        &self.raw_piece_bytes
    }

    #[must_use]
    pub fn cumulative_boundaries(&self) -> &[u64] {
        &self.cumulative_boundaries
    }
}

impl std::fmt::Debug for VerifiedGenerationBatch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("VerifiedGenerationBatch")
            .field("request_id", &self.request.request_id)
            .field("model_id", &self.model_fingerprint.model_id)
            .field("model_sha256", &self.model_fingerprint.model_sha256)
            .field("case_count", &self.request.cases.len())
            .field("output_count", &self.outputs.len())
            .field("terminal_count", &self.terminal_sampled_token_ids.len())
            .field("event_count", &self.events.len())
            .field("token_piece_trace_count", &self.token_piece_traces.len())
            .finish()
    }
}

impl VerifiedGenerationBatch {
    #[must_use]
    pub const fn request(&self) -> &GenerationBatchRequest {
        &self.request
    }

    #[must_use]
    pub const fn model_fingerprint(&self) -> &ModelFingerprint {
        &self.model_fingerprint
    }

    #[must_use]
    pub fn outputs(&self) -> &[GenerationOutput] {
        &self.outputs
    }

    /// The sampled terminal token for each ordered output. This is `Some` only
    /// when the live model recognized an end-of-generation token; cancellation,
    /// maximum-token, and stop-sequence terminals carry `None`.
    #[must_use]
    pub fn terminal_sampled_token_ids(&self) -> &[Option<i32>] {
        &self.terminal_sampled_token_ids
    }

    #[must_use]
    pub fn events(&self) -> &[GenerationEvent] {
        &self.events
    }

    #[must_use]
    pub fn token_piece_traces(&self) -> &[TokenPieceTrace] {
        &self.token_piece_traces
    }
}

#[derive(Debug)]
struct VerifiedGenerationEvidence {
    request: GenerationBatchRequest,
    model_fingerprint: ModelFingerprint,
    terminal_sampled_token_ids: Vec<Option<i32>>,
    events: Vec<GenerationEvent>,
    token_piece_traces: Vec<TokenPieceTrace>,
}

#[derive(Debug)]
struct GenerationAuthorityCapture {
    terminal_sampled_token_ids: Vec<Option<i32>>,
    events: Vec<GenerationEvent>,
    token_piece_traces: Vec<TokenPieceTrace>,
}

#[derive(Debug)]
struct GenerationCompletion {
    outputs: Vec<GenerationOutput>,
    authority: NativeResult<Box<VerifiedGenerationEvidence>>,
}

#[derive(Debug)]
struct GeneratedBatchExecution {
    outputs: Vec<GenerationOutput>,
    terminal_sampled_token_ids: Vec<Option<i32>>,
    token_piece_traces: Vec<TokenPieceTrace>,
}

/// Private bounded trace emitted at the exact legacy sampler call site.
///
/// Controlled baseline authority may retain this trace, but callers cannot
/// construct or inject it through any public request or receipt surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RuntimeSampleSelection {
    case_index: usize,
    generated_index: usize,
    token_id: i32,
    terminal: bool,
}

impl GenerationCompletion {
    fn unverified(outputs: Vec<GenerationOutput>) -> Self {
        Self::authority_rejected(
            outputs,
            NativeError::new(
                NativeErrorCode::UnsupportedParameter,
                "this generation path does not carry exact-token owner-worker authority",
            ),
        )
    }

    fn authority_rejected(outputs: Vec<GenerationOutput>, error: NativeError) -> Self {
        Self {
            outputs,
            authority: Err(error),
        }
    }

    fn verified(outputs: Vec<GenerationOutput>, evidence: VerifiedGenerationEvidence) -> Self {
        Self {
            outputs,
            authority: Ok(Box::new(evidence)),
        }
    }

    fn into_outputs(self) -> Vec<GenerationOutput> {
        self.outputs
    }

    fn into_verified(self) -> NativeResult<VerifiedGenerationBatch> {
        let Self { outputs, authority } = self;
        let evidence = *authority?;
        Ok(VerifiedGenerationBatch {
            request: evidence.request,
            model_fingerprint: evidence.model_fingerprint,
            outputs,
            terminal_sampled_token_ids: evidence.terminal_sampled_token_ids,
            events: evidence.events,
            token_piece_traces: evidence.token_piece_traces,
        })
    }
}

#[derive(Debug)]
pub struct GenerationTicket {
    pub request_id: String,
    pub events: Receiver<GenerationEvent>,
    result: Receiver<NativeResult<GenerationCompletion>>,
    control: Arc<ActiveRequest>,
}

const INCREMENTAL_AUDIO_RING_SAMPLES: usize = 16_000 * 30;
// The intended Gemma 4 12B unified-audio projector (`gemma4ua`) is encoder-free:
// llama.cpp maps each independent 640-sample raw-waveform frame to one model
// token with no fixed-length padding or downsampling. Admit that exact 40 ms
// frame as soon as it exists so projector and LLM prefill remain under live
// capture instead of retaining nearly a second of already-heard speech.
const INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES: usize = 640;

// Match the browser PCM16 contract, including negative half-step rounding.
// Quantization is idempotent; archived WAV decode equals the projected input.
fn canonical_pcm16(sample: f32) -> i16 {
    (sample.clamp(-1.0, 1.0) * 32768.0 + 0.5)
        .floor()
        .clamp(-32768.0, 32767.0) as i16
}

/// Fixed-capacity SPSC storage for the microphone producer and projector
/// consumer. Ownership is serialized by `IncrementalAudioBuffer::state`; this
/// accepted samples remain in one fixed allocation for both projector reads
/// and later WAV materialization. Reads advance a cursor without destroying
/// archive authority, and no operation allocates after construction.
#[derive(Debug)]
struct PcmRing {
    data: Box<[f32]>,
    read: usize,
    written: usize,
}

impl PcmRing {
    fn new(capacity: usize) -> Self {
        Self {
            data: vec![0.0; capacity].into_boxed_slice(),
            read: 0,
            written: 0,
        }
    }

    fn len(&self) -> usize {
        self.written.saturating_sub(self.read)
    }

    fn is_empty(&self) -> bool {
        self.read == self.written
    }

    fn remaining(&self) -> usize {
        self.data.len().saturating_sub(self.written)
    }

    fn push(&mut self, samples: &[f32]) -> bool {
        if samples.len() > self.remaining() {
            return false;
        }
        let end = self.written + samples.len();
        self.data[self.written..end].copy_from_slice(samples);
        self.written = end;
        true
    }

    fn pop_into(&mut self, count: usize, output: &mut Vec<f32>) {
        let count = count.min(self.len());
        output.clear();
        output.extend_from_slice(&self.data[self.read..self.read + count]);
        self.read += count;
    }

    fn retained(&self) -> &[f32] {
        &self.data[..self.written]
    }

    fn clear(&mut self) {
        self.read = self.written;
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IncrementalAudioTerminal {
    Finished,
    Aborted,
}

#[derive(Debug)]
struct IncrementalAudioBufferState {
    samples: PcmRing,
    terminal: Option<IncrementalAudioTerminal>,
    accepted_samples: u64,
    consumed_samples: u64,
    chunks: u64,
    high_water_samples: usize,
    first_accept_us: Option<u64>,
    first_read_us: Option<u64>,
    finish_us: Option<u64>,
    cancellation_requested_us: Option<u64>,
    cancellation_observed_us: Option<u64>,
    decode_start_us: Option<u64>,
    closing_boundary_finish_us: Option<u64>,
    suffix_tokenize_finish_us: Option<u64>,
    suffix_eval_finish_us: Option<u64>,
    sampler_start_us: Option<u64>,
    sampler_ready_us: Option<u64>,
    first_sample_start_us: Option<u64>,
    first_sample_finish_us: Option<u64>,
    first_token_event_us: Option<u64>,
    sampled_tokens: u64,
    nonempty_token_pieces: u64,
    emitted_token_events: u64,
    last_sample_start_us: Option<u64>,
    last_sample_finish_us: Option<u64>,
    last_token_event_us: Option<u64>,
    continuation_decode_start_us: Option<u64>,
    continuation_decode_finish_us: Option<u64>,
    continuation_decode_steps: u64,
    continuation_decode_us: u64,
    continuation_decode_max_us: u64,
    prefix_start_us: Option<u64>,
    prefix_finish_us: Option<u64>,
    prefix_us: u64,
    prefix_tokens: usize,
    restored_prefix_tokens: usize,
    projector_us: u64,
    projected_blocks: u64,
    projected_samples: u64,
    first_projector_start_us: Option<u64>,
    first_projector_finish_us: Option<u64>,
    last_projector_finish_us: Option<u64>,
    projector_max_us: u64,
    tail_samples: u64,
    tail_projector_us: u64,
    producer_lock_wait_us: u64,
    producer_lock_wait_max_us: u64,
    ring_write_us: u64,
    ring_write_max_us: u64,
    archive_copy_us: u64,
    archive_copy_max_us: u64,
    consumer_lock_wait_us: u64,
    consumer_lock_wait_max_us: u64,
    ring_read_us: u64,
    ring_read_max_us: u64,
    reader_notifications: u64,
    reader_waits: u64,
    reader_wakeups: u64,
}

#[derive(Debug)]
struct IncrementalAudioBuffer {
    created_at: Instant,
    state: Mutex<IncrementalAudioBufferState>,
    readable: Condvar,
}

impl IncrementalAudioBuffer {
    #[cfg(test)]
    fn new() -> Self {
        Self::with_archive_capacity(INCREMENTAL_AUDIO_RING_SAMPLES)
    }

    fn with_archive_capacity(samples: usize) -> Self {
        Self {
            created_at: Instant::now(),
            state: Mutex::new(IncrementalAudioBufferState {
                samples: PcmRing::new(samples),
                terminal: None,
                accepted_samples: 0,
                consumed_samples: 0,
                chunks: 0,
                high_water_samples: 0,
                first_accept_us: None,
                first_read_us: None,
                finish_us: None,
                cancellation_requested_us: None,
                cancellation_observed_us: None,
                decode_start_us: None,
                closing_boundary_finish_us: None,
                suffix_tokenize_finish_us: None,
                suffix_eval_finish_us: None,
                sampler_start_us: None,
                sampler_ready_us: None,
                first_sample_start_us: None,
                first_sample_finish_us: None,
                first_token_event_us: None,
                sampled_tokens: 0,
                nonempty_token_pieces: 0,
                emitted_token_events: 0,
                last_sample_start_us: None,
                last_sample_finish_us: None,
                last_token_event_us: None,
                continuation_decode_start_us: None,
                continuation_decode_finish_us: None,
                continuation_decode_steps: 0,
                continuation_decode_us: 0,
                continuation_decode_max_us: 0,
                prefix_start_us: None,
                prefix_finish_us: None,
                prefix_us: 0,
                prefix_tokens: 0,
                restored_prefix_tokens: 0,
                projector_us: 0,
                projected_blocks: 0,
                projected_samples: 0,
                first_projector_start_us: None,
                first_projector_finish_us: None,
                last_projector_finish_us: None,
                projector_max_us: 0,
                tail_samples: 0,
                tail_projector_us: 0,
                producer_lock_wait_us: 0,
                producer_lock_wait_max_us: 0,
                ring_write_us: 0,
                ring_write_max_us: 0,
                archive_copy_us: 0,
                archive_copy_max_us: 0,
                consumer_lock_wait_us: 0,
                consumer_lock_wait_max_us: 0,
                ring_read_us: 0,
                ring_read_max_us: 0,
                reader_notifications: 0,
                reader_waits: 0,
                reader_wakeups: 0,
            }),
            readable: Condvar::new(),
        }
    }

    fn push(&self, samples: &[f32]) -> NativeResult<usize> {
        let lock_started = Instant::now();
        let mut state = self.state.lock().map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "incremental audio ring lock was poisoned",
            )
        })?;
        let lock_wait_us = lock_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        state.producer_lock_wait_us = state.producer_lock_wait_us.saturating_add(lock_wait_us);
        state.producer_lock_wait_max_us = state.producer_lock_wait_max_us.max(lock_wait_us);
        if state.terminal.is_some() {
            return Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "incremental audio stream is already closed",
            ));
        }
        if samples.len() > INCREMENTAL_AUDIO_RING_SAMPLES.saturating_sub(state.samples.len()) {
            return Err(NativeError::new(
                NativeErrorCode::QueueFull,
                "incremental audio consumer backlog is full",
            ));
        }
        if samples.len() > state.samples.remaining() {
            return Err(NativeError::new(
                NativeErrorCode::PromptTooLarge,
                "incremental audio exceeds the context-sized recording archive",
            ));
        }
        let was_projector_ready = state.samples.len() >= INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES;
        let ring_started = Instant::now();
        // Admission is atomic: reject the whole push above if it will not fit,
        // then copy it in projector-sized frames. An input push is not an
        // utterance boundary and has no four-second duration limit.
        let mut canonical = [0.0_f32; INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES];
        for frame in samples.chunks(INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES) {
            for (output, sample) in canonical.iter_mut().zip(frame) {
                *output = f32::from(canonical_pcm16(*sample)) / 32768.0;
            }
            let accepted = state.samples.push(&canonical[..frame.len()]);
            debug_assert!(accepted);
        }
        let ring_write_us = ring_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        state.ring_write_us = state.ring_write_us.saturating_add(ring_write_us);
        state.ring_write_max_us = state.ring_write_max_us.max(ring_write_us);
        state.accepted_samples = state.accepted_samples.saturating_add(samples.len() as u64);
        if state.first_accept_us.is_none() {
            state.first_accept_us = Some(self.elapsed_us());
        }
        state.high_water_samples = state.high_water_samples.max(state.samples.len());
        let buffered = state.samples.len();
        let notify_reader =
            !was_projector_ready && buffered >= INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES;
        if notify_reader {
            state.reader_notifications = state.reader_notifications.saturating_add(1);
        }
        drop(state);
        // The unified-audio projector consumes aligned 40 ms frames. Waking it for every
        // 10 ms producer write only creates lock traffic; signal exactly when
        // a complete block crosses the admission boundary. finish/abort wake
        // the reader separately for a short tail or cancellation.
        if notify_reader {
            self.readable.notify_one();
        }
        Ok(buffered)
    }

    /// Seal the producer side and wake the projector. Sealing is idempotent so
    /// the capture owner may publish EOF at the native silence edge and the
    /// later ticket-consuming `finish` call can safely repeat the boundary.
    fn seal(&self) -> NativeResult<bool> {
        let mut state = self.state.lock().map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "incremental audio ring lock was poisoned",
            )
        })?;
        match state.terminal {
            Some(IncrementalAudioTerminal::Finished) => return Ok(false),
            Some(IncrementalAudioTerminal::Aborted) => {
                return Err(NativeError::new(
                    NativeErrorCode::WorkerStopped,
                    "incremental audio stream was aborted",
                ));
            }
            None => {}
        }
        state.terminal = Some(IncrementalAudioTerminal::Finished);
        state.finish_us = Some(self.elapsed_us());
        drop(state);
        self.readable.notify_one();
        Ok(true)
    }

    fn abort(&self) {
        if let Ok(mut state) = self.state.lock() {
            state
                .cancellation_requested_us
                .get_or_insert_with(|| self.elapsed_us());
            state.samples.clear();
            state.terminal = Some(IncrementalAudioTerminal::Aborted);
        }
        self.readable.notify_all();
    }

    fn read_into(&self, output: &mut Vec<f32>, cancelled: &AtomicBool) -> NativeResult<bool> {
        let lock_started = Instant::now();
        let mut state = self.state.lock().map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "incremental audio ring lock was poisoned",
            )
        })?;
        let lock_wait_us = lock_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
        state.consumer_lock_wait_us = state.consumer_lock_wait_us.saturating_add(lock_wait_us);
        state.consumer_lock_wait_max_us = state.consumer_lock_wait_max_us.max(lock_wait_us);
        loop {
            if cancelled.load(Ordering::Acquire)
                || state.terminal == Some(IncrementalAudioTerminal::Aborted)
            {
                state
                    .cancellation_observed_us
                    .get_or_insert_with(|| self.elapsed_us());
                return Err(NativeError::new(
                    NativeErrorCode::Cancelled,
                    "incremental audio generation was cancelled",
                ));
            }
            let producer_finished = state.terminal == Some(IncrementalAudioTerminal::Finished);
            if state.samples.len() >= INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES
                || (producer_finished && !state.samples.is_empty())
            {
                let count = state
                    .samples
                    .len()
                    .min(INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES);
                let read_started = Instant::now();
                state.samples.pop_into(count, output);
                let read_us = read_started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64;
                state.ring_read_us = state.ring_read_us.saturating_add(read_us);
                state.ring_read_max_us = state.ring_read_max_us.max(read_us);
                state.consumed_samples = state.consumed_samples.saturating_add(count as u64);
                state.chunks = state.chunks.saturating_add(1);
                return Ok(true);
            }
            if producer_finished {
                return Ok(false);
            }
            // Every state change that can make this reader runnable has an
            // exact notification: push signals when a full projector block
            // crosses the boundary, finish signals a terminal tail, and abort
            // broadcasts cancellation. Polling here used to reacquire this
            // mutex fifty times per second while the producer was still
            // filling a block, defeating the boundary-triggered SPSC design.
            state.reader_waits = state.reader_waits.saturating_add(1);
            state = self.readable.wait(state).map_err(|_| {
                NativeError::new(
                    NativeErrorCode::Internal,
                    "incremental audio ring lock was poisoned",
                )
            })?;
            state.reader_wakeups = state.reader_wakeups.saturating_add(1);
        }
    }

    fn elapsed_us(&self) -> u64 {
        self.created_at
            .elapsed()
            .as_micros()
            .min(u128::from(u64::MAX)) as u64
    }

    fn record_cancellation_observed(&self) {
        if let Ok(mut state) = self.state.lock() {
            state
                .cancellation_observed_us
                .get_or_insert_with(|| self.elapsed_us());
        }
    }

    fn record_first_read(&self) {
        if let Ok(mut state) = self.state.lock()
            && state.first_read_us.is_none()
        {
            state.first_read_us = Some(self.elapsed_us());
        }
    }

    fn record_closing_boundary_finish(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.closing_boundary_finish_us = Some(self.elapsed_us());
        }
    }

    fn record_suffix_tokenize_finish(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.suffix_tokenize_finish_us = Some(self.elapsed_us());
        }
    }

    fn record_suffix_eval_finish(&self) {
        if let Ok(mut state) = self.state.lock() {
            let elapsed = self.elapsed_us();
            state.suffix_eval_finish_us = Some(elapsed);
            state.decode_start_us = Some(elapsed);
        }
    }

    fn record_sampler_start(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.sampler_start_us = Some(self.elapsed_us());
        }
    }

    fn record_sampler_ready(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.sampler_ready_us = Some(self.elapsed_us());
        }
    }

    fn record_sample_start(&self) {
        if let Ok(mut state) = self.state.lock() {
            let elapsed = self.elapsed_us();
            state.first_sample_start_us.get_or_insert(elapsed);
            state.last_sample_start_us = Some(elapsed);
        }
    }

    fn record_sample_finish(&self) {
        if let Ok(mut state) = self.state.lock() {
            let elapsed = self.elapsed_us();
            state.first_sample_finish_us.get_or_insert(elapsed);
            state.last_sample_finish_us = Some(elapsed);
            state.sampled_tokens = state.sampled_tokens.saturating_add(1);
        }
    }

    fn record_token_piece(&self, nonempty: bool) {
        if !nonempty {
            return;
        }
        if let Ok(mut state) = self.state.lock() {
            state.nonempty_token_pieces = state.nonempty_token_pieces.saturating_add(1);
        }
    }

    fn record_token_event(&self) {
        if let Ok(mut state) = self.state.lock() {
            let elapsed = self.elapsed_us();
            state.first_token_event_us.get_or_insert(elapsed);
            state.last_token_event_us = Some(elapsed);
            state.emitted_token_events = state.emitted_token_events.saturating_add(1);
        }
    }

    fn record_continuation_decode_start(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.continuation_decode_start_us = Some(self.elapsed_us());
        }
    }

    fn record_continuation_decode_finish(&self, elapsed: Duration) {
        if let Ok(mut state) = self.state.lock() {
            let elapsed_us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
            state.continuation_decode_finish_us = Some(self.elapsed_us());
            state.continuation_decode_steps = state.continuation_decode_steps.saturating_add(1);
            state.continuation_decode_us = state.continuation_decode_us.saturating_add(elapsed_us);
            state.continuation_decode_max_us = state.continuation_decode_max_us.max(elapsed_us);
        }
    }

    fn record_prefix(
        &self,
        started_us: u64,
        elapsed: Duration,
        tokens: usize,
        restored_tokens: usize,
    ) {
        if let Ok(mut state) = self.state.lock() {
            state.prefix_start_us = Some(started_us);
            state.prefix_finish_us = Some(self.elapsed_us());
            state.prefix_us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
            state.prefix_tokens = tokens;
            state.restored_prefix_tokens = restored_tokens;
        }
    }

    fn record_projector(&self, started_us: u64, elapsed: Duration, samples: usize, tail: bool) {
        if let Ok(mut state) = self.state.lock() {
            let elapsed_us = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
            let finished_us = self.elapsed_us();
            state.projector_us = state.projector_us.saturating_add(elapsed_us);
            state.projected_blocks = state.projected_blocks.saturating_add(1);
            state.projected_samples = state.projected_samples.saturating_add(samples as u64);
            state.first_projector_start_us.get_or_insert(started_us);
            state.first_projector_finish_us.get_or_insert(finished_us);
            state.last_projector_finish_us = Some(finished_us);
            state.projector_max_us = state.projector_max_us.max(elapsed_us);
            if tail {
                state.tail_samples = samples as u64;
                state.tail_projector_us = elapsed_us;
            }
        }
    }

    fn stats(&self) -> IncrementalAudioStats {
        self.state
            .lock()
            .map(|state| IncrementalAudioStats {
                accepted_samples: state.accepted_samples,
                consumed_samples: state.consumed_samples,
                chunks: state.chunks,
                high_water_samples: state.high_water_samples,
                first_accept_ms: state.first_accept_us.map(|value| value / 1_000),
                first_read_ms: state.first_read_us.map(|value| value / 1_000),
                finish_ms: state.finish_us.map(|value| value / 1_000),
                cancellation_requested_ms: state
                    .cancellation_requested_us
                    .map(|value| value / 1_000),
                cancellation_observed_ms: state.cancellation_observed_us.map(|value| value / 1_000),
                decode_start_ms: state.decode_start_us.map(|value| value / 1_000),
                prefix_start_ms: state.prefix_start_us.map(|value| value / 1_000),
                prefix_finish_ms: state.prefix_finish_us.map(|value| value / 1_000),
                prefix_ms: state.prefix_us / 1_000,
                prefix_tokens: state.prefix_tokens,
                restored_prefix_tokens: state.restored_prefix_tokens,
                projector_ms: state.projector_us / 1_000,
                projected_blocks: state.projected_blocks,
                projected_samples: state.projected_samples,
                first_projector_start_ms: state.first_projector_start_us.map(|value| value / 1_000),
                first_projector_finish_ms: state
                    .first_projector_finish_us
                    .map(|value| value / 1_000),
                last_projector_finish_ms: state.last_projector_finish_us.map(|value| value / 1_000),
                projector_max_ms: state.projector_max_us / 1_000,
                first_accept_us: state.first_accept_us,
                first_read_us: state.first_read_us,
                finish_us: state.finish_us,
                cancellation_requested_us: state.cancellation_requested_us,
                cancellation_observed_us: state.cancellation_observed_us,
                decode_start_us: state.decode_start_us,
                closing_boundary_finish_us: state.closing_boundary_finish_us,
                suffix_tokenize_finish_us: state.suffix_tokenize_finish_us,
                suffix_eval_finish_us: state.suffix_eval_finish_us,
                sampler_start_us: state.sampler_start_us,
                sampler_ready_us: state.sampler_ready_us,
                first_sample_start_us: state.first_sample_start_us,
                first_sample_finish_us: state.first_sample_finish_us,
                first_token_event_us: state.first_token_event_us,
                sampled_tokens: state.sampled_tokens,
                nonempty_token_pieces: state.nonempty_token_pieces,
                emitted_token_events: state.emitted_token_events,
                last_sample_start_us: state.last_sample_start_us,
                last_sample_finish_us: state.last_sample_finish_us,
                last_token_event_us: state.last_token_event_us,
                continuation_decode_start_us: state.continuation_decode_start_us,
                continuation_decode_finish_us: state.continuation_decode_finish_us,
                continuation_decode_steps: state.continuation_decode_steps,
                continuation_decode_us: state.continuation_decode_us,
                continuation_decode_max_us: state.continuation_decode_max_us,
                prefix_start_us: state.prefix_start_us,
                prefix_finish_us: state.prefix_finish_us,
                prefix_us: state.prefix_us,
                projector_us: state.projector_us,
                first_projector_start_us: state.first_projector_start_us,
                first_projector_finish_us: state.first_projector_finish_us,
                last_projector_finish_us: state.last_projector_finish_us,
                projector_max_us: state.projector_max_us,
                tail_samples: state.tail_samples,
                tail_projector_ms: state.tail_projector_us / 1_000,
                tail_projector_us: state.tail_projector_us,
                producer_lock_wait_us: state.producer_lock_wait_us,
                producer_lock_wait_max_us: state.producer_lock_wait_max_us,
                ring_write_us: state.ring_write_us,
                ring_write_max_us: state.ring_write_max_us,
                archive_copy_us: state.archive_copy_us,
                archive_copy_max_us: state.archive_copy_max_us,
                consumer_lock_wait_us: state.consumer_lock_wait_us,
                consumer_lock_wait_max_us: state.consumer_lock_wait_max_us,
                ring_read_us: state.ring_read_us,
                ring_read_max_us: state.ring_read_max_us,
                reader_notifications: state.reader_notifications,
                reader_waits: state.reader_waits,
                reader_wakeups: state.reader_wakeups,
            })
            .unwrap_or_default()
    }

    fn wav_bytes(&self) -> NativeResult<Vec<u8>> {
        let state = self.state.lock().map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "incremental audio ring lock was poisoned",
            )
        })?;
        let retained = state.samples.retained();
        let data_bytes = retained.len().checked_mul(2).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                "voice recording is too large",
            )
        })?;
        let riff_bytes = 36usize.checked_add(data_bytes).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                "voice recording is too large",
            )
        })?;
        let data_bytes = u32::try_from(data_bytes).map_err(|_| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                "voice recording is too large",
            )
        })?;
        let riff_bytes = u32::try_from(riff_bytes).map_err(|_| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                "voice recording is too large",
            )
        })?;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&riff_bytes.to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes());
        wav.extend_from_slice(&16_000u32.to_le_bytes());
        wav.extend_from_slice(&32_000u32.to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for sample in retained {
            let sample = canonical_pcm16(*sample);
            wav.extend_from_slice(&sample.to_le_bytes());
        }
        Ok(wav)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncrementalAudioStats {
    pub accepted_samples: u64,
    pub consumed_samples: u64,
    pub chunks: u64,
    pub high_water_samples: usize,
    pub first_accept_ms: Option<u64>,
    pub first_read_ms: Option<u64>,
    pub finish_ms: Option<u64>,
    pub cancellation_requested_ms: Option<u64>,
    pub cancellation_observed_ms: Option<u64>,
    pub decode_start_ms: Option<u64>,
    pub prefix_start_ms: Option<u64>,
    pub prefix_finish_ms: Option<u64>,
    pub prefix_ms: u64,
    pub prefix_tokens: usize,
    pub restored_prefix_tokens: usize,
    pub projector_ms: u64,
    pub projected_blocks: u64,
    pub projected_samples: u64,
    pub first_projector_start_ms: Option<u64>,
    pub first_projector_finish_ms: Option<u64>,
    pub last_projector_finish_ms: Option<u64>,
    pub projector_max_ms: u64,
    pub tail_samples: u64,
    pub tail_projector_ms: u64,
    pub producer_lock_wait_us: u64,
    pub producer_lock_wait_max_us: u64,
    pub ring_write_us: u64,
    pub ring_write_max_us: u64,
    pub archive_copy_us: u64,
    pub archive_copy_max_us: u64,
    pub consumer_lock_wait_us: u64,
    pub consumer_lock_wait_max_us: u64,
    pub ring_read_us: u64,
    pub ring_read_max_us: u64,
    pub reader_notifications: u64,
    pub reader_waits: u64,
    pub reader_wakeups: u64,
    pub first_accept_us: Option<u64>,
    pub first_read_us: Option<u64>,
    pub finish_us: Option<u64>,
    pub cancellation_requested_us: Option<u64>,
    pub cancellation_observed_us: Option<u64>,
    pub decode_start_us: Option<u64>,
    pub closing_boundary_finish_us: Option<u64>,
    pub suffix_tokenize_finish_us: Option<u64>,
    pub suffix_eval_finish_us: Option<u64>,
    pub sampler_start_us: Option<u64>,
    pub sampler_ready_us: Option<u64>,
    pub first_sample_start_us: Option<u64>,
    pub first_sample_finish_us: Option<u64>,
    pub first_token_event_us: Option<u64>,
    pub sampled_tokens: u64,
    pub nonempty_token_pieces: u64,
    pub emitted_token_events: u64,
    pub last_sample_start_us: Option<u64>,
    pub last_sample_finish_us: Option<u64>,
    pub last_token_event_us: Option<u64>,
    pub continuation_decode_start_us: Option<u64>,
    pub continuation_decode_finish_us: Option<u64>,
    pub continuation_decode_steps: u64,
    pub continuation_decode_us: u64,
    pub continuation_decode_max_us: u64,
    pub prefix_start_us: Option<u64>,
    pub prefix_finish_us: Option<u64>,
    pub prefix_us: u64,
    pub projector_us: u64,
    pub first_projector_start_us: Option<u64>,
    pub first_projector_finish_us: Option<u64>,
    pub last_projector_finish_us: Option<u64>,
    pub projector_max_us: u64,
    pub tail_projector_us: u64,
}

#[derive(Debug, Clone)]
pub struct IncrementalAudioMonitor {
    input: Arc<IncrementalAudioBuffer>,
}

impl IncrementalAudioMonitor {
    #[must_use]
    pub fn stats(&self) -> IncrementalAudioStats {
        self.input.stats()
    }

    /// Materialize the immutable microphone archive when persistence actually
    /// needs it. Cloning the monitor is O(1), so speculative decode need not
    /// serialize a WAV before it can start.
    pub fn wav_bytes(&self) -> NativeResult<Vec<u8>> {
        self.input.wav_bytes()
    }
}

/// A live, bounded microphone-to-model stream.
///
/// Each accepted PCM block is evaluated by the resident multimodal worker
/// before the caller closes the utterance. `finish` closes the user turn and
/// returns the ordinary generation ticket whose events carry response tokens.
#[derive(Debug)]
pub struct IncrementalAudioGeneration {
    input: Arc<IncrementalAudioBuffer>,
    ticket: Option<GenerationTicket>,
    resume: Receiver<NativeResult<IncrementalAudioResume>>,
}

#[derive(Debug, Clone)]
pub struct IncrementalAudioCancellation {
    input: Arc<IncrementalAudioBuffer>,
    control: Arc<ActiveRequest>,
}

impl IncrementalAudioCancellation {
    /// Cancel this exact incremental-audio request without consulting mutable
    /// conversation state. Native VAD uses this on resumed speech so a newer
    /// replacement request can never be cancelled by a late renderer round trip.
    pub fn cancel(&self) -> usize {
        self.input.abort();
        self.control.cancel_all()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncrementalAudioResume {
    pub reused: bool,
    pub sample_offset: usize,
    pub resident_max_sequences: u32,
    pub checkpoint_supported: bool,
    pub checkpoint_available: bool,
    pub resume_key_matched: bool,
    pub request_matched: bool,
    pub binding_us: u64,
    pub restore_us: u64,
}

impl IncrementalAudioGeneration {
    #[must_use]
    pub fn monitor(&self) -> IncrementalAudioMonitor {
        IncrementalAudioMonitor {
            input: Arc::clone(&self.input),
        }
    }

    #[must_use]
    pub fn cancellation_handle(&self) -> Option<IncrementalAudioCancellation> {
        self.ticket
            .as_ref()
            .map(|ticket| IncrementalAudioCancellation {
                input: Arc::clone(&self.input),
                control: Arc::clone(&ticket.control),
            })
    }

    /// Publish cancellation without waiting for the audio worker. This is the
    /// hard stop used by call teardown; callers must be able to sever capture
    /// and playback even while a previously accepted PCM block is evaluating.
    pub fn cancel(&self) -> usize {
        self.input.abort();
        self.ticket.as_ref().map_or(0, GenerationTicket::cancel_all)
    }

    pub fn push_pcm(&self, samples: &[f32]) -> NativeResult<usize> {
        if samples.is_empty() || samples.iter().any(|sample| !sample.is_finite()) {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                "incremental audio input must contain finite mono PCM",
            ));
        }
        self.input.push(samples)
    }

    /// Publish EOF without consuming the generation ticket. Native capture
    /// uses this at the first silence edge so a short tail can enter the audio
    /// projector while command/session bookkeeping catches up concurrently.
    pub fn seal_input(&self) -> NativeResult<bool> {
        self.input.seal()
    }

    /// Wait until the resident worker has either restored the exact audio KV
    /// checkpoint or committed to a full replay. Retry capture must not skip
    /// samples until this acknowledgement supplies the authoritative offset.
    pub fn wait_for_resume(&self) -> NativeResult<IncrementalAudioResume> {
        self.resume.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("incremental audio worker dropped resume admission: {error}"),
            )
        })?
    }

    pub fn finish(mut self) -> NativeResult<GenerationTicket> {
        self.input.seal()?;
        self.ticket.take().ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::Internal,
                "incremental audio generation ticket was already consumed",
            )
        })
    }

    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.ticket
            .as_ref()
            .map(|ticket| ticket.request_id.as_str())
    }
}

impl Drop for IncrementalAudioGeneration {
    fn drop(&mut self) {
        if self.ticket.is_some() {
            self.input.abort();
        }
    }
}

impl GenerationTicket {
    /// True while this exact request is deliberately paused by its consumer.
    #[must_use]
    pub fn is_backpressured(&self) -> bool {
        generation_backpressure_active(&self.request_id)
    }

    pub fn cancel_branch(&self, branch_id: &str) -> bool {
        self.control.cancel_named(branch_id)
    }

    pub fn cancel_all(&self) -> usize {
        self.control.cancel_all()
    }

    pub fn wait(self) -> NativeResult<Vec<GenerationOutput>> {
        let result = self.result.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native worker stopped before returning a result: {error}"),
            )
        })?;
        result.map(GenerationCompletion::into_outputs)
    }

    pub fn wait_timeout(
        self,
        timeout: Duration,
    ) -> NativeResult<WaitOutcome<Self, Vec<GenerationOutput>>> {
        match self.result.recv_timeout(timeout) {
            Ok(result) => result
                .map(GenerationCompletion::into_outputs)
                .map(WaitOutcome::Ready),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(WaitOutcome::TimedOut(self)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native worker stopped before returning a generation result",
            )),
        }
    }

    pub fn try_wait(self) -> NativeResult<TryWaitOutcome<Self, Vec<GenerationOutput>>> {
        match self.result.try_recv() {
            Ok(result) => result
                .map(GenerationCompletion::into_outputs)
                .map(TryWaitOutcome::Ready),
            Err(crossbeam_channel::TryRecvError::Empty) => Ok(TryWaitOutcome::Pending(self)),
            Err(crossbeam_channel::TryRecvError::Disconnected) => Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native worker stopped before returning a result",
            )),
        }
    }

    /// Wait for an opaque owner-worker seal. This succeeds only for the exact
    /// token `GenerateBatch` path while its platform artifact binding remains
    /// valid; compatibility, shared-prefix, multimodal, and currently Windows
    /// generation remain intentionally unverified.
    pub fn wait_verified(self) -> NativeResult<VerifiedGenerationBatch> {
        let result = self.result.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native worker stopped before returning a verified result: {error}"),
            )
        })?;
        result?.into_verified()
    }

    pub fn wait_verified_timeout(
        self,
        timeout: Duration,
    ) -> NativeResult<WaitOutcome<Self, VerifiedGenerationBatch>> {
        match self.result.recv_timeout(timeout) {
            Ok(result) => result?.into_verified().map(WaitOutcome::Ready),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(WaitOutcome::TimedOut(self)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native worker stopped before returning a verified generation result",
            )),
        }
    }

    pub fn try_wait_verified(self) -> NativeResult<TryWaitOutcome<Self, VerifiedGenerationBatch>> {
        match self.result.try_recv() {
            Ok(result) => result?.into_verified().map(TryWaitOutcome::Ready),
            Err(crossbeam_channel::TryRecvError::Empty) => Ok(TryWaitOutcome::Pending(self)),
            Err(crossbeam_channel::TryRecvError::Disconnected) => Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native worker stopped before returning a verified result",
            )),
        }
    }
}

impl Drop for GenerationTicket {
    fn drop(&mut self) {
        self.control.cancel_all();
    }
}

/// One cancellable owner-worker embedding request.
#[derive(Debug)]
pub struct EmbeddingTicket {
    pub request_id: String,
    result: Receiver<embedding_runtime::EmbeddingCompletion>,
    control: Arc<ActiveRequest>,
}

impl EmbeddingTicket {
    /// Request cooperative cancellation. A decode already inside llama.cpp is
    /// allowed to finish, but its values are discarded before publication.
    pub fn cancel(&self) {
        self.control.cancel_all();
    }

    pub fn wait(self) -> NativeResult<EmbeddingBatchOutput> {
        let completion = self.result.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native worker stopped before returning embeddings: {error}"),
            )
        })?;
        completion.into_output()
    }

    pub fn wait_timeout(
        self,
        timeout: Duration,
    ) -> NativeResult<WaitOutcome<Self, EmbeddingBatchOutput>> {
        match self.result.recv_timeout(timeout) {
            Ok(completion) => completion.into_output().map(WaitOutcome::Ready),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(WaitOutcome::TimedOut(self)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native worker stopped before returning embeddings",
            )),
        }
    }

    pub fn try_wait(self) -> NativeResult<TryWaitOutcome<Self, EmbeddingBatchOutput>> {
        match self.result.try_recv() {
            Ok(completion) => completion.into_output().map(TryWaitOutcome::Ready),
            Err(crossbeam_channel::TryRecvError::Empty) => Ok(TryWaitOutcome::Pending(self)),
            Err(crossbeam_channel::TryRecvError::Disconnected) => Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native worker stopped before returning embeddings",
            )),
        }
    }

    /// Consume this ticket into an opaque owner-worker embedding seal.
    /// Serialized outputs, fixtures, cancelled work, replayed claims, and
    /// artifact identity failures cannot satisfy this path.
    pub fn wait_verified(self) -> NativeResult<VerifiedEmbeddingBatch> {
        let completion = self.result.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native worker stopped before returning verified embeddings: {error}"),
            )
        })?;
        completion.into_verified()
    }

    pub fn wait_verified_timeout(
        self,
        timeout: Duration,
    ) -> NativeResult<WaitOutcome<Self, VerifiedEmbeddingBatch>> {
        match self.result.recv_timeout(timeout) {
            Ok(completion) => completion.into_verified().map(WaitOutcome::Ready),
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => Ok(WaitOutcome::TimedOut(self)),
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native worker stopped before returning verified embeddings",
            )),
        }
    }

    pub fn try_wait_verified(self) -> NativeResult<TryWaitOutcome<Self, VerifiedEmbeddingBatch>> {
        match self.result.try_recv() {
            Ok(completion) => completion.into_verified().map(TryWaitOutcome::Ready),
            Err(crossbeam_channel::TryRecvError::Empty) => Ok(TryWaitOutcome::Pending(self)),
            Err(crossbeam_channel::TryRecvError::Disconnected) => Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native worker stopped before returning verified embeddings",
            )),
        }
    }
}

impl Drop for EmbeddingTicket {
    fn drop(&mut self) {
        self.control.cancel_all();
    }
}

/// Revocable command client for a worker owned by [`NativeModelOwner`].
///
/// Worker creation is deliberately unavailable on this cloneable type:
///
/// ```compile_fail
/// use llama_native_engine::NativeModelHandle;
/// use llama_native_types::NativeModelConfig;
/// let _ = NativeModelHandle::load(NativeModelConfig::local("model.gguf".into()));
/// ```
#[derive(Debug)]
pub struct NativeModelHandle {
    inner: Arc<NativeModelInner>,
}

impl Clone for NativeModelHandle {
    fn clone(&self) -> Self {
        Self {
            inner: Arc::clone(&self.inner),
        }
    }
}

/// Linear evidence that one native model owner thread returned and was joined.
///
/// This token has no public constructor and is deliberately neither cloneable
/// nor serializable. Dropping a handle, observing an empty host slot, or seeing
/// a `Stopped` status cannot manufacture it.
#[derive(Debug)]
pub struct JoinedNativeModel {
    model_id: String,
    worker_identity: Arc<WorkerIdentity>,
    expected_workers: usize,
    joined_workers: usize,
    expected_worker_ids: Vec<String>,
    joined_worker_ids: Vec<String>,
}

impl JoinedNativeModel {
    #[must_use]
    pub fn model_id(&self) -> &str {
        &self.model_id
    }

    #[must_use]
    pub fn belongs_to(&self, handle: &NativeModelHandle) -> bool {
        Arc::ptr_eq(&self.worker_identity, &handle.inner.worker_identity)
    }

    #[must_use]
    pub fn expected_worker_count(&self) -> usize {
        self.expected_workers
    }

    #[must_use]
    pub fn joined_worker_count(&self) -> usize {
        self.joined_workers
    }

    #[must_use]
    pub fn expected_worker_ids(&self) -> &[String] {
        &self.expected_worker_ids
    }

    #[must_use]
    pub fn joined_worker_ids(&self) -> &[String] {
        &self.joined_worker_ids
    }
}

/// Unique owner authority for one native model worker.
///
/// Cloneable [`NativeModelHandle`] values are command clients only. They do
/// not own the worker thread and cannot keep it alive after this owner begins
/// shutdown. Dropping the owner synchronously cancels work, closes admission,
/// signals the priority shutdown channel, and joins the worker.
#[derive(Debug)]
pub struct NativeModelOwner {
    inner: Arc<NativeModelInner>,
    join: Option<JoinHandle<()>>,
}

impl NativeModelOwner {
    pub fn load(config: NativeModelConfig) -> NativeResult<Self> {
        let (inner, join) = NativeModelHandle::load_inner(config)?;
        Ok(Self {
            inner,
            join: Some(join),
        })
    }

    #[must_use]
    pub fn handle(&self) -> NativeModelHandle {
        NativeModelHandle {
            inner: Arc::clone(&self.inner),
        }
    }

    #[must_use]
    pub fn status(&self) -> ResidentModelStatus {
        self.handle().status()
    }

    /// Atomically closes command admission, cancels every registered request,
    /// and signals the worker's priority shutdown lane without waiting for its
    /// current native call to return.
    pub fn begin_shutdown(&self) {
        self.inner.begin_shutdown();
    }

    pub fn shutdown_joined(mut self) -> NativeResult<JoinedNativeModel> {
        let model_id = self.status().model_id;
        let worker_identity = Arc::clone(&self.inner.worker_identity);
        self.inner.begin_shutdown();
        let join_result = self.join_worker();
        let lifecycle = self.inner.requests.shutdown();
        // A failed join/state check cannot skip the remaining owned registry
        // drain. Only certify authority after both cleanup paths completed.
        join_result?;
        if lifecycle.state_poisoned {
            return Err(NativeError::new(
                NativeErrorCode::Internal,
                "native request registry is poisoned",
            ));
        }
        Ok(JoinedNativeModel {
            model_id,
            worker_identity,
            expected_workers: lifecycle.expected_workers,
            joined_workers: lifecycle.joined_workers,
            expected_worker_ids: lifecycle.expected_worker_ids,
            joined_worker_ids: lifecycle.joined_worker_ids,
        })
    }

    fn join_worker(&mut self) -> NativeResult<()> {
        let Some(join) = self.join.take() else {
            return self.inner.requests.mark_closed();
        };
        let join_result = join.join().map_err(|_| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native model owner worker panicked before it could be joined",
            )
        });
        self.inner
            .requests
            .record_external_worker_joined(&self.inner.worker_id);
        let registry_result = self.inner.requests.mark_closed();
        join_result.and(registry_result)
    }
}

impl Drop for NativeModelOwner {
    fn drop(&mut self) {
        self.inner.begin_shutdown();
        let _ = self.join_worker();
    }
}

#[derive(Debug)]
struct WorkerBootstrapGuard {
    command_tx: Option<Sender<WorkerCommand>>,
    speculative_tx: Option<Sender<SpeculativeWorkerCommand>>,
    shutdown_tx: Option<Sender<()>>,
    join: Option<JoinHandle<()>>,
}

struct WorkerBootstrapParts {
    command_tx: Sender<WorkerCommand>,
    speculative_tx: Sender<SpeculativeWorkerCommand>,
    shutdown_tx: Sender<()>,
    join: JoinHandle<()>,
}

impl WorkerBootstrapGuard {
    fn new(
        command_tx: Sender<WorkerCommand>,
        speculative_tx: Sender<SpeculativeWorkerCommand>,
        shutdown_tx: Sender<()>,
        join: JoinHandle<()>,
    ) -> Self {
        Self {
            command_tx: Some(command_tx),
            speculative_tx: Some(speculative_tx),
            shutdown_tx: Some(shutdown_tx),
            join: Some(join),
        }
    }

    fn into_parts(mut self) -> NativeResult<WorkerBootstrapParts> {
        let command_tx = self.command_tx.take().ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::Internal,
                "native model bootstrap lost its command sender",
            )
        })?;
        let speculative_tx = self.speculative_tx.take().ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::Internal,
                "native model bootstrap lost its speculative sender",
            )
        })?;
        let shutdown_tx = self.shutdown_tx.take().ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::Internal,
                "native model bootstrap lost its shutdown sender",
            )
        })?;
        let join = self.join.take().ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::Internal,
                "native model bootstrap lost its worker join handle",
            )
        })?;
        Ok(WorkerBootstrapParts {
            command_tx,
            speculative_tx,
            shutdown_tx,
            join,
        })
    }

    fn shutdown_and_join(&mut self) -> NativeResult<()> {
        if let Some(shutdown_tx) = &self.shutdown_tx {
            let _ = shutdown_tx.try_send(());
        }
        self.command_tx.take();
        self.speculative_tx.take();
        self.shutdown_tx.take();
        let Some(join) = self.join.take() else {
            return Ok(());
        };
        join.join().map_err(|_| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native model bootstrap worker panicked before it could be joined",
            )
        })
    }
}

impl Drop for WorkerBootstrapGuard {
    fn drop(&mut self) {
        let _ = self.shutdown_and_join();
    }
}

#[derive(Debug)]
struct NativeModelInner {
    worker_identity: Arc<WorkerIdentity>,
    worker_id: String,
    command_tx: Sender<WorkerCommand>,
    speculative_tx: Sender<SpeculativeWorkerCommand>,
    shutdown_tx: Sender<()>,
    closing: AtomicBool,
    admission: Arc<Mutex<()>>,
    speculative_admission: Arc<SpeculativeAdmission>,
    requests: Arc<RequestRegistry>,
    status: Arc<RwLock<ResidentModelStatus>>,
}

#[derive(Debug)]
struct WorkerIdentity {
    cooperative_decodes: cooperative::DecodeHub,
    kv_unified: bool,
    exports: state_buffer::LiveExports,
}

impl Default for WorkerIdentity {
    fn default() -> Self {
        Self {
            cooperative_decodes: cooperative::DecodeHub::default(),
            kv_unified: true,
            exports: state_buffer::LiveExports::default(),
        }
    }
}

impl NativeModelInner {
    fn ensure_accepting(&self) -> NativeResult<()> {
        if self.closing.load(Ordering::Acquire) {
            return Err(NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native model worker admission is closed",
            ));
        }
        Ok(())
    }

    fn send_command(&self, command: WorkerCommand, context: &str) -> NativeResult<()> {
        let _admission = self.admission.lock().map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "native model admission lock is poisoned",
            )
        })?;
        self.ensure_accepting()?;
        self.command_tx
            .try_send(command)
            .map_err(|error| match error {
                crossbeam_channel::TrySendError::Full(_) => NativeError::new(
                    NativeErrorCode::QueueFull,
                    format!("native model command queue is full while {context}"),
                ),
                crossbeam_channel::TrySendError::Disconnected(_) => NativeError::new(
                    NativeErrorCode::WorkerStopped,
                    format!("native model worker stopped while {context}"),
                ),
            })
    }

    fn admit_command(
        &self,
        request_id: String,
        class: RequestClass,
        controls: RequestControls,
        build: impl FnOnce(RequestLease) -> WorkerCommand,
        context: &str,
    ) -> NativeResult<Arc<ActiveRequest>> {
        let _admission = self.admission.lock().map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "native model admission lock is poisoned",
            )
        })?;
        self.ensure_accepting()?;
        let (control, lease) = self.requests.reserve(request_id, class, controls)?;
        lease.queued()?;
        match self.command_tx.try_send(build(lease)) {
            Ok(()) => Ok(control),
            Err(error) => {
                let (code, message, command) = match error {
                    crossbeam_channel::TrySendError::Full(command) => (
                        NativeErrorCode::QueueFull,
                        format!("native model command queue is full while {context}"),
                        command,
                    ),
                    crossbeam_channel::TrySendError::Disconnected(command) => (
                        NativeErrorCode::WorkerStopped,
                        format!("native model worker stopped while {context}"),
                        command,
                    ),
                };
                drop(command);
                Err(NativeError::new(code, message))
            }
        }
    }

    fn admit_foreground_generation(
        &self,
        request_id: String,
        class: RequestClass,
        controls: RequestControls,
        build: impl FnOnce(RequestLease) -> WorkerCommand,
        context: &str,
    ) -> NativeResult<Arc<ActiveRequest>> {
        let _admission = self.admission.lock().map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "native model admission lock is poisoned",
            )
        })?;
        self.ensure_accepting()?;
        let (control, lease) = self.requests.reserve(request_id, class, controls)?;
        lease.queued()?;
        match self.command_tx.try_send(build(lease)) {
            Ok(()) => {
                self.speculative_admission
                    .preempt_for_foreground(Arc::clone(&control));
                Ok(control)
            }
            Err(error) => {
                let (code, message, command) = match error {
                    crossbeam_channel::TrySendError::Full(command) => (
                        NativeErrorCode::QueueFull,
                        format!("native model command queue is full while {context}"),
                        command,
                    ),
                    crossbeam_channel::TrySendError::Disconnected(command) => (
                        NativeErrorCode::WorkerStopped,
                        format!("native model worker stopped while {context}"),
                        command,
                    ),
                };
                drop(command);
                Err(NativeError::new(code, message))
            }
        }
    }

    fn admit_speculative_generation(
        &self,
        request_id: String,
        class: RequestClass,
        controls: RequestControls,
        build: impl FnOnce(RequestLease) -> WorkerCommand,
        context: &str,
    ) -> NativeResult<Arc<ActiveRequest>> {
        let _admission = self.admission.lock().map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "native model admission lock is poisoned",
            )
        })?;
        self.ensure_accepting()?;
        let (control, lease) = self.requests.reserve(request_id, class, controls)?;
        lease.queued()?;
        let permit = Arc::clone(&self.speculative_admission).reserve(Arc::clone(&control))?;
        let admitted = SpeculativeWorkerCommand {
            command: build(lease),
            _permit: permit,
        };
        match self.speculative_tx.try_send(admitted) {
            Ok(()) => Ok(control),
            Err(error) => {
                let (code, message, command) = match error {
                    crossbeam_channel::TrySendError::Full(command) => (
                        NativeErrorCode::QueueFull,
                        format!("native speculative command lane is full while {context}"),
                        command,
                    ),
                    crossbeam_channel::TrySendError::Disconnected(command) => (
                        NativeErrorCode::WorkerStopped,
                        format!("native model worker stopped while {context}"),
                        command,
                    ),
                };
                drop(command);
                Err(NativeError::new(code, message))
            }
        }
    }

    fn admit_generation(
        &self,
        admission: GenerationAdmissionClass,
        request_id: String,
        class: RequestClass,
        controls: RequestControls,
        build: impl FnOnce(RequestLease) -> WorkerCommand,
        context: &str,
    ) -> NativeResult<Arc<ActiveRequest>> {
        match admission {
            GenerationAdmissionClass::Foreground => {
                self.admit_foreground_generation(request_id, class, controls, build, context)
            }
            GenerationAdmissionClass::Speculative => {
                self.admit_speculative_generation(request_id, class, controls, build, context)
            }
        }
    }

    fn begin_shutdown(&self) {
        let _admission = self
            .admission
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        self.closing.store(true, Ordering::Release);
        self.requests.begin_quiesce_and_cancel_all();
        // This independent one-slot channel is the shutdown priority lane. A
        // full command queue cannot delay or lose the signal; an already-full
        // shutdown lane means the signal is already pending.
        let _ = self.shutdown_tx.try_send(());
    }
}

/// Worker-owned observation used to avoid importing an older checkpoint over
/// generation that completed while disk state was being loaded.
#[derive(Debug, Clone, Copy)]
pub struct ResidentConversationInspection {
    pub revision: u64,
    pub committed_prefix_tokens: Option<usize>,
}

#[derive(Debug)]
struct PreparedResidentPrefix {
    token_count: usize,
    snapshot: Option<SequenceStateBlob>,
}

#[derive(Debug)]
enum WorkerCommand {
    TokenChoices {
        request: TokenChoicesRequest,
        result: Sender<NativeResult<TokenChoicesOutput>>,
        cancellation: Arc<AtomicBool>,
        request_lease: RequestLease,
    },
    EvaluateResidual {
        request: llama_native_types::ResidualEvaluationRequest,
        result: Sender<NativeResult<VerifiedResidualEvaluation>>,
        cancellation: Arc<AtomicBool>,
        request_lease: RequestLease,
    },
    TrainResidual {
        request: llama_native_types::ResidualTrainingRequest,
        result: Sender<NativeResult<VerifiedResidualTraining>>,
        cancellation: Arc<AtomicBool>,
        request_lease: RequestLease,
    },
    EmbedBatch {
        request: EmbeddingBatchRequest,
        admitted_request_sha256: String,
        result: Sender<embedding_runtime::EmbeddingCompletion>,
        cancellation: Arc<AtomicBool>,
        request_lease: RequestLease,
    },
    GenerateBatch {
        request: GenerationBatchRequest,
        exact_cell_budget: Option<ExactTokenBatchCellBudget>,
        admission: GenerationBatchAdmission,
        event_tx: Sender<GenerationEvent>,
        result_tx: Sender<NativeResult<GenerationCompletion>>,
        cancellations: Vec<Arc<AtomicBool>>,
        reasoning_forces: Vec<Arc<AtomicBool>>,
        request_lease: RequestLease,
    },
    Generate {
        request: SharedPrefixBatchRequest,
        event_tx: Sender<GenerationEvent>,
        result_tx: Sender<NativeResult<GenerationCompletion>>,
        cancellations: Vec<Arc<AtomicBool>>,
        reasoning_forces: Vec<Arc<AtomicBool>>,
        request_lease: RequestLease,
    },
    GenerateMultimodal {
        request: GenerationRequest,
        event_tx: Sender<GenerationEvent>,
        result_tx: Sender<NativeResult<GenerationCompletion>>,
        cancellation: Arc<AtomicBool>,
        reasoning_force: Arc<AtomicBool>,
        request_lease: RequestLease,
    },
    GenerateIncrementalAudio {
        request: GenerationRequest,
        resume_key: Option<String>,
        audio: Arc<IncrementalAudioBuffer>,
        resume_tx: Sender<NativeResult<IncrementalAudioResume>>,
        event_tx: Sender<GenerationEvent>,
        result_tx: Sender<NativeResult<GenerationCompletion>>,
        cancellation: Arc<AtomicBool>,
        reasoning_force: Arc<AtomicBool>,
        request_lease: RequestLease,
    },
    ControlledGenerate {
        submission: Box<ControlledGenerationSubmission>,
        admitted_request_sha256: String,
        event_tx: Sender<GenerationEvent>,
        result_tx: Sender<NativeResult<controlled_runtime::ControlledGenerationCompletion>>,
        cancellations: Vec<Arc<AtomicBool>>,
        request_lease: RequestLease,
    },
    InspectControlledIdentity {
        participant_id: String,
        response: Sender<NativeResult<llama_native_types::ControlledModelIdentity>>,
    },
    InspectConversation {
        cells: Vec<MultimodalPrefixCell>,
        response: Sender<NativeResult<bool>>,
    },
    InspectCommittedConversation {
        request_id: Option<String>,
        response: Sender<NativeResult<ResidentConversationInspection>>,
    },
    Snapshot {
        foreground_waiters: Option<Arc<AtomicUsize>>,
        expected_request_id: Option<String>,
        conversation: bool,
        sequence_id: i32,
        max_bytes: usize,
        response: Sender<NativeResult<Option<SequenceStateBlob>>>,
    },
    Restore {
        state: SequenceStateBlob,
        destination_sequence_id: i32,
        expected_revision: Option<u64>,
        response: Sender<NativeResult<Option<SequenceRestoreKind>>>,
    },
    WarmAudioProjector {
        response: Sender<NativeResult<bool>>,
    },
    PrefillPrefix {
        request: SharedPrefixBatchRequest,
        expected_revision: Option<u64>,
        export_snapshot: bool,
        response: Sender<NativeResult<Option<PreparedResidentPrefix>>>,
    },
    Tokenize {
        messages: Vec<ChatMessage>,
        chat_template: ChatTemplateChoice,
        response: Sender<NativeResult<TokenizedPrompt>>,
    },
    PrepareInput {
        input: GenerationInput,
        response: Sender<NativeResult<Vec<PreparedPrompt>>>,
    },
    MeasurePrompt {
        input: GenerationInput,
        media: Vec<MediaInput>,
        response: Sender<NativeResult<usize>>,
    },
}

#[derive(Debug)]
struct SpeculativeWorkerCommand {
    command: WorkerCommand,
    _permit: SpeculativePermit,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum GenerationAdmissionClass {
    Foreground,
    Speculative,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WorkerCommandClass {
    Foreground,
    Speculative,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GenerationBatchAdmission {
    Compatibility,
    ExactBatch,
    Cooperative,
}

impl NativeModelHandle {
    fn load_inner(
        config: NativeModelConfig,
    ) -> NativeResult<(Arc<NativeModelInner>, JoinHandle<()>)> {
        validate_config(&config)?;
        let (command_tx, command_rx) = bounded(COMMAND_CAPACITY);
        let (speculative_tx, speculative_rx) = bounded(SPECULATIVE_COMMAND_CAPACITY);
        let (shutdown_tx, shutdown_rx) = bounded(1);
        let (ready_tx, ready_rx) = bounded(1);
        let admission = Arc::new(Mutex::new(()));
        let speculative_admission = Arc::new(SpeculativeAdmission::new(Arc::new(
            SystemAdmissionClock::default(),
        )));
        let worker_lanes = WorkerLanes {
            command_rx,
            speculative_rx,
            shutdown_rx,
            admission: Arc::clone(&admission),
            speculative_admission: Arc::clone(&speculative_admission),
        };
        let status = Arc::new(RwLock::new(ResidentModelStatus {
            model_id: config.model_id.clone(),
            model_path: config.model_path.clone(),
            state: ModelRuntimeState::Loading,
            fingerprint: None,
            descriptor: None,
            active_sequences: 0,
            max_sequences: config.max_sequences,
        }));
        let worker_status = Arc::clone(&status);
        let worker_identity = Arc::new(WorkerIdentity {
            kv_unified: config.kv_unified,
            ..WorkerIdentity::default()
        });
        let owner_worker_identity = Arc::clone(&worker_identity);
        let worker_id = format!("llama-model-{}", config.model_id);
        let requests = Arc::new(RequestRegistry::with_external_worker(worker_id.clone()));
        let worker = thread::Builder::new()
            .name(worker_id.clone())
            .spawn(move || {
                supervise_worker(&worker_status, || {
                    run_worker(
                        config,
                        worker_lanes,
                        ready_tx,
                        Arc::clone(&worker_status),
                        owner_worker_identity,
                    );
                });
            })
            .map_err(|error| {
                NativeError::new(
                    NativeErrorCode::Internal,
                    format!("failed to start native model worker: {error}"),
                )
            })?;
        let mut bootstrap =
            WorkerBootstrapGuard::new(command_tx, speculative_tx, shutdown_tx, worker);
        let readiness = ready_rx.recv_timeout(Duration::from_mins(5));
        match readiness {
            Ok(Ok(())) => {}
            Ok(Err(load_error)) => {
                if let Err(join_error) = bootstrap.shutdown_and_join() {
                    return Err(NativeError::new(
                        NativeErrorCode::WorkerStopped,
                        format!(
                            "native model load failed ({load_error}); its bootstrap worker also failed to join ({join_error})"
                        ),
                    ));
                }
                return Err(load_error);
            }
            Err(readiness_error) => {
                let load_error = NativeError::new(
                    NativeErrorCode::ModelLoadFailed,
                    format!("native model worker did not become ready: {readiness_error}"),
                );
                if let Err(join_error) = bootstrap.shutdown_and_join() {
                    return Err(NativeError::new(
                        NativeErrorCode::WorkerStopped,
                        format!(
                            "{load_error}; its bootstrap worker also failed to join ({join_error})"
                        ),
                    ));
                }
                return Err(load_error);
            }
        }
        let WorkerBootstrapParts {
            command_tx,
            speculative_tx,
            shutdown_tx,
            join: worker,
        } = bootstrap.into_parts()?;
        Ok((
            Arc::new(NativeModelInner {
                worker_identity,
                worker_id,
                command_tx,
                speculative_tx,
                shutdown_tx,
                closing: AtomicBool::new(false),
                admission,
                speculative_admission,
                requests,
                status,
            }),
            worker,
        ))
    }

    /// Fast admission hint: immutable live allocation or authenticated storage.
    /// Native import independently checks the model/context binding.
    #[must_use]
    pub fn has_reusable_sequence(&self, state: &SequenceStateBlob) -> bool {
        self.inner.ensure_accepting().is_ok()
            && (state.has_authenticated_storage_proof()
                || state_buffer::has_reusable_export(&self.inner.worker_identity.exports, state))
    }

    pub fn status(&self) -> ResidentModelStatus {
        self.inner
            .status
            .read()
            .map(|status| status.clone())
            .unwrap_or_else(|_| ResidentModelStatus {
                model_id: "unknown".to_string(),
                model_path: std::path::PathBuf::new(),
                state: ModelRuntimeState::Failed,
                fingerprint: None,
                descriptor: None,
                active_sequences: 0,
                max_sequences: 0,
            })
    }

    /// Returns true when both handles address the same resident owner-thread worker.
    ///
    /// This is intentionally narrower than comparing model IDs: two separately loaded
    /// workers may legitimately expose the same model fingerprint, while repeated
    /// requests for one resident profile must reuse the same worker allocation.
    pub fn is_same_worker(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.inner, &other.inner)
    }

    /// Returns the bounded speculative-lane state for this exact resident
    /// worker. No queue depths or timing measurements are exposed.
    pub fn speculative_admission_status(&self) -> SpeculativeAdmissionStatus {
        self.inner
            .speculative_admission
            .status(self.inner.closing.load(Ordering::Acquire))
    }

    /// Submit exact token IDs for in-process embedding on this model's owner
    /// worker. No text tokenization or generation-context mutation occurs.
    pub fn embed_batch(&self, request: EmbeddingBatchRequest) -> NativeResult<EmbeddingTicket> {
        validate_embedding_batch_request(&request, &self.status())?;
        let cancellation = Arc::new(AtomicBool::new(false));
        let (result_tx, result_rx) = bounded(1);
        let request_id = request.request_id().to_string();
        let admitted_request_sha256 = embedding_runtime::embedding_request_sha256(&request);
        let control = self.inner.admit_command(
            request_id.clone(),
            RequestClass::Embedding,
            RequestControls::Embedding {
                cancellation: Arc::clone(&cancellation),
            },
            |request_lease| WorkerCommand::EmbedBatch {
                request,
                admitted_request_sha256,
                result: result_tx,
                cancellation: Arc::clone(&cancellation),
                request_lease,
            },
            "submitting embeddings",
        )?;
        Ok(EmbeddingTicket {
            request_id,
            result: result_rx,
            control,
        })
    }

    pub fn generate(&self, request: GenerationRequest) -> NativeResult<GenerationTicket> {
        self.generate_with_admission(request, GenerationAdmissionClass::Foreground)
    }

    /// Begin one audio-native chat turn before the microphone has closed.
    ///
    /// The request supplies the stable conversation and response policy but no
    /// completed media payload. PCM blocks are projected into the same sequence
    /// as they arrive; `finish` appends the assistant suffix and starts decode.
    pub fn generate_incremental_audio(
        &self,
        request: GenerationRequest,
    ) -> NativeResult<IncrementalAudioGeneration> {
        self.generate_incremental_audio_resumable(request, None)
    }

    pub fn generate_incremental_audio_resumable(
        &self,
        request: GenerationRequest,
        resume_key: Option<String>,
    ) -> NativeResult<IncrementalAudioGeneration> {
        let status = self.status();
        validate_incremental_audio_request(&request, &status)?;
        let cancellation = Arc::new(AtomicBool::new(false));
        let reasoning_force = Arc::new(AtomicBool::new(false));
        // The queue limit bounds unread producer backlog, not utterance length.
        // One retained allocation is shared by the read cursor and WAV export;
        // it cannot outgrow the model's total audio-cell capacity. Actual prompt
        // admission still reserves completion/framing and checks every frame.
        let context_tokens = status
            .fingerprint
            .as_ref()
            .ok_or_else(|| {
                NativeError::new(
                    NativeErrorCode::ModelNotLoaded,
                    "audio context fingerprint is unavailable",
                )
            })?
            .context_tokens;
        let archive_samples = (context_tokens as usize)
            .checked_mul(INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES)
            .ok_or_else(|| {
                NativeError::new(
                    NativeErrorCode::PromptTooLarge,
                    "audio context capacity overflows",
                )
            })?;
        let audio = Arc::new(IncrementalAudioBuffer::with_archive_capacity(
            archive_samples,
        ));
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let (result_tx, result_rx) = bounded(1);
        let (resume_tx, resume_rx) = bounded(1);
        let request_id = request.request_id.clone();
        let control = self.inner.admit_generation(
            GenerationAdmissionClass::Foreground,
            request_id.clone(),
            RequestClass::Generation,
            RequestControls::Generation {
                cancellations: vec![("assistant".to_owned(), Arc::clone(&cancellation))],
                reasoning_forces: vec![("assistant".to_owned(), Arc::clone(&reasoning_force))],
            },
            |request_lease| WorkerCommand::GenerateIncrementalAudio {
                request,
                resume_key,
                audio: Arc::clone(&audio),
                resume_tx,
                event_tx,
                result_tx,
                cancellation,
                reasoning_force,
                request_lease,
            },
            "submitting incremental audio generation",
        )?;
        Ok(IncrementalAudioGeneration {
            input: audio,
            resume: resume_rx,
            ticket: Some(GenerationTicket {
                request_id,
                events: event_rx,
                result: result_rx,
                control,
            }),
        })
    }

    /// Submit one preemptible generation to the resident worker's single
    /// speculative lane. A foreground generation cancels this exact request.
    pub fn generate_speculative(
        &self,
        request: GenerationRequest,
    ) -> NativeResult<GenerationTicket> {
        self.generate_with_admission(request, GenerationAdmissionClass::Speculative)
    }

    fn generate_with_admission(
        &self,
        request: GenerationRequest,
        generation_admission: GenerationAdmissionClass,
    ) -> NativeResult<GenerationTicket> {
        if !request.media.is_empty() {
            return self.generate_multimodal(request, generation_admission);
        }
        let GenerationRequest {
            request_id,
            model_id,
            input,
            sampling,
            media: _,
            cached_prefix,
        } = request;
        let cases = match input {
            GenerationInput::Chat { messages, template } => vec![GenerationCase {
                case_id: "assistant".to_string(),
                input: GenerationInput::Chat { messages, template },
                sampling,
                cached_prefix,
            }],
            GenerationInput::Completion { prompts } => {
                if cached_prefix.is_some() && prompts.len() != 1 {
                    return Err(NativeError::new(
                        NativeErrorCode::InvalidConfig,
                        "a request-level cached prefix can only be used with one completion prompt",
                    ));
                }
                prompts
                    .into_iter()
                    .enumerate()
                    .map(|(index, prompt)| GenerationCase {
                        case_id: format!("completion-{index}"),
                        input: GenerationInput::Completion {
                            prompts: vec![prompt],
                        },
                        sampling: sampling.clone(),
                        cached_prefix: cached_prefix.clone(),
                    })
                    .collect()
            }
            GenerationInput::FillInMiddle { .. } => {
                return Err(NativeError::new(
                    NativeErrorCode::UnsupportedPromptForm,
                    "fill-in-middle generation is unavailable because this model has no verified FIM token contract",
                ));
            }
        };
        self.submit_generation_batch(
            GenerationBatchRequest {
                first_word_choices: None,
                request_id,
                model_id,
                media: Vec::new(),
                cases,
            },
            GenerationBatchAdmission::Compatibility,
            generation_admission,
        )
    }

    /// Submit an ordered family of independently sampled raw generation cases.
    pub fn generate_batch(
        &self,
        request: GenerationBatchRequest,
    ) -> NativeResult<GenerationTicket> {
        self.submit_generation_batch(
            request,
            GenerationBatchAdmission::ExactBatch,
            GenerationAdmissionClass::Foreground,
        )
    }

    fn submit_generation_batch(
        &self,
        request: GenerationBatchRequest,
        admission: GenerationBatchAdmission,
        generation_admission: GenerationAdmissionClass,
    ) -> NativeResult<GenerationTicket> {
        let status = self.status();
        validate_generation_batch_request(&request, &status)?;
        let exact_cell_budget = exact_token_budget_for_submission(&request, &status)?;
        if !self.inner.worker_identity.kv_unified
            && (request.cases.len() != 1
                || exact_cell_budget.is_none()
                || request
                    .cases
                    .iter()
                    .any(|case| case.cached_prefix.is_some()))
        {
            return Err(NativeError::new(
                NativeErrorCode::UnsupportedParameter,
                "independent KV streams require one uncached exact-token case per submission",
            ));
        }
        let mut cancellations = Vec::with_capacity(request.cases.len());
        let mut reasoning_forces = Vec::with_capacity(request.cases.len());
        for _ in &request.cases {
            cancellations.push(Arc::new(AtomicBool::new(false)));
            reasoning_forces.push(Arc::new(AtomicBool::new(false)));
        }
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let (result_tx, result_rx) = bounded(1);
        let request_id = request.request_id.clone();
        let owned_cancellations = request
            .cases
            .iter()
            .zip(&cancellations)
            .map(|(case, flag)| (case.case_id.clone(), Arc::clone(flag)))
            .collect();
        let owned_reasoning_forces = request
            .cases
            .iter()
            .zip(&reasoning_forces)
            .map(|(case, flag)| (case.case_id.clone(), Arc::clone(flag)))
            .collect();
        let control = self.inner.admit_generation(
            generation_admission,
            request_id.clone(),
            RequestClass::Generation,
            RequestControls::Generation {
                cancellations: owned_cancellations,
                reasoning_forces: owned_reasoning_forces,
            },
            |request_lease| WorkerCommand::GenerateBatch {
                request,
                exact_cell_budget,
                admission,
                event_tx,
                result_tx,
                cancellations,
                reasoning_forces,
                request_lease,
            },
            "submitting an exact generation batch",
        )?;
        Ok(GenerationTicket {
            request_id,
            events: event_rx,
            result: result_rx,
            control,
        })
    }

    fn generate_multimodal(
        &self,
        request: GenerationRequest,
        generation_admission: GenerationAdmissionClass,
    ) -> NativeResult<GenerationTicket> {
        validate_generation_request(&request, &self.status())?;
        let cancellation = Arc::new(AtomicBool::new(false));
        let reasoning_force = Arc::new(AtomicBool::new(false));
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let (result_tx, result_rx) = bounded(1);
        let request_id = request.request_id.clone();
        let owned_cancellations = vec![("assistant".to_owned(), Arc::clone(&cancellation))];
        let owned_reasoning_forces = vec![("assistant".to_owned(), Arc::clone(&reasoning_force))];
        let control = self.inner.admit_generation(
            generation_admission,
            request_id.clone(),
            RequestClass::Generation,
            RequestControls::Generation {
                cancellations: owned_cancellations,
                reasoning_forces: owned_reasoning_forces,
            },
            |request_lease| WorkerCommand::GenerateMultimodal {
                request,
                event_tx,
                result_tx,
                cancellation,
                reasoning_force,
                request_lease,
            },
            "submitting multimodal generation",
        )?;
        Ok(GenerationTicket {
            request_id,
            events: event_rx,
            result: result_rx,
            control,
        })
    }

    fn require_unified_kv(&self) -> NativeResult<()> {
        if self.inner.worker_identity.kv_unified {
            Ok(())
        } else {
            Err(NativeError::new(
                NativeErrorCode::UnsupportedParameter,
                "shared-prefix and controlled generation require unified KV storage",
            ))
        }
    }

    pub fn generate_shared_prefix(
        &self,
        request: SharedPrefixBatchRequest,
    ) -> NativeResult<GenerationTicket> {
        self.require_unified_kv()?;
        validate_batch_request(&request, &self.status())?;
        let mut flags = Vec::with_capacity(request.branches.len());
        let mut reasoning_flags = Vec::with_capacity(request.branches.len());
        for _ in &request.branches {
            flags.push(Arc::new(AtomicBool::new(false)));
            reasoning_flags.push(Arc::new(AtomicBool::new(false)));
        }
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let (result_tx, result_rx) = bounded(1);
        let request_id = request.request_id.clone();
        let owned_cancellations = request
            .branches
            .iter()
            .zip(&flags)
            .map(|(branch, flag)| (branch.branch_id.clone(), Arc::clone(flag)))
            .collect();
        let owned_reasoning_forces = request
            .branches
            .iter()
            .zip(&reasoning_flags)
            .map(|(branch, flag)| (branch.branch_id.clone(), Arc::clone(flag)))
            .collect();
        let control = self.inner.admit_foreground_generation(
            request_id.clone(),
            RequestClass::Generation,
            RequestControls::Generation {
                cancellations: owned_cancellations,
                reasoning_forces: owned_reasoning_forces,
            },
            |request_lease| WorkerCommand::Generate {
                request,
                event_tx,
                result_tx,
                cancellations: flags,
                reasoning_forces: reasoning_flags,
                request_lease,
            },
            "submitting shared-prefix generation",
        )?;
        Ok(GenerationTicket {
            request_id,
            events: event_rx,
            result: result_rx,
            control,
        })
    }

    pub fn cancel(&self, request_id: &str, branch_id: Option<&str>) -> usize {
        let Some(active) = self.inner.requests.active(request_id) else {
            return 0;
        };
        match (active.class(), branch_id) {
            (RequestClass::Generation | RequestClass::ControlledGeneration, Some(branch_id)) => {
                usize::from(active.cancel_named(branch_id))
            }
            (RequestClass::Generation | RequestClass::ControlledGeneration, None) => {
                active.cancel_all()
            }
            (
                RequestClass::Embedding
                | RequestClass::ResidualTraining
                | RequestClass::ResidualEvaluation,
                None,
            ) => active.cancel_all(),
            (
                RequestClass::Embedding
                | RequestClass::ResidualTraining
                | RequestClass::ResidualEvaluation,
                Some(_),
            ) => 0,
        }
    }

    pub fn skip_reasoning(&self, request_id: &str, branch_id: Option<&str>) -> usize {
        let Some(active) = self.inner.requests.active(request_id) else {
            return 0;
        };
        if active.class() != RequestClass::Generation {
            return 0;
        }
        match branch_id {
            Some(branch_id) => usize::from(active.force_reasoning_exit(branch_id)),
            None => active.force_all_reasoning_exits(),
        }
    }

    pub fn snapshot_sequence(&self, sequence_id: i32) -> NativeResult<SequenceStateBlob> {
        self.snapshot_sequence_if_fits(sequence_id, usize::MAX)?
            .ok_or_else(|| {
                NativeError::new(
                    NativeErrorCode::CacheIncompatible,
                    "sequence exceeds addressable memory",
                )
            })
    }

    /// Checks the native export size before allocating or copying any KV bytes.
    /// Oversized automatic checkpoints leave the resident sequence untouched.
    pub fn snapshot_sequence_if_fits(
        &self,
        sequence_id: i32,
        max_bytes: usize,
    ) -> NativeResult<Option<SequenceStateBlob>> {
        self.snapshot_sequence_internal(sequence_id, max_bytes, false, None, None)
    }

    /// Export the latest retained conversation without re-evaluating its prompt.
    /// Call only from idle persistence work: native serialization occupies this worker.
    pub fn snapshot_conversation_if_fits(
        &self,
        max_bytes: usize,
    ) -> NativeResult<Option<SequenceStateBlob>> {
        self.snapshot_sequence_internal(0, max_bytes, true, None, None)
    }

    pub fn resident_conversation_covers_cells(
        &self,
        cells: Vec<MultimodalPrefixCell>,
    ) -> NativeResult<bool> {
        self.inner.ensure_accepting()?;
        let (response, receiver) = bounded(1);
        self.inner.send_command(
            WorkerCommand::InspectConversation { cells, response },
            "checking resident conversation",
        )?;
        receiver.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native conversation probe stopped: {error}"),
            )
        })?
    }

    /// Read-only ownership probe. No KV export, disk access, or model evaluation.
    pub fn inspect_resident_conversation(
        &self,
        request_id: Option<&str>,
    ) -> NativeResult<ResidentConversationInspection> {
        self.inner.ensure_accepting()?;
        let (response, receiver) = bounded(1);
        self.inner.send_command(
            WorkerCommand::InspectCommittedConversation {
                request_id: request_id.map(str::to_owned),
                response,
            },
            "checking committed resident conversation",
        )?;
        receiver.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native committed conversation probe stopped: {error}"),
            )
        })?
    }

    pub fn snapshot_conversation_for_request_if_fits(
        &self,
        request_id: &str,
        max_bytes: usize,
    ) -> NativeResult<Option<SequenceStateBlob>> {
        self.snapshot_sequence_internal(0, max_bytes, true, Some(request_id.to_owned()), None)
    }

    /// Idle persistence yields when a foreground caller is waiting. Native
    /// copying settles before return; partial exports are never published.
    pub fn snapshot_conversation_for_request_if_idle(
        &self,
        request_id: &str,
        max_bytes: usize,
        foreground_waiters: Arc<AtomicUsize>,
    ) -> NativeResult<Option<SequenceStateBlob>> {
        self.snapshot_sequence_internal(
            0,
            max_bytes,
            true,
            Some(request_id.to_owned()),
            Some(foreground_waiters),
        )
    }

    fn snapshot_sequence_internal(
        &self,
        sequence_id: i32,
        max_bytes: usize,
        conversation: bool,
        expected_request_id: Option<String>,
        foreground_waiters: Option<Arc<AtomicUsize>>,
    ) -> NativeResult<Option<SequenceStateBlob>> {
        self.inner.ensure_accepting()?;
        let (response_tx, response_rx) = bounded(1);
        self.inner.send_command(
            WorkerCommand::Snapshot {
                foreground_waiters,
                expected_request_id,
                conversation,
                sequence_id,
                max_bytes,
                response: response_tx,
            },
            "submitting a sequence snapshot",
        )?;
        response_rx.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native model worker dropped the snapshot response: {error}"),
            )
        })?
    }

    pub fn restore_sequence(
        &self,
        state: SequenceStateBlob,
        destination_sequence_id: i32,
    ) -> NativeResult<SequenceRestoreKind> {
        self.restore_sequence_internal(state, destination_sequence_id, None)?
            .ok_or_else(|| {
                NativeError::new(
                    NativeErrorCode::Internal,
                    "unconditional restore was skipped",
                )
            })
    }

    /// Imports only if no generation or restore has changed the worker since
    /// inspection. The comparison and import execute in one worker command.
    pub fn restore_sequence_if_revision(
        &self,
        state: SequenceStateBlob,
        destination_sequence_id: i32,
        expected_revision: u64,
    ) -> NativeResult<Option<SequenceRestoreKind>> {
        self.restore_sequence_internal(state, destination_sequence_id, Some(expected_revision))
    }

    fn restore_sequence_internal(
        &self,
        state: SequenceStateBlob,
        destination_sequence_id: i32,
        expected_revision: Option<u64>,
    ) -> NativeResult<Option<SequenceRestoreKind>> {
        self.inner.ensure_accepting()?;
        let (response_tx, response_rx) = bounded(1);
        self.inner.send_command(
            WorkerCommand::Restore {
                state,
                destination_sequence_id,
                expected_revision,
                response: response_tx,
            },
            "submitting a sequence restore",
        )?;
        response_rx.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native model worker dropped the restore response: {error}"),
            )
        })?
    }

    /// Compile audio encoding without evaluating any language-model tokens or
    /// changing resident conversation state. Serialized with normal projection.
    pub fn warm_audio_projector(&self) -> NativeResult<bool> {
        self.inner.ensure_accepting()?;
        let (response_tx, response_rx) = bounded(1);
        self.inner.send_command(
            WorkerCommand::WarmAudioProjector {
                response: response_tx,
            },
            "submitting audio projector warmup",
        )?;
        response_rx.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native model worker dropped the projector warmup response: {error}"),
            )
        })?
    }

    pub fn prefill_shared_prefix(
        &self,
        request: SharedPrefixBatchRequest,
    ) -> NativeResult<SequenceStateBlob> {
        self.prefill_shared_prefix_internal(request, None, true)?
            .and_then(|prepared| prepared.snapshot)
            .ok_or_else(|| {
                NativeError::new(
                    NativeErrorCode::Internal,
                    "unconditional prefill was skipped",
                )
            })
    }

    /// Prepares only if the inspected worker revision is still current. A
    /// superseded background warm returns None without evicting any live state.
    pub fn prefill_shared_prefix_if_revision(
        &self,
        request: SharedPrefixBatchRequest,
        expected_revision: u64,
    ) -> NativeResult<Option<SequenceStateBlob>> {
        Ok(self
            .prefill_shared_prefix_internal(request, Some(expected_revision), true)?
            .and_then(|prepared| prepared.snapshot))
    }

    /// Evaluate the reusable prefix in worker-owned RAM without exporting KV.
    /// A foreground call must never wait for serialization of a cold prefix.
    /// Committed conversations are checkpointed separately during idle/shutdown.
    pub fn prefill_resident_prefix_if_revision(
        &self,
        request: SharedPrefixBatchRequest,
        expected_revision: u64,
    ) -> NativeResult<Option<usize>> {
        Ok(self
            .prefill_shared_prefix_internal(request, Some(expected_revision), false)?
            .map(|prepared| prepared.token_count))
    }

    fn prefill_shared_prefix_internal(
        &self,
        request: SharedPrefixBatchRequest,
        expected_revision: Option<u64>,
        export_snapshot: bool,
    ) -> NativeResult<Option<PreparedResidentPrefix>> {
        self.require_unified_kv()?;
        self.inner.ensure_accepting()?;
        validate_batch_request(&request, &self.status())?;
        // The explicit common_messages define this snapshot; we do not infer
        // it by intersecting probe branches. One admitted branch is enough
        // for a single-sequence profile (the validator still rejects zero).
        let (response_tx, response_rx) = bounded(1);
        self.inner.send_command(
            WorkerCommand::PrefillPrefix {
                request,
                expected_revision,
                export_snapshot,
                response: response_tx,
            },
            "submitting prefix prefill",
        )?;
        response_rx.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native model worker dropped the prefill response: {error}"),
            )
        })?
    }

    pub fn tokenize_messages(&self, messages: Vec<ChatMessage>) -> NativeResult<TokenizedPrompt> {
        self.tokenize_messages_with_template(messages, ChatTemplateChoice::ModelDefault)
    }

    pub fn tokenize_messages_with_template(
        &self,
        messages: Vec<ChatMessage>,
        chat_template: ChatTemplateChoice,
    ) -> NativeResult<TokenizedPrompt> {
        self.inner.ensure_accepting()?;
        let (response_tx, response_rx) = bounded(1);
        self.inner.send_command(
            WorkerCommand::Tokenize {
                messages,
                chat_template,
                response: response_tx,
            },
            "submitting tokenization",
        )?;
        response_rx.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native model worker stopped during tokenization: {error}"),
            )
        })?
    }

    pub fn prepare_input(&self, input: GenerationInput) -> NativeResult<Vec<PreparedPrompt>> {
        self.inner.ensure_accepting()?;
        let (response_tx, response_rx) = bounded(1);
        self.inner.send_command(
            WorkerCommand::PrepareInput {
                input,
                response: response_tx,
            },
            "submitting prompt preparation",
        )?;
        response_rx.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native model worker stopped during prompt preparation: {error}"),
            )
        })?
    }

    /// Count the exact rendered prompt, including projected media positions,
    /// without evaluating tokens or changing any resident KV/checkpoint state.
    /// Future microphone samples and completion tokens need a separate budget.
    pub fn measure_prompt_tokens(
        &self,
        input: GenerationInput,
        media: Vec<MediaInput>,
    ) -> NativeResult<usize> {
        self.inner.ensure_accepting()?;
        validate_multimodal_input(&input, media.len())?;
        let (response_tx, response_rx) = bounded(1);
        self.inner.send_command(
            WorkerCommand::MeasurePrompt {
                input,
                media,
                response: response_tx,
            },
            "submitting prompt measurement",
        )?;
        response_rx.recv().map_err(|error| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                format!("native model worker stopped during prompt measurement: {error}"),
            )
        })?
    }
}

impl ModelArtifactGuard {
    fn open(
        path: &std::path::Path,
        label: &'static str,
        caller_expected_sha256: Option<&str>,
        caller_expected_file_identity: Option<&str>,
    ) -> NativeResult<Self> {
        let file = open_guarded_artifact(path).map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelMissing,
                format!("failed to open {label} {}: {error}", path.display()),
            )
        })?;
        let metadata = file.metadata().map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to inspect {label} {}: {error}", path.display()),
            )
        })?;
        if !metadata.is_file() {
            return Err(NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("{label} is not a regular file: {}", path.display()),
            ));
        }
        let initial_state = artifact_file_state(&metadata);
        let path_state = artifact_path_state(path, label)?;
        if path_state != initial_state {
            return Err(artifact_changed_error(
                label,
                path,
                "path identity changed while opening the artifact",
            ));
        }

        #[cfg(windows)]
        let lock_error = {
            // The deny-write/delete share mode is mandatory and stronger than
            // an advisory range lock. Take the latter when available, but do
            // not make strict authority depend on duplicate lock semantics.
            let _ = Fs4FileExt::try_lock_shared(&file);
            None
        };
        #[cfg(not(windows))]
        let lock_error = Fs4FileExt::try_lock_shared(&file)
            .err()
            .map(|error| format!("cooperative shared lock unavailable: {error}"));
        let observed_file_identity = artifact_file_identity(&initial_state);
        #[cfg(all(test, unix))]
        let payload_bytes_read = std::sync::atomic::AtomicU64::new(0);
        let reusable_digest = if cfg!(unix) {
            caller_expected_sha256
                .zip(caller_expected_file_identity)
                .and_then(|(digest, identity)| {
                    (identity == observed_file_identity).then(|| digest.to_owned())
                })
        } else {
            None
        };
        #[cfg(all(test, unix))]
        let expected_sha256 = match reusable_digest {
            Some(digest) => digest,
            None => hash_open_artifact(&file, label, path, &payload_bytes_read)?,
        };
        #[cfg(not(all(test, unix)))]
        let expected_sha256 = match reusable_digest {
            Some(digest) => digest,
            None => hash_open_artifact(&file, label, path)?,
        };
        let state_after_hash = file
            .metadata()
            .map(|value| artifact_file_state(&value))
            .map_err(|error| {
                NativeError::new(
                    NativeErrorCode::ModelInvalid,
                    format!("failed to re-inspect {label} {}: {error}", path.display()),
                )
            })?;
        if state_after_hash != initial_state || artifact_path_state(path, label)? != initial_state {
            return Err(artifact_changed_error(
                label,
                path,
                "identity or metadata changed while computing the initial SHA-256",
            ));
        }
        if let Some(expected) = caller_expected_sha256
            && expected != expected_sha256
        {
            return Err(NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!(
                    "{label} {} has SHA-256 {expected_sha256}, expected {expected}",
                    path.display()
                ),
            ));
        }

        let pinned_load_path = pinned_artifact_load_path(&file, &initial_state, path);
        let mut strict_errors = Vec::with_capacity(2);
        if let Some(error) = lock_error {
            strict_errors.push(error);
        }
        if pinned_load_path.is_none() {
            strict_errors.push(
                "this platform cannot make llama.cpp reopen the held artifact handle".to_string(),
            );
        }
        let strict_binding_error = (!strict_errors.is_empty()).then(|| strict_errors.join("; "));

        Ok(Self {
            label,
            original_path: path.to_path_buf(),
            load_path: pinned_load_path.unwrap_or_else(|| path.to_path_buf()),
            file,
            initial_state,
            expected_sha256,
            #[cfg(all(test, unix))]
            payload_bytes_read,
            strict_binding_error,
        })
    }

    fn verify_identity(&self) -> NativeResult<()> {
        let held_state = self.file.metadata().map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!(
                    "failed to re-inspect held {} {}: {error}",
                    self.label,
                    self.original_path.display()
                ),
            )
        })?;
        if artifact_file_state(&held_state) != self.initial_state {
            return Err(artifact_changed_error(
                self.label,
                &self.original_path,
                "held file identity or metadata changed",
            ));
        }
        if artifact_path_state(&self.original_path, self.label)? != self.initial_state {
            return Err(artifact_changed_error(
                self.label,
                &self.original_path,
                "configured path no longer names the held file",
            ));
        }
        Ok(())
    }

    fn verify_strict_unchanged(&self) -> NativeResult<()> {
        if let Some(error) = &self.strict_binding_error {
            return Err(NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!(
                    "{} {} cannot support strict generation authority: {error}",
                    self.label,
                    self.original_path.display()
                ),
            ));
        }
        self.verify_identity()
    }

    #[cfg(all(test, unix))]
    fn payload_bytes_read(&self) -> u64 {
        self.payload_bytes_read.load(Ordering::Relaxed)
    }
}

impl ModelArtifactGuards {
    fn open(config: &NativeModelConfig) -> NativeResult<Self> {
        let model = ModelArtifactGuard::open(
            &config.model_path,
            "model",
            config.expected_model_sha256.as_deref(),
            config.expected_model_file_identity.as_deref(),
        )?;
        let projector = config
            .mmproj_path
            .as_deref()
            .map(|path| {
                ModelArtifactGuard::open(
                    path,
                    "multimodal projector",
                    config.expected_mmproj_sha256.as_deref(),
                    config.expected_mmproj_file_identity.as_deref(),
                )
            })
            .transpose()?;
        Ok(Self { model, projector })
    }

    fn verify_loaded_identities(&self) -> NativeResult<()> {
        self.model.verify_identity()?;
        if let Some(projector) = &self.projector {
            projector.verify_identity()?;
        }
        Ok(())
    }

    fn verify_strict_unchanged(&self, fingerprint: &ModelFingerprint) -> NativeResult<()> {
        if fingerprint.model_sha256 != self.model.expected_sha256 {
            return Err(generation_verification_error(
                "resident fingerprint no longer matches the held model artifact",
            ));
        }
        match (&self.projector, &fingerprint.multimodal_projector_sha256) {
            (Some(projector), Some(fingerprint_sha256))
                if fingerprint_sha256 == &projector.expected_sha256 => {}
            (None, None) => {}
            _ => {
                return Err(generation_verification_error(
                    "resident fingerprint no longer matches the held projector artifact",
                ));
            }
        }
        self.model.verify_strict_unchanged()?;
        if let Some(projector) = &self.projector {
            projector.verify_strict_unchanged()?;
        }
        // Recheck the first artifact after checking the second, narrowing the
        // cross-artifact mutation window without pretending filesystem atomicity.
        self.model.verify_identity()?;
        Ok(())
    }
}

/// File-version identity for an acquisition adapter that has verified bytes
/// through an open file. This is metadata, not proof of content verification.
/// Capture it from that same descriptor before and after verification; native
/// loading rechecks it before reusing the supplied digest.
#[must_use]
pub fn model_artifact_file_identity(metadata: &Metadata) -> String {
    artifact_file_identity(&artifact_file_state(metadata))
}

fn artifact_file_identity(state: &ArtifactFileState) -> String {
    // Exact metadata equality needs no cryptographic operation.
    format!("native-file-v2:{state:?}")
}

#[cfg(unix)]
fn artifact_file_state(metadata: &Metadata) -> ArtifactFileState {
    use std::os::unix::fs::MetadataExt as _;
    ArtifactFileState {
        device: metadata.dev(),
        inode: metadata.ino(),
        length: metadata.len(),
        modified_seconds: metadata.mtime(),
        modified_nanoseconds: metadata.mtime_nsec(),
        changed_seconds: metadata.ctime(),
        changed_nanoseconds: metadata.ctime_nsec(),
    }
}

#[cfg(windows)]
fn artifact_file_state(metadata: &Metadata) -> ArtifactFileState {
    use std::os::windows::fs::MetadataExt as _;
    ArtifactFileState {
        length: metadata.file_size(),
        created: metadata.creation_time(),
        modified: metadata.last_write_time(),
        attributes: metadata.file_attributes(),
    }
}

#[cfg(not(any(unix, windows)))]
fn artifact_file_state(metadata: &Metadata) -> ArtifactFileState {
    ArtifactFileState {
        length: metadata.len(),
        modified: metadata.modified().ok(),
        readonly: metadata.permissions().readonly(),
    }
}

fn artifact_path_state(path: &std::path::Path, label: &str) -> NativeResult<ArtifactFileState> {
    std::fs::metadata(path)
        .map(|metadata| artifact_file_state(&metadata))
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to inspect {label} path {}: {error}", path.display()),
            )
        })
}

#[cfg(windows)]
fn open_guarded_artifact(path: &std::path::Path) -> std::io::Result<File> {
    use std::os::windows::fs::OpenOptionsExt as _;
    const FILE_SHARE_READ: u32 = 0x0000_0001;
    std::fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ)
        .open(path)
}

#[cfg(not(windows))]
fn open_guarded_artifact(path: &std::path::Path) -> std::io::Result<File> {
    File::open(path)
}

#[cfg(unix)]
fn pinned_artifact_load_path(
    file: &File,
    expected_state: &ArtifactFileState,
    _original_path: &std::path::Path,
) -> Option<std::path::PathBuf> {
    use std::os::fd::AsRawFd as _;
    ["/dev/fd", "/proc/self/fd"].into_iter().find_map(|root| {
        let candidate = std::path::PathBuf::from(root).join(file.as_raw_fd().to_string());
        let probe = File::open(&candidate).ok()?;
        (artifact_file_state(&probe.metadata().ok()?) == *expected_state).then_some(candidate)
    })
}

#[cfg(windows)]
fn pinned_artifact_load_path(
    _file: &File,
    _expected_state: &ArtifactFileState,
    _original_path: &std::path::Path,
) -> Option<std::path::PathBuf> {
    // Deny-write/delete sharing improves legacy load stability, but a caller
    // path is not a handle-derived reopen path and the metadata above lacks a
    // volume/file identity. Keep legacy loading available while refusing to
    // mint strict authority until both properties are implemented and tested.
    None
}

#[cfg(not(any(unix, windows)))]
fn pinned_artifact_load_path(
    _file: &File,
    _expected_state: &ArtifactFileState,
    _original_path: &std::path::Path,
) -> Option<std::path::PathBuf> {
    None
}

#[cfg(unix)]
fn read_artifact_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::unix::fs::FileExt as _;
    file.read_at(buffer, offset)
}

#[cfg(windows)]
fn read_artifact_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::os::windows::fs::FileExt as _;
    file.seek_read(buffer, offset)
}

#[cfg(not(any(unix, windows)))]
fn read_artifact_at(file: &File, buffer: &mut [u8], offset: u64) -> std::io::Result<usize> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let mut reader = file.try_clone()?;
    reader.seek(SeekFrom::Start(offset))?;
    reader.read(buffer)
}

#[cfg(not(all(test, unix)))]
fn hash_open_artifact(file: &File, label: &str, path: &std::path::Path) -> NativeResult<String> {
    hash_open_artifact_with_read_observer(file, label, path, |_| {})
}

#[cfg(all(test, unix))]
fn hash_open_artifact(
    file: &File,
    label: &str,
    path: &std::path::Path,
    payload_bytes_read: &std::sync::atomic::AtomicU64,
) -> NativeResult<String> {
    hash_open_artifact_with_read_observer(file, label, path, |read| {
        payload_bytes_read.fetch_add(read as u64, Ordering::Relaxed);
    })
}

fn hash_open_artifact_with_read_observer(
    file: &File,
    label: &str,
    path: &std::path::Path,
    mut observe_read: impl FnMut(usize),
) -> NativeResult<String> {
    let mut hasher = Sha256::new();
    let mut buffer = vec![0_u8; 1024 * 1024];
    let mut offset = 0_u64;
    loop {
        let read = read_artifact_at(file, &mut buffer, offset).map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed while hashing {label} {}: {error}", path.display()),
            )
        })?;
        if read == 0 {
            break;
        }
        observe_read(read);
        hasher.update(&buffer[..read]);
        offset = offset.checked_add(read as u64).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("{label} {} is too large to hash safely", path.display()),
            )
        })?;
    }
    Ok(format!("{:x}", hasher.finalize()))
}

fn artifact_changed_error(label: &str, path: &std::path::Path, detail: &str) -> NativeError {
    NativeError::new(
        NativeErrorCode::ModelInvalid,
        format!(
            "{label} {} changed across the trusted load/generation boundary: {detail}",
            path.display()
        ),
    )
}

struct WorkerLanes {
    command_rx: Receiver<WorkerCommand>,
    speculative_rx: Receiver<SpeculativeWorkerCommand>,
    shutdown_rx: Receiver<()>,
    admission: Arc<Mutex<()>>,
    speculative_admission: Arc<SpeculativeAdmission>,
}

fn run_worker(
    config: NativeModelConfig,
    lanes: WorkerLanes,
    ready_tx: Sender<NativeResult<()>>,
    status: Arc<RwLock<ResidentModelStatus>>,
    worker_identity: Arc<WorkerIdentity>,
) {
    let load_started = Instant::now();
    let _decode_lifetime = worker_identity.cooperative_decodes.worker_lifetime();
    let _export_lifetime = state_buffer::bind_worker_exports(&worker_identity.exports);
    let WorkerLanes {
        command_rx,
        speculative_rx,
        shutdown_rx,
        admission,
        speculative_admission,
    } = lanes;
    let backend_started = Instant::now();
    let backend = match backend() {
        Ok(backend) => backend,
        Err(error) => {
            set_status_state(&status, ModelRuntimeState::Failed, 0);
            let _ = ready_tx.send(Err(error));
            return;
        }
    };
    let backend_us = elapsed_micros(backend_started);
    let configured_gpu_layers = if config.gpu_layers < 0 {
        u32::MAX
    } else {
        config.gpu_layers as u32
    };
    let gpu_layers = match config.device {
        NativeDevice::Cpu => 0,
        NativeDevice::Auto | NativeDevice::Metal if backend.supports_gpu_offload() => {
            configured_gpu_layers
        }
        NativeDevice::Metal => {
            let error = NativeError::new(
                NativeErrorCode::InvalidConfig,
                "Metal was requested but this build has no GPU offload backend",
            );
            set_status_state(&status, ModelRuntimeState::Failed, 0);
            let _ = ready_tx.send(Err(error));
            return;
        }
        NativeDevice::Auto => 0,
    };
    let execution_backend = if gpu_layers == 0 {
        "cpu"
    } else if backend.supports_gpu_offload() {
        "metal"
    } else {
        "cpu"
    };
    let mut model_params = LlamaModelParams::default().with_n_gpu_layers(gpu_layers);
    if config.device == NativeDevice::Cpu {
        model_params = match model_params.with_devices(&[]) {
            Ok(model_params) => model_params,
            Err(error) => {
                let error = NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    format!("failed to configure the CPU-only native backend: {error}"),
                );
                set_status_state(&status, ModelRuntimeState::Failed, 0);
                let _ = ready_tx.send(Err(error));
                return;
            }
        };
    }
    let artifact_open_started = Instant::now();
    let artifacts = match ModelArtifactGuards::open(&config) {
        Ok(artifacts) => artifacts,
        Err(error) => {
            set_status_state(&status, ModelRuntimeState::Failed, 0);
            let _ = ready_tx.send(Err(error));
            return;
        }
    };
    let artifact_open_us = elapsed_micros(artifact_open_started);
    let model_load_started = Instant::now();
    let model = match LlamaModel::load_from_file(backend, &artifacts.model.load_path, &model_params)
    {
        Ok(model) => model,
        Err(error) => {
            let error = NativeError::new(
                NativeErrorCode::ModelLoadFailed,
                format!("failed to load {}: {error}", config.model_path.display()),
            );
            set_status_state(&status, ModelRuntimeState::Failed, 0);
            let _ = ready_tx.send(Err(error));
            return;
        }
    };
    let model_load_us = elapsed_micros(model_load_started);
    let projector_load_started = Instant::now();
    let multimodal = match artifacts.projector.as_ref() {
        Some(artifact) => {
            let Some(load_path) = artifact.load_path.to_str() else {
                let error = NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    "pinned multimodal projector path is not valid UTF-8",
                );
                set_status_state(&status, ModelRuntimeState::Failed, 0);
                let _ = ready_tx.send(Err(error));
                return;
            };
            let params = MtmdContextParams {
                use_gpu: config.device != NativeDevice::Cpu,
                n_threads: native_thread_count(),
                ..MtmdContextParams::default()
            };
            match MtmdContext::init_from_file(load_path, &model, &params) {
                Ok(context) => Some(context),
                Err(error) => {
                    let error = NativeError::new(
                        NativeErrorCode::ModelLoadFailed,
                        format!(
                            "failed to load multimodal projector {}: {error}",
                            artifact.original_path.display()
                        ),
                    );
                    set_status_state(&status, ModelRuntimeState::Failed, 0);
                    let _ = ready_tx.send(Err(error));
                    return;
                }
            }
        }
        None => None,
    };
    let projector_load_us = elapsed_micros(projector_load_started);
    let artifact_verify_started = Instant::now();
    if let Err(error) = artifacts.verify_loaded_identities() {
        set_status_state(&status, ModelRuntimeState::Failed, 0);
        let _ = ready_tx.send(Err(error));
        return;
    }
    let artifact_verify_us = elapsed_micros(artifact_verify_started);
    let context_create_started = Instant::now();
    let context_tokens = config.context_tokens.min(model.n_ctx_train()).max(512);
    let context_params = generation_context_params(&config, context_tokens);
    let (rope_config_sha256, kv_layout_sha256) = context_fingerprints(&context_params);
    let mut context = match model.new_context(backend, context_params) {
        Ok(context) => context,
        Err(error) => {
            let error = NativeError::new(
                NativeErrorCode::ContextCreateFailed,
                format!("failed to create llama.cpp context: {error}"),
            );
            set_status_state(&status, ModelRuntimeState::Failed, 0);
            let _ = ready_tx.send(Err(error));
            return;
        }
    };
    let context_create_us = elapsed_micros(context_create_started);
    let fingerprint_started = Instant::now();
    let fingerprint = match fingerprint_model(
        &config,
        &model,
        &artifacts,
        execution_backend,
        context.n_ctx(),
        rope_config_sha256,
        kv_layout_sha256,
    ) {
        Ok(fingerprint) => fingerprint,
        Err(error) => {
            set_status_state(&status, ModelRuntimeState::Failed, 0);
            let _ = ready_tx.send(Err(error));
            return;
        }
    };
    let fingerprint_us = elapsed_micros(fingerprint_started);
    let load_metrics = NativeModelLoadMetrics {
        total_us: elapsed_micros(load_started),
        backend_us,
        artifact_open_us,
        model_load_us,
        projector_load_us,
        artifact_verify_us,
        context_create_us,
        fingerprint_us,
    };
    if let Ok(mut current) = status.write() {
        let media_kinds = multimodal
            .as_ref()
            .map_or_else(Vec::new, media_kinds_for_context);
        current.state = ModelRuntimeState::Ready;
        current.descriptor = Some(describe_model(
            &config,
            &model,
            &fingerprint,
            media_kinds,
            load_metrics,
            artifact_file_identity(&artifacts.model.initial_state),
            artifacts
                .projector
                .as_ref()
                .map(|artifact| artifact_file_identity(&artifact.initial_state)),
        ));
        current.fingerprint = Some(fingerprint.clone());
    }
    let _ = ready_tx.send(Ok(()));
    let mut sequence_token_counts = HashMap::<i32, usize>::new();
    let mut sequence_token_ids = HashMap::<i32, Vec<i32>>::new();
    let resident_prefix_binding = ResidentTextPrefixBinding::new(&fingerprint, &worker_identity);
    let mut resident_text_prefix = ResidentTextPrefixCache::new(resident_prefix_binding.clone());
    let mut resident_audio_checkpoint: Option<ResidentAudioCheckpoint> = None;
    let mut resident_audio_text_prefix: Option<ResidentAudioTextPrefix> = None;
    let mut conversation_revision = 0_u64;
    let mut audio_projector_warmed = false;
    let mut controlled_token_contract = None;
    let mut token_choice_root = token_choices::RootCheckpoint::default();
    let mut embedding_call_sequence = 0_u64;
    let mut controlled_call_sequence = 0_u64;
    let mut deferred_commands = VecDeque::new();
    loop {
        let (command, command_class, speculative_permit) = match if !shutdown_rx.is_empty() {
            None
        } else {
            deferred_commands
                .pop_front()
                .or_else(|| receive_worker_command(&command_rx, &speculative_rx, &shutdown_rx))
        } {
            Some(ReceivedWorkerCommand {
                command,
                class,
                speculative_permit,
            }) => (command, class, speculative_permit),
            None => {
                for deferred in deferred_commands.drain(..) {
                    reject_queued_command(deferred.command);
                }
                reject_queued_commands(&command_rx, &speculative_rx);
                break;
            }
        };
        let _speculative_permit = speculative_permit;
        if !matches!(
            &command,
            WorkerCommand::InspectControlledIdentity { .. }
                | WorkerCommand::InspectConversation { .. }
                | WorkerCommand::InspectCommittedConversation { .. }
                | WorkerCommand::Snapshot { .. }
                | WorkerCommand::Restore { .. }
                | WorkerCommand::PrefillPrefix { .. }
                | WorkerCommand::Tokenize { .. }
                | WorkerCommand::PrepareInput { .. }
                | WorkerCommand::MeasurePrompt { .. }
                | WorkerCommand::WarmAudioProjector { .. }
        ) {
            conversation_revision = conversation_revision.wrapping_add(1);
        }

        if !matches!(
            &command,
            WorkerCommand::GenerateIncrementalAudio { .. }
                | WorkerCommand::InspectControlledIdentity { .. }
                | WorkerCommand::Snapshot { .. }
                | WorkerCommand::Restore { .. }
                | WorkerCommand::PrefillPrefix { .. }
                | WorkerCommand::InspectConversation { .. }
                | WorkerCommand::InspectCommittedConversation { .. }
                | WorkerCommand::Tokenize { .. }
                | WorkerCommand::PrepareInput { .. }
                | WorkerCommand::MeasurePrompt { .. }
                | WorkerCommand::WarmAudioProjector { .. }
        ) {
            invalidate_resident_audio_checkpoint(&mut context, &mut resident_audio_checkpoint);
        }
        // Tokenization, prepared-input rendering, identity inspection, and
        // snapshots do not mutate the model context. Voice admission performs
        // prepared-input work between consecutive microphone turns, so
        // revoking the resident text prefix for those read-only commands made
        // the otherwise valid fourth sequence lane unreachable in product.
        if !matches!(
            &command,
            WorkerCommand::GenerateIncrementalAudio { .. }
                | WorkerCommand::GenerateMultimodal { .. }
                | WorkerCommand::GenerateBatch { .. }
                | WorkerCommand::PrefillPrefix { .. }
                | WorkerCommand::InspectControlledIdentity { .. }
                | WorkerCommand::Snapshot { .. }
                | WorkerCommand::Restore { .. }
                | WorkerCommand::InspectConversation { .. }
                | WorkerCommand::InspectCommittedConversation { .. }
                | WorkerCommand::Tokenize { .. }
                | WorkerCommand::PrepareInput { .. }
                | WorkerCommand::MeasurePrompt { .. }
                | WorkerCommand::WarmAudioProjector { .. }
        ) {
            invalidate_resident_audio_text_prefix(&mut context, &mut resident_audio_text_prefix);
        }
        // Admission sends the command and commits any exact speculative
        // preemption while holding this lock. A dequeued worker crosses the
        // same boundary before publishing Running, so measurement cannot race
        // ahead of cancellation.
        drop(
            admission
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        );
        if matches!(
            &command,
            WorkerCommand::GenerateBatch {
                admission: GenerationBatchAdmission::Cooperative,
                ..
            }
        ) {
            // The opt-in pool owns every physical sequence until it drains.
            // Resident prefixes and exports cannot cross that ownership boundary.
            context.clear_kv_cache();
            resident_audio_text_prefix = None;
            resident_audio_checkpoint = None;
            state_buffer::forget_live_exports();
            sequence_token_counts.clear();
            sequence_token_ids.clear();
            resident_text_prefix.invalidate();
            controlled_token_contract = None;
            cooperative::run(
                command,
                cooperative::Runtime {
                    model: &model,
                    context: &mut context,
                    fingerprint: &fingerprint,
                    artifacts: &artifacts,
                    status: &status,
                    identity: &worker_identity,
                    commands: &command_rx,
                    shutdown: &shutdown_rx,
                    admission: &admission,
                    speculative: &speculative_admission,
                    deferred: &mut deferred_commands,
                },
            );
            continue;
        }
        match command {
            WorkerCommand::TokenChoices {
                request,
                result,
                cancellation,
                request_lease,
            } => {
                if let Err(error) = request_lease.running() {
                    let _ = result.send(Err(error));
                    continue;
                }
                resident_text_prefix.invalidate();
                sequence_token_counts.clear();
                sequence_token_ids.clear();
                set_status_state(&status, ModelRuntimeState::Ready, 1);
                let output = token_choices::execute(
                    &model,
                    &mut context,
                    &fingerprint,
                    &mut token_choice_root,
                    &request,
                    &cancellation,
                );
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(output.is_ok());
                let _ = result.send(output);
            }
            WorkerCommand::EvaluateResidual {
                request,
                result,
                cancellation,
                request_lease,
            } => {
                if let Err(error) = request_lease.running() {
                    let _ = result.send(Err(error));
                    continue;
                }
                set_status_state(&status, ModelRuntimeState::Ready, 1);
                let evaluated = artifacts
                    .verify_strict_unchanged(&fingerprint)
                    .and_then(|()| {
                        residual_evaluation::execute(
                            &config,
                            backend,
                            &model,
                            &fingerprint,
                            &request,
                            &cancellation,
                        )
                    })
                    .and_then(|output| {
                        artifacts.verify_strict_unchanged(&fingerprint)?;
                        if cancellation.load(Ordering::Acquire) {
                            return Err(NativeError::new(
                                NativeErrorCode::Cancelled,
                                "residual evaluation cancelled before completion",
                            ));
                        }
                        Ok(VerifiedResidualEvaluation::from_worker(
                            output,
                            Arc::clone(&worker_identity),
                        ))
                    });
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(evaluated.is_ok());
                let _ = result.send(evaluated);
            }
            WorkerCommand::TrainResidual {
                request,
                result,
                cancellation,
                request_lease,
            } => {
                if let Err(error) = request_lease.running() {
                    let _ = result.send(Err(error));
                    continue;
                }
                set_status_state(&status, ModelRuntimeState::Ready, 1);
                let trained = artifacts
                    .verify_strict_unchanged(&fingerprint)
                    .and_then(|()| {
                        residual_training::execute(
                            &config,
                            backend,
                            &model,
                            &fingerprint,
                            &request,
                            &cancellation,
                        )
                    })
                    .and_then(|output| {
                        artifacts.verify_strict_unchanged(&fingerprint)?;
                        if cancellation.load(Ordering::Acquire) {
                            return Err(NativeError::new(
                                NativeErrorCode::Cancelled,
                                "residual training cancelled before completion",
                            ));
                        }
                        Ok(VerifiedResidualTraining::from_worker(
                            output,
                            Arc::clone(&worker_identity),
                        ))
                    });
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(trained.is_ok());
                let _ = result.send(trained);
            }
            WorkerCommand::EmbedBatch {
                request,
                admitted_request_sha256,
                result,
                cancellation,
                request_lease,
            } => {
                if let Err(error) = request_lease.running() {
                    let _ = result.send(embedding_runtime::EmbeddingCompletion::failed(error));
                    continue;
                }
                set_status_state(&status, ModelRuntimeState::Ready, 1);
                let owner_call_sequence = embedding_call_sequence;
                let Some(next_call_sequence) = embedding_call_sequence.checked_add(1) else {
                    let _ = result.send(embedding_runtime::EmbeddingCompletion::failed(
                        NativeError::new(
                            NativeErrorCode::Internal,
                            "native embedding owner call sequence overflowed",
                        ),
                    ));
                    set_status_state(&status, ModelRuntimeState::Ready, 0);
                    let _ = request_lease.completed_or_failed(false);
                    continue;
                };
                embedding_call_sequence = next_call_sequence;
                let strict_precheck = artifacts.verify_strict_unchanged(&fingerprint);
                let embedding_result = execute_embedding_batch(
                    &config,
                    backend,
                    &model,
                    &fingerprint,
                    context_tokens,
                    &request,
                    &cancellation,
                );
                let completion_succeeded = embedding_result.is_ok();
                let completion = match embedding_result {
                    Ok(output) => {
                        let captured_output_bits_sha256 =
                            embedding_runtime::embedding_output_bits_sha256(&output);
                        let authority = strict_precheck.and_then(|()| {
                            let maximum_input_tokens = request
                                .inputs()
                                .iter()
                                .map(|input| input.token_ids().len())
                                .max()
                                .unwrap_or_default();
                            let maximum_input_tokens = u32::try_from(maximum_input_tokens)
                                .map_err(|_| {
                                    NativeError::new(
                                        NativeErrorCode::Internal,
                                        "verified embedding token count does not fit u32",
                                    )
                                })?;
                            let params = embedding_context_params(
                                &config,
                                context_tokens,
                                maximum_input_tokens,
                                request.pooling(),
                            );
                            let expected_execution_fingerprint =
                                embedding_execution_fingerprint(&fingerprint, &params);
                            let expected_dimensions =
                                u32::try_from(embedding_output_width(&model, request.pooling())?)
                                    .map_err(|_| {
                                    NativeError::new(
                                        NativeErrorCode::ModelInvalid,
                                        "verified embedding dimensions do not fit u32",
                                    )
                                })?;
                            embedding_runtime::verify_embedding_batch_authority(
                                request,
                                &admitted_request_sha256,
                                fingerprint.clone(),
                                expected_execution_fingerprint,
                                expected_dimensions,
                                &output,
                                &captured_output_bits_sha256,
                                owner_call_sequence,
                                &[embedding_runtime::EmbeddingCompletionTerminal::Completed],
                                &cancellation,
                                Arc::clone(&worker_identity),
                                &artifacts,
                            )
                        });
                        if authority.is_ok() {
                            record_embedding_capability(&status, &output, context_tokens);
                        }
                        embedding_runtime::EmbeddingCompletion::completed(output, authority)
                    }
                    Err(error) => embedding_runtime::EmbeddingCompletion::failed(error),
                };
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(completion_succeeded);
                let _ = result.send(completion);
            }
            WorkerCommand::GenerateBatch {
                request,
                exact_cell_budget,
                admission,
                event_tx,
                result_tx,
                cancellations,
                reasoning_forces,
                request_lease,
            } => {
                if let Err(error) =
                    begin_generation_command(&request_lease, command_class, &speculative_admission)
                {
                    let _ = result_tx.send(Err(error));
                    continue;
                }
                set_status_state(&status, ModelRuntimeState::Ready, request.cases.len());
                let statically_sealable =
                    is_statically_sealable_generation_batch(&request, admission);
                let strict_precheck = if statically_sealable {
                    artifacts.verify_strict_unchanged(&fingerprint)
                } else {
                    Ok(())
                };
                let retain_authority_evidence =
                    should_retain_authority_evidence(statically_sealable, &strict_precheck);
                let mut retained_events = retain_authority_evidence.then(Vec::new);
                let mut unrecorded_control_used = false;
                // Authority admission is deliberately orthogonal to legacy
                // generation. A failed strict precheck must not suppress valid
                // model output requested through `generate_batch(...).wait()`.
                let generated = if request.media.is_empty() {
                    prepare_generation_batch(&model, &request).and_then(
                        |(normalized, token_sets)| {
                            // A text greeting after a call can reuse the leading
                            // persona text retained with the audio history.
                            if resident_text_prefix.token_ids.is_empty()
                                && let Some(prefix) = resident_audio_text_prefix.as_ref()
                                && !prefix.token_ids.is_empty()
                            {
                                let cleared =
                                    context.clear_kv_cache_seq(Some(0), None, None).map_err(
                                        |e| native_decode_error("clear text transition lane", e),
                                    )?;
                                if cleared {
                                    context
                                        .copy_kv_cache_seq(
                                            prefix.sequence_id,
                                            0,
                                            Some(0),
                                            Some(prefix.token_ids.len() as u32),
                                        )
                                        .map_err(|e| {
                                            native_decode_error("reuse leading media text", e)
                                        })?;
                                    sequence_token_counts.insert(0, prefix.token_ids.len());
                                    sequence_token_ids.insert(0, prefix.token_ids.clone());
                                    resident_text_prefix.commit(
                                        &resident_prefix_binding,
                                        Some(prefix.token_ids.len()),
                                        Some(&prefix.token_ids),
                                    );
                                }
                            }
                            invalidate_resident_audio_text_prefix(
                                &mut context,
                                &mut resident_audio_text_prefix,
                            );
                            generate_batch(
                                &model,
                                &mut context,
                                &normalized,
                                Some(token_sets),
                                exact_cell_budget.as_ref(),
                                BatchSupervision {
                                    event_tx: &event_tx,
                                    retained_events: retained_events.as_mut(),
                                    retain_token_piece_traces: retain_authority_evidence,
                                    unrecorded_control_used: retain_authority_evidence
                                        .then_some(&mut unrecorded_control_used),
                                    runtime_sample_trace: None,
                                    cancellations: &cancellations,
                                    reasoning_forces: &reasoning_forces,
                                },
                                BatchSequenceState {
                                    first_word_choices: request.first_word_choices,
                                    fingerprint: &fingerprint,
                                    tracking: SequenceTracking {
                                        token_counts: &mut sequence_token_counts,
                                        token_ids: &mut sequence_token_ids,
                                    },
                                    resident: Some((
                                        &resident_prefix_binding,
                                        &mut resident_text_prefix,
                                    )),
                                },
                            )
                        },
                    )
                } else {
                    resident_text_prefix.invalidate();
                    generate_multimodal_batch(
                        &model,
                        &mut context,
                        multimodal.as_ref(),
                        &fingerprint,
                        &mut resident_audio_text_prefix,
                        worker_identity.kv_unified,
                        &request,
                        BatchSupervision {
                            event_tx: &event_tx,
                            retained_events: None,
                            retain_token_piece_traces: false,
                            unrecorded_control_used: None,
                            runtime_sample_trace: None,
                            cancellations: &cancellations,
                            reasoning_forces: &reasoning_forces,
                        },
                        SequenceTracking {
                            token_counts: &mut sequence_token_counts,
                            token_ids: &mut sequence_token_ids,
                        },
                    )
                };
                if generated.is_err() {
                    context.clear_kv_cache();
                    resident_audio_text_prefix = None;
                    resident_audio_checkpoint = None;
                    sequence_token_counts.clear();
                    sequence_token_ids.clear();
                    resident_text_prefix.invalidate();
                    emit_failed_case_events(&event_tx, &request);
                }
                // A one-branch text reply can be followed immediately by a
                // microphone turn. Its evaluated KV cells are already in
                // sequence zero; retain them in the audio prefix lane so the
                // next incremental request can reuse its exact common tokens
                // instead of evaluating the persona prompt again. The audio
                // path compares token IDs before copying any cells back.
                if request.media.is_empty()
                    && request.cases.len() == 1
                    && matches!(&request.cases[0].input, GenerationInput::Chat { .. })
                    && generated.as_ref().is_ok_and(|execution| {
                        execution
                            .outputs
                            .first()
                            .is_some_and(|output| output.state == GenerationState::Completed)
                    })
                    && multimodal.as_ref().is_some_and(|projector| {
                        media_kinds_for_context(projector).contains(&MediaKind::Audio)
                    })
                    && worker_identity.kv_unified
                    && fingerprint.max_sequences > RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32
                    && !resident_text_prefix.token_ids.is_empty()
                    && retain_incremental_audio_text_prefix(
                        &mut context,
                        0,
                        &resident_text_prefix.token_ids,
                        &mut resident_audio_text_prefix,
                    )
                    .is_err()
                {
                    invalidate_resident_audio_text_prefix(
                        &mut context,
                        &mut resident_audio_text_prefix,
                    );
                }
                if request.media.is_empty()
                    && request.cases.len() == 1
                    && generated.as_ref().is_ok_and(|execution| {
                        execution
                            .outputs
                            .first()
                            .is_some_and(|output| output.state == GenerationState::Completed)
                    })
                {
                    resident_text_prefix.source_request_id = Some(request.request_id.clone());
                }
                if request.media.is_empty()
                    && request.cases.len() == 1
                    && generated.as_ref().is_ok_and(|execution| {
                        execution
                            .outputs
                            .first()
                            .is_some_and(|output| output.state == GenerationState::Completed)
                    })
                    && let Some(prefix) = resident_audio_text_prefix.as_mut()
                    && prefix.token_ids == resident_text_prefix.token_ids
                {
                    prefix.source_request_id = Some(request.request_id.clone());
                    prefix.source_cell_count = prefix.cells.len();
                }
                if retain_authority_evidence {
                    unrecorded_control_used |= reasoning_forces
                        .iter()
                        .any(|flag| flag.load(Ordering::Acquire));
                }
                let sealable_batch = retain_authority_evidence
                    && is_sealable_generation_batch(&request, admission, unrecorded_control_used);
                let result = generated.map(|execution| {
                    let GeneratedBatchExecution {
                        outputs,
                        terminal_sampled_token_ids,
                        token_piece_traces,
                    } = execution;
                    let authority = strict_precheck.and_then(|()| {
                        if !sealable_batch || outputs.iter().any(|output| output.metrics.cache.replayed_prefix_tokens != 0) {
                            return Err(NativeError::new(
                                NativeErrorCode::UnsupportedParameter,
                                "this generation path does not carry exact-token owner-worker authority",
                            ));
                        }
                        let events = retained_events.take().ok_or_else(|| {
                            generation_verification_error(
                                "statically sealable generation did not retain its event ledger",
                            )
                        })?;
                        // Validate while the outputs are borrowed, then move
                        // them once into the completion envelope. Legacy waits
                        // never pay for a defensive output clone.
                        verify_generation_batch_authority(
                            &model,
                            request,
                            fingerprint.clone(),
                            &outputs,
                            GenerationAuthorityCapture {
                                terminal_sampled_token_ids,
                                events,
                                token_piece_traces,
                            },
                            &artifacts,
                        )
                    });
                    match authority {
                        Ok(evidence) => GenerationCompletion::verified(outputs, evidence),
                        Err(error) => GenerationCompletion::authority_rejected(outputs, error),
                    }
                });
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(result.is_ok());
                let _ = result_tx.send(result);
            }
            WorkerCommand::Generate {
                request,
                event_tx,
                result_tx,
                cancellations,
                reasoning_forces,
                request_lease,
            } => {
                if let Err(error) =
                    begin_generation_command(&request_lease, command_class, &speculative_admission)
                {
                    let _ = result_tx.send(Err(error));
                    continue;
                }
                set_status_state(&status, ModelRuntimeState::Ready, request.branches.len());
                let result = generate_batch(
                    &model,
                    &mut context,
                    &request,
                    None,
                    None,
                    BatchSupervision {
                        event_tx: &event_tx,
                        retained_events: None,
                        retain_token_piece_traces: false,
                        unrecorded_control_used: None,
                        runtime_sample_trace: None,
                        cancellations: &cancellations,
                        reasoning_forces: &reasoning_forces,
                    },
                    BatchSequenceState {
                        first_word_choices: None,
                        fingerprint: &fingerprint,
                        tracking: SequenceTracking {
                            token_counts: &mut sequence_token_counts,
                            token_ids: &mut sequence_token_ids,
                        },
                        resident: Some((&resident_prefix_binding, &mut resident_text_prefix)),
                    },
                );
                if result.is_err() {
                    context.clear_kv_cache();
                    resident_audio_text_prefix = None;
                    resident_audio_checkpoint = None;
                    sequence_token_counts.clear();
                    sequence_token_ids.clear();
                    resident_text_prefix.invalidate();
                    emit_failed_branch_events(&event_tx, &request);
                }
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(result.is_ok());
                let _ = result_tx.send(
                    result.map(|execution| GenerationCompletion::unverified(execution.outputs)),
                );
            }
            WorkerCommand::GenerateMultimodal {
                request,
                event_tx,
                result_tx,
                cancellation,
                reasoning_force,
                request_lease,
            } => {
                resident_text_prefix.invalidate();
                if let Err(error) =
                    begin_generation_command(&request_lease, command_class, &speculative_admission)
                {
                    let _ = result_tx.send(Err(error));
                    continue;
                }
                set_status_state(&status, ModelRuntimeState::Ready, 1);
                let result = generate_multimodal(
                    &model,
                    &mut context,
                    multimodal.as_ref(),
                    &fingerprint,
                    &mut resident_audio_text_prefix,
                    worker_identity.kv_unified
                        && fingerprint.max_sequences > RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32,
                    &request,
                    SingleSequenceSupervision {
                        event_tx: &event_tx,
                        cancellation: &cancellation,
                        reasoning_force: &reasoning_force,
                    },
                    SequenceTracking {
                        token_counts: &mut sequence_token_counts,
                        token_ids: &mut sequence_token_ids,
                    },
                );
                if result.is_err() {
                    emit_generation_state(&event_tx, &request, u64::MAX, GenerationState::Failed);
                }
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(result.is_ok());
                let _ = result_tx
                    .send(result.map(|output| GenerationCompletion::unverified(vec![output])));
            }
            WorkerCommand::GenerateIncrementalAudio {
                request,
                resume_key,
                audio,
                resume_tx,
                event_tx,
                result_tx,
                cancellation,
                reasoning_force,
                request_lease,
            } => {
                resident_text_prefix.invalidate();
                if let Err(error) =
                    begin_generation_command(&request_lease, command_class, &speculative_admission)
                {
                    let _ = result_tx.send(Err(error));
                    continue;
                }
                set_status_state(&status, ModelRuntimeState::Ready, 1);
                let result = generate_incremental_audio(
                    &model,
                    &mut context,
                    multimodal.as_ref(),
                    &fingerprint,
                    &request,
                    resume_key.as_deref(),
                    &audio,
                    &resume_tx,
                    &mut resident_audio_checkpoint,
                    &mut resident_audio_text_prefix,
                    fingerprint.max_sequences == 1
                        || (worker_identity.kv_unified && fingerprint.max_sequences >= 2),
                    SingleSequenceSupervision {
                        event_tx: &event_tx,
                        cancellation: &cancellation,
                        reasoning_force: &reasoning_force,
                    },
                    SequenceTracking {
                        token_counts: &mut sequence_token_counts,
                        token_ids: &mut sequence_token_ids,
                    },
                );
                if result.is_err() {
                    emit_generation_state(&event_tx, &request, u64::MAX, GenerationState::Failed);
                }
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(result.is_ok());
                let _ = result_tx
                    .send(result.map(|output| GenerationCompletion::unverified(vec![output])));
            }
            WorkerCommand::ControlledGenerate {
                submission,
                admitted_request_sha256,
                event_tx,
                result_tx,
                cancellations,
                request_lease,
            } => {
                if let Err(error) =
                    begin_generation_command(&request_lease, command_class, &speculative_admission)
                {
                    let _ = result_tx.send(Err(error));
                    continue;
                }
                let owner_call_sequence = controlled_call_sequence;
                let Some(next_call_sequence) = controlled_call_sequence.checked_add(1) else {
                    let _ = result_tx.send(Err(NativeError::new(
                        NativeErrorCode::Internal,
                        "native controlled-generation owner call sequence overflowed",
                    )));
                    let _ = request_lease.completed_or_failed(false);
                    continue;
                };
                controlled_call_sequence = next_call_sequence;
                set_status_state(
                    &status,
                    ModelRuntimeState::Ready,
                    submission.request().cost().total_sequence_slots() as usize,
                );
                let strict_precheck = artifacts.verify_strict_unchanged(&fingerprint);
                let mut retained_events = Vec::new();
                let live_contract = ensure_controlled_token_contract(
                    &mut controlled_token_contract,
                    &model,
                    &fingerprint,
                );
                let execution = live_contract
                    .and_then(|contract| {
                        controlled_runtime::validate_submission_identity(
                            &submission,
                            &fingerprint,
                            contract,
                        )
                    })
                    .and_then(|()| {
                        controlled_runtime::execute_controlled_generation(
                            &model,
                            &mut context,
                            &submission,
                            &event_tx,
                            &mut retained_events,
                            &cancellations,
                            controlled_runtime::ControlledSequenceState {
                                tracking: SequenceTracking {
                                    token_counts: &mut sequence_token_counts,
                                    token_ids: &mut sequence_token_ids,
                                },
                                binding: &resident_prefix_binding,
                                resident: &mut resident_text_prefix,
                            },
                        )
                    });
                if execution.is_err()
                    || cancellations
                        .iter()
                        .any(|flag| flag.load(Ordering::Acquire))
                {
                    context.clear_kv_cache();
                    resident_audio_text_prefix = None;
                    resident_audio_checkpoint = None;
                    sequence_token_counts.clear();
                    sequence_token_ids.clear();
                    resident_text_prefix.invalidate();
                }
                if execution.is_err() {
                    controlled_runtime::emit_missing_failed_terminals(
                        &event_tx,
                        submission.request(),
                        &mut retained_events,
                    );
                }
                let result = execution.and_then(|execution| {
                    let contract = controlled_token_contract.as_ref().ok_or_else(|| {
                        NativeError::new(
                            NativeErrorCode::Internal,
                            "controlled token contract disappeared after execution",
                        )
                    })?;
                    controlled_runtime::finalize_controlled_completion(
                        &model,
                        *submission,
                        execution,
                        retained_events,
                        fingerprint.clone(),
                        contract,
                        &artifacts,
                        strict_precheck,
                        &admitted_request_sha256,
                        owner_call_sequence,
                        Arc::clone(&worker_identity),
                    )
                });
                if !result
                    .as_ref()
                    .is_ok_and(|completion| completion.has_live_authority())
                {
                    context.clear_kv_cache();
                    resident_audio_text_prefix = None;
                    resident_audio_checkpoint = None;
                    sequence_token_counts.clear();
                    sequence_token_ids.clear();
                    resident_text_prefix.invalidate();
                }
                set_status_state(&status, ModelRuntimeState::Ready, 0);
                let _ = request_lease.completed_or_failed(result.is_ok());
                let _ = result_tx.send(result);
            }
            WorkerCommand::InspectControlledIdentity {
                participant_id,
                response,
            } => {
                let result = ensure_controlled_token_contract(
                    &mut controlled_token_contract,
                    &model,
                    &fingerprint,
                )
                .and_then(|contract| {
                    controlled_runtime::controlled_identity(participant_id, &fingerprint, contract)
                });
                let _ = response.send(result);
            }
            WorkerCommand::InspectConversation { cells, response } => {
                let covers = !cells.is_empty() && (resident_audio_text_prefix.as_ref().is_some_and(|prefix| prefix.cells.starts_with(&cells))
                    || (resident_text_prefix.token_ids.len() >= cells.len() && cells.iter().zip(&resident_text_prefix.token_ids)
                        .all(|(cell, token)| matches!(cell, MultimodalPrefixCell::Text(value) if value == token))));
                let _ = response.send(Ok(covers));
            }
            WorkerCommand::InspectCommittedConversation {
                request_id,
                response,
            } => {
                let expected = request_id.as_deref();
                let audio = resident_audio_text_prefix
                    .as_ref()
                    .filter(|prefix| {
                        expected.is_some()
                            && prefix.source_request_id.as_deref() == expected
                            && prefix.source_cell_count > 0
                            && prefix.source_cell_count <= prefix.cells.len()
                    })
                    .map(|prefix| prefix.source_cell_count);
                let text = (expected.is_some()
                    && resident_text_prefix.source_request_id.as_deref() == expected
                    && !resident_text_prefix.token_ids.is_empty())
                .then_some(resident_text_prefix.token_ids.len());
                let _ = response.send(Ok(ResidentConversationInspection {
                    revision: conversation_revision,
                    committed_prefix_tokens: audio.or(text),
                }));
            }
            WorkerCommand::Snapshot {
                foreground_waiters,
                expected_request_id,
                conversation,
                sequence_id,
                max_bytes,
                response,
            } => {
                let admitted = || {
                    foreground_waiters
                        .as_ref()
                        .is_none_or(|waiters| waiters.load(Ordering::Acquire) == 0)
                        && (expected_request_id.is_none()
                            || (command_rx.is_empty() && speculative_rx.is_empty()))
                };
                if !admitted() {
                    let _ = response.send(Ok(None));
                    continue;
                }
                if let Some(expected) = expected_request_id.as_deref()
                    && resident_audio_text_prefix
                        .as_ref()
                        .and_then(|prefix| prefix.source_request_id.as_deref())
                        != Some(expected)
                    && resident_text_prefix.source_request_id.as_deref() != Some(expected)
                {
                    let _ = response.send(Ok(None));
                    continue;
                }
                if conversation
                    && let Some(prefix) = resident_audio_text_prefix.as_ref()
                    && expected_request_id.as_deref().is_none_or(|expected| {
                        prefix.source_request_id.as_deref() == Some(expected)
                    })
                {
                    let count = if expected_request_id.is_some() {
                        prefix.source_cell_count
                    } else {
                        prefix.cells.len()
                    };
                    let result = (|| {
                        if count == 0 || count > prefix.cells.len() {
                            return Ok(None);
                        }
                        if count == prefix.cells.len() {
                            return state_buffer::export_sequence_cells_bounded_while(
                                &context,
                                &fingerprint,
                                prefix.sequence_id,
                                0,
                                prefix.cells.clone(),
                                max_bytes,
                                &admitted,
                            );
                        }
                        // Only idle snapshot work uses lane two. Export exactly the last
                        // committed span; the next capture's uncommitted suffix stays private.
                        let scratch = 2;
                        context
                            .clear_kv_cache_seq(Some(scratch), None, None)
                            .map_err(|e| {
                                native_decode_error("failed to clear checkpoint scratch", e)
                            })?;
                        let copied = context
                            .copy_kv_cache_seq(
                                prefix.sequence_id,
                                scratch as i32,
                                Some(0),
                                Some(count as u32),
                            )
                            .map_err(|e| {
                                native_decode_error("failed to copy committed checkpoint", e)
                            });
                        let exported = copied.and_then(|()| {
                            state_buffer::export_sequence_cells_bounded_while(
                                &context,
                                &fingerprint,
                                scratch as i32,
                                0,
                                prefix.cells[..count].to_vec(),
                                max_bytes,
                                &admitted,
                            )
                        });
                        let cleared = context
                            .clear_kv_cache_seq(Some(scratch), None, None)
                            .map_err(|e| {
                                native_decode_error("failed to release checkpoint scratch", e)
                            });
                        cleared?;
                        exported
                    })();
                    let _ = response.send(result);
                    continue;
                }
                let token_count = sequence_token_counts
                    .get(&sequence_id)
                    .copied()
                    .unwrap_or_default();
                let _ = response.send(state_buffer::export_sequence_bounded_while(
                    &context,
                    &fingerprint,
                    sequence_id,
                    token_count,
                    sequence_token_ids
                        .get(&sequence_id)
                        .cloned()
                        .unwrap_or_default(),
                    max_bytes,
                    &admitted,
                ));
            }
            WorkerCommand::Restore {
                state,
                destination_sequence_id,
                expected_revision,
                response,
            } => {
                if expected_revision.is_some_and(|expected| expected != conversation_revision) {
                    let _ = response.send(Ok(None));
                    continue;
                }
                // Pure rejection preserves all prior sequence state. Once native
                // mutation starts, failure cannot leave tracking or reuse
                // authority describing a partially restored context.
                let result = validate_saved_sequence(
                    &state,
                    destination_sequence_id,
                    model.n_vocab(),
                    &fingerprint,
                )
                .and_then(|()| {
                    let prepared = state_buffer::prepare_sequence_import(&fingerprint, &state)?;
                    if prepared.is_none() && !state.cells.is_empty() {
                        return Err(NativeError::new(
                            NativeErrorCode::CacheIncompatible,
                            "mixed audio state requires an authenticated native export",
                        ));
                    }
                    conversation_revision = conversation_revision.wrapping_add(1);
                    invalidate_resident_audio_checkpoint(
                        &mut context,
                        &mut resident_audio_checkpoint,
                    );
                    invalidate_resident_audio_text_prefix(
                        &mut context,
                        &mut resident_audio_text_prefix,
                    );
                    resident_text_prefix.invalidate();
                    let result = if let Some(prepared) = prepared {
                        prepared
                            .restore(&mut context, destination_sequence_id)
                            .map(|()| SequenceRestoreKind::NativeState)
                    } else {
                        restore_saved_sequence(
                            &model,
                            &mut context,
                            &fingerprint,
                            &state,
                            destination_sequence_id,
                        )
                    };
                    if result.is_ok()
                        && !state.cells.is_empty()
                        && destination_sequence_id == 0
                        && worker_identity.kv_unified
                        && fingerprint.max_sequences > RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32
                        && let Err(error) = retain_multimodal_prefix(
                            &mut context,
                            0,
                            state.cells.clone(),
                            &mut resident_audio_text_prefix,
                        )
                    {
                        context.clear_kv_cache();
                        resident_audio_text_prefix = None;
                        resident_audio_checkpoint = None;
                        sequence_token_counts.clear();
                        sequence_token_ids.clear();
                        return Err(error);
                    }
                    if result.is_ok() {
                        sequence_token_counts.insert(destination_sequence_id, state.token_count);
                        sequence_token_ids.insert(
                            destination_sequence_id,
                            if state.cells.is_empty() {
                                state.token_ids
                            } else {
                                Vec::new()
                            },
                        );
                        // Only an authenticated import from this live worker
                        // restores an already evaluated KV prefix. Checked token
                        // replay must not gain physical prefill reuse authority.
                        resident_text_prefix.commit_restore(
                            &resident_prefix_binding,
                            destination_sequence_id,
                            result.as_ref().ok(),
                            sequence_token_counts.get(&0).copied(),
                            sequence_token_ids.get(&0),
                        );
                        if destination_sequence_id == 0
                            && worker_identity.kv_unified
                            && fingerprint.max_sequences
                                > RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32
                            && !resident_text_prefix.token_ids.is_empty()
                            && multimodal.as_ref().is_some_and(|projector| {
                                media_kinds_for_context(projector).contains(&MediaKind::Audio)
                            })
                            && retain_incremental_audio_text_prefix(
                                &mut context,
                                0,
                                &resident_text_prefix.token_ids,
                                &mut resident_audio_text_prefix,
                            )
                            .is_err()
                        {
                            invalidate_resident_audio_text_prefix(
                                &mut context,
                                &mut resident_audio_text_prefix,
                            );
                        }
                    } else {
                        // Raw import and decode may fail after partial mutation.
                        // Discard every sequence, including valid peer sequences,
                        // rather than mint snapshots from uncertain KV contents.
                        context.clear_kv_cache();
                        resident_audio_text_prefix = None;
                        resident_audio_checkpoint = None;
                        state_buffer::forget_live_exports();
                        sequence_token_counts.clear();
                        sequence_token_ids.clear();
                        resident_text_prefix.invalidate();
                    }
                    result
                });
                let _ = response.send(result.map(Some));
            }
            WorkerCommand::WarmAudioProjector { response } => {
                let result = if audio_projector_warmed {
                    Ok(true)
                } else {
                    warm_projector_without_language_context(multimodal.as_ref())
                };
                if result.as_ref().is_ok_and(|warmed| *warmed) {
                    audio_projector_warmed = true;
                }
                let _ = response.send(result);
            }
            WorkerCommand::PrefillPrefix {
                request,
                expected_revision,
                export_snapshot,
                response,
            } => {
                if expected_revision.is_some_and(|revision| revision != conversation_revision) {
                    let _ = response.send(Ok(None));
                    continue;
                }
                conversation_revision = conversation_revision.wrapping_add(1);
                invalidate_resident_audio_checkpoint(&mut context, &mut resident_audio_checkpoint);
                // The prefill owns the context after admission. Transfer the
                // old authorities so an error cannot leave stale reuse claims.
                let text = std::mem::take(&mut resident_text_prefix.token_ids);
                let media = resident_audio_text_prefix.take();
                let mut result = prefill_shared_prefix(
                    &model,
                    &fingerprint,
                    &mut context,
                    &request,
                    &mut sequence_token_counts,
                    &mut sequence_token_ids,
                    (&text, media.as_ref()),
                )
                .and_then(|token_ids| {
                    let token_count = token_ids.len();
                    let snapshot = if export_snapshot {
                        Some(state_buffer::export_sequence(
                            &context,
                            &fingerprint,
                            0,
                            token_count,
                            token_ids,
                        )?)
                    } else {
                        None
                    };
                    Ok(PreparedResidentPrefix {
                        token_count,
                        snapshot,
                    })
                });
                if result.is_ok() {
                    resident_text_prefix.commit(
                        &resident_prefix_binding,
                        sequence_token_counts.get(&0).copied(),
                        sequence_token_ids.get(&0),
                    );
                    if worker_identity.kv_unified
                        && fingerprint.max_sequences > RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32
                        && multimodal.as_ref().is_some_and(|projector| {
                            media_kinds_for_context(projector).contains(&MediaKind::Audio)
                        })
                        && let Err(error) = retain_incremental_audio_text_prefix(
                            &mut context,
                            0,
                            &resident_text_prefix.token_ids,
                            &mut resident_audio_text_prefix,
                        )
                    {
                        result = Err(error);
                    }
                }
                if result.is_err() {
                    context.clear_kv_cache();
                    resident_audio_text_prefix = None;
                    resident_audio_checkpoint = None;
                    sequence_token_counts.clear();
                    sequence_token_ids.clear();
                    resident_text_prefix.invalidate();
                }
                let _ = response.send(result.map(Some));
            }
            WorkerCommand::Tokenize {
                messages,
                chat_template,
                response,
            } => {
                let result =
                    tokenize_messages(&model, messages, &chat_template).map(|mut prompt| {
                        prompt.resident_text_prefix_tokens = resident_text_prefix.reusable_tokens(
                            &resident_prefix_binding,
                            &[prompt.token_ids.iter().copied().map(LlamaToken).collect()],
                        );
                        prompt.resident_media_prefix_tokens = resident_audio_text_prefix
                            .as_ref()
                            .map_or(0, |prefix| prefix.reusable_tokens(&prompt.token_ids));
                        if resident_text_prefix.token_ids.is_empty() {
                            prompt.resident_text_prefix_tokens =
                                prompt.resident_media_prefix_tokens;
                        }
                        prompt
                    });
                let _ = response.send(result);
            }
            WorkerCommand::PrepareInput { input, response } => {
                let _ = response.send(prepare_input(&model, input));
            }
            WorkerCommand::MeasurePrompt {
                input,
                media,
                response,
            } => {
                let _ = response.send(measure_prompt_tokens(
                    &model,
                    multimodal.as_ref(),
                    input,
                    &media,
                ));
            }
        }
    }
    set_status_state(&status, ModelRuntimeState::Stopped, 0);
}

struct ReceivedWorkerCommand {
    command: WorkerCommand,
    class: WorkerCommandClass,
    speculative_permit: Option<SpeculativePermit>,
}

fn receive_worker_command(
    command_rx: &Receiver<WorkerCommand>,
    speculative_rx: &Receiver<SpeculativeWorkerCommand>,
    shutdown_rx: &Receiver<()>,
) -> Option<ReceivedWorkerCommand> {
    crossbeam_channel::select_biased! {
        recv(shutdown_rx) -> _ => None,
        recv(command_rx) -> command => match command {
            Ok(command) => Some(ReceivedWorkerCommand {
                command,
                class: WorkerCommandClass::Foreground,
                speculative_permit: None,
            }),
            Err(_) => None,
        },
        recv(speculative_rx) -> command => match command {
            Ok(SpeculativeWorkerCommand { command, _permit }) => Some(ReceivedWorkerCommand {
                command,
                class: WorkerCommandClass::Speculative,
                speculative_permit: Some(_permit),
            }),
            Err(_) => None,
        },
    }
}

fn begin_generation_command(
    request_lease: &RequestLease,
    command_class: WorkerCommandClass,
    speculative_admission: &SpeculativeAdmission,
) -> NativeResult<()> {
    request_lease.running()?;
    if command_class == WorkerCommandClass::Foreground {
        speculative_admission.observe_foreground_running(request_lease.sequence());
    }
    Ok(())
}

fn reject_queued_commands(
    command_rx: &Receiver<WorkerCommand>,
    speculative_rx: &Receiver<SpeculativeWorkerCommand>,
) {
    while let Ok(command) = command_rx.try_recv() {
        reject_queued_command(command);
    }
    while let Ok(SpeculativeWorkerCommand { command, .. }) = speculative_rx.try_recv() {
        reject_queued_command(command);
    }
}

fn reject_queued_command(command: WorkerCommand) {
    let cancelled = || {
        NativeError::new(
            NativeErrorCode::Cancelled,
            "native model shutdown cancelled an admitted queued command",
        )
    };
    match command {
        WorkerCommand::EvaluateResidual {
            result,
            cancellation,
            request_lease,
            ..
        } => {
            cancellation.store(true, Ordering::Release);
            let _ = request_lease.cancel_queued();
            let _ = result.send(Err(cancelled()));
        }
        WorkerCommand::TrainResidual {
            result,
            cancellation,
            request_lease,
            ..
        } => {
            cancellation.store(true, Ordering::Release);
            let _ = request_lease.cancel_queued();
            let _ = result.send(Err(cancelled()));
        }
        WorkerCommand::EmbedBatch {
            result,
            cancellation,
            request_lease,
            ..
        } => {
            cancellation.store(true, Ordering::Release);
            let _ = request_lease.cancel_queued();
            let _ = result.send(embedding_runtime::EmbeddingCompletion::failed(cancelled()));
        }
        WorkerCommand::GenerateBatch {
            request,
            event_tx,
            result_tx,
            cancellations,
            reasoning_forces: _,
            request_lease,
            ..
        } => {
            for flag in cancellations {
                flag.store(true, Ordering::Release);
            }
            emit_cancelled_case_events(&event_tx, &request);
            let _ = request_lease.cancel_queued();
            let _ = result_tx.send(Err(cancelled()));
        }
        WorkerCommand::Generate {
            request,
            event_tx,
            result_tx,
            cancellations,
            reasoning_forces: _,
            request_lease,
        } => {
            for flag in cancellations {
                flag.store(true, Ordering::Release);
            }
            emit_cancelled_branch_events(&event_tx, &request);
            let _ = request_lease.cancel_queued();
            let _ = result_tx.send(Err(cancelled()));
        }
        WorkerCommand::GenerateMultimodal {
            request,
            event_tx,
            result_tx,
            cancellation,
            reasoning_force: _,
            request_lease,
        } => {
            cancellation.store(true, Ordering::Release);
            emit_generation_state(&event_tx, &request, u64::MAX, GenerationState::Cancelled);
            let _ = request_lease.cancel_queued();
            let _ = result_tx.send(Err(cancelled()));
        }
        WorkerCommand::GenerateIncrementalAudio {
            request,
            event_tx,
            result_tx,
            cancellation,
            reasoning_force: _,
            request_lease,
            ..
        } => {
            cancellation.store(true, Ordering::Release);
            emit_generation_state(&event_tx, &request, u64::MAX, GenerationState::Cancelled);
            let _ = request_lease.cancel_queued();
            let _ = result_tx.send(Err(cancelled()));
        }
        WorkerCommand::ControlledGenerate {
            submission,
            admitted_request_sha256: _,
            event_tx,
            result_tx,
            cancellations,
            request_lease,
        } => {
            let _ = request_lease.cancel_queued();
            controlled_runtime::reject_queued_controlled(
                *submission,
                event_tx,
                result_tx,
                cancellations,
            );
        }
        WorkerCommand::TokenChoices {
            result,
            cancellation,
            request_lease,
            ..
        } => {
            cancellation.store(true, Ordering::Release);
            let _ = request_lease.cancel_queued();
            let _ = result.send(Err(cancelled()));
        }
        WorkerCommand::InspectControlledIdentity { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::InspectConversation { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::InspectCommittedConversation { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::Snapshot { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::Restore { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::WarmAudioProjector { response } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::PrefillPrefix { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::Tokenize { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::PrepareInput { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
        WorkerCommand::MeasurePrompt { response, .. } => {
            let _ = response.send(Err(cancelled()));
        }
    }
}

// Deliberately takes no LlamaContext: background warmup must never evict,
// replay, or append conversation KV, including an interrupted audio checkpoint.
fn warm_projector_without_language_context(projector: Option<&MtmdContext>) -> NativeResult<bool> {
    let Some(projector) = projector
        .filter(|projector| media_kinds_for_context(projector).contains(&MediaKind::Audio))
    else {
        return Ok(false);
    };
    let samples = (0..INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES)
        .map(|index| {
            let phase = index as f32 * std::f32::consts::TAU * 220.0 / 16_000.0;
            phase.sin() * 0.01
        })
        .collect::<Vec<_>>();
    let bitmap = MtmdBitmap::from_audio_data(&samples).map_err(|error| {
        native_decode_error("failed to construct projector warmup audio", error)
    })?;
    let chunks = projector
        .tokenize(
            MtmdInputText {
                text: mtmd_default_marker().to_string(),
                add_special: false,
                parse_special: true,
            },
            &[&bitmap],
        )
        .map_err(|error| native_decode_error("failed to tokenize projector warmup audio", error))?;
    let mut encoded = false;
    for index in 0..chunks.len() {
        let chunk = chunks
            .get(index)
            .ok_or_else(|| native_decode_error("missing projector warmup chunk", index))?;
        if chunk.chunk_type() == MtmdInputChunkType::Audio {
            projector
                .encode_chunk(&chunk)
                .map_err(|error| native_decode_error("failed to warm audio projector", error))?;
            encoded = true;
        }
    }
    Ok(encoded)
}

fn ensure_controlled_token_contract<'a>(
    slot: &'a mut Option<llama_native_types::TokenContractIdentity>,
    model: &LlamaModel,
    fingerprint: &ModelFingerprint,
) -> NativeResult<&'a llama_native_types::TokenContractIdentity> {
    if slot.is_none() {
        *slot = Some(controlled_runtime::derive_live_token_contract(
            model,
            fingerprint,
        )?);
    }
    slot.as_ref().ok_or_else(|| {
        NativeError::new(
            NativeErrorCode::Internal,
            "controlled token contract initialization returned no value",
        )
    })
}

fn generation_context_params(
    config: &NativeModelConfig,
    context_tokens: u32,
) -> LlamaContextParams {
    LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(context_tokens))
        .with_n_batch(config.batch_tokens)
        .with_n_ubatch(config.batch_tokens.min(512))
        // Prefix edits may rewind anywhere in the retained context.
        .with_swa_full(true)
        .with_n_seq_max(config.max_sequences)
        .with_n_threads(native_thread_count())
        .with_n_threads_batch(native_thread_count())
        .with_kv_unified(config.kv_unified)
        .with_no_perf(false)
}

fn embedding_context_params(
    config: &NativeModelConfig,
    context_tokens: u32,
    maximum_input_tokens: u32,
    pooling: EmbeddingPooling,
) -> LlamaContextParams {
    let physical_batch = maximum_input_tokens.min(config.batch_tokens).clamp(1, 512);
    LlamaContextParams::default()
        .with_n_ctx(NonZeroU32::new(context_tokens))
        .with_n_batch(maximum_input_tokens.max(1))
        .with_n_ubatch(physical_batch)
        .with_n_seq_max(1)
        .with_n_threads(native_thread_count())
        .with_n_threads_batch(native_thread_count())
        .with_kv_unified(true)
        .with_no_perf(false)
        .with_embeddings(true)
        .with_pooling_type(llama_pooling(pooling))
}

const fn llama_pooling(pooling: EmbeddingPooling) -> LlamaPoolingType {
    match pooling {
        EmbeddingPooling::None => LlamaPoolingType::None,
        EmbeddingPooling::Mean => LlamaPoolingType::Mean,
        EmbeddingPooling::Cls => LlamaPoolingType::Cls,
        EmbeddingPooling::Last => LlamaPoolingType::Last,
        EmbeddingPooling::Rank => LlamaPoolingType::Rank,
    }
}

fn resolved_embedding_pooling(pooling: LlamaPoolingType) -> NativeResult<EmbeddingPooling> {
    match pooling {
        LlamaPoolingType::None => Ok(EmbeddingPooling::None),
        LlamaPoolingType::Mean => Ok(EmbeddingPooling::Mean),
        LlamaPoolingType::Cls => Ok(EmbeddingPooling::Cls),
        LlamaPoolingType::Last => Ok(EmbeddingPooling::Last),
        LlamaPoolingType::Rank => Ok(EmbeddingPooling::Rank),
        LlamaPoolingType::Unspecified => Err(NativeError::new(
            NativeErrorCode::UnsupportedParameter,
            "llama.cpp did not resolve a concrete embedding pooling mode",
        )),
    }
}

#[allow(clippy::too_many_arguments)]
fn execute_embedding_batch(
    config: &NativeModelConfig,
    backend: &LlamaBackend,
    model: &LlamaModel,
    fingerprint: &ModelFingerprint,
    context_tokens: u32,
    request: &EmbeddingBatchRequest,
    cancellation: &AtomicBool,
) -> NativeResult<EmbeddingBatchOutput> {
    check_embedding_cancellation(cancellation)?;
    let maximum_input_tokens = request
        .inputs()
        .iter()
        .map(|input| input.token_ids().len())
        .max()
        .unwrap_or_default();
    if maximum_input_tokens > context_tokens as usize {
        return Err(NativeError::new(
            NativeErrorCode::PromptTooLarge,
            format!(
                "embedding input requires {maximum_input_tokens} context cells but the model context has {context_tokens}"
            ),
        ));
    }
    let maximum_input_tokens = u32::try_from(maximum_input_tokens).map_err(|_| {
        NativeError::new(
            NativeErrorCode::InvalidConfig,
            "embedding input token count does not fit the native context contract",
        )
    })?;
    validate_embedding_token_ids(model, request)?;
    let expected_width = embedding_output_width(model, request.pooling())?;
    validate_embedding_output_budget(
        request.inputs().iter().map(|input| input.token_ids().len()),
        request.pooling(),
        expected_width,
    )?;
    let params = embedding_context_params(
        config,
        context_tokens,
        maximum_input_tokens,
        request.pooling(),
    );
    let execution_fingerprint = embedding_execution_fingerprint(fingerprint, &params);
    let mut context = model.new_context(backend, params).map_err(|error| {
        NativeError::new(
            NativeErrorCode::ContextCreateFailed,
            format!("failed to create the temporary embedding context: {error}"),
        )
    })?;
    let live_pooling = resolved_embedding_pooling(context.pooling_type())?;
    if live_pooling != request.pooling() {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedParameter,
            format!(
                "requested {:?} embedding pooling but llama.cpp resolved {:?}",
                request.pooling(),
                live_pooling
            ),
        ));
    }

    let mut dimensions = None;
    let mut total_values = 0usize;
    let mut outputs = Vec::with_capacity(request.inputs().len());
    for (input_index, input) in request.inputs().iter().enumerate() {
        check_embedding_cancellation(cancellation)?;
        context.clear_kv_cache();
        let tokens = input
            .token_ids()
            .iter()
            .copied()
            .map(LlamaToken::new)
            .collect::<Vec<_>>();
        let mut batch = LlamaBatch::new(tokens.len(), 1);
        batch
            .add_sequence(&tokens, 0, live_pooling == EmbeddingPooling::None)
            .map_err(|error| native_decode_error("failed to build embedding batch", error))?;
        context
            .decode(&mut batch)
            .map_err(|error| native_decode_error("failed to decode embedding batch", error))?;
        check_embedding_cancellation(cancellation)?;
        let (row_count, width, mut values) =
            read_embedding_values(&context, live_pooling, tokens.len())?;
        if width != expected_width {
            return Err(NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("model returned embedding width {width} after reporting {expected_width}"),
            ));
        }
        if dimensions.is_some_and(|known| known != width) {
            return Err(NativeError::new(
                NativeErrorCode::ModelInvalid,
                "model changed embedding width inside one request",
            ));
        }
        dimensions = Some(width);
        apply_embedding_normalization(&mut values, row_count, width, request.normalization())?;
        total_values = total_values.checked_add(values.len()).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                "embedding batch value count overflow",
            )
        })?;
        if total_values > MAX_EMBEDDING_BATCH_VALUES {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                format!(
                    "embedding batch cannot materialize more than {MAX_EMBEDDING_BATCH_VALUES} values"
                ),
            ));
        }
        outputs.push(EmbeddingVectorOutput::new(
            input.input_id().to_string(),
            input_index,
            input.token_ids().to_vec(),
            u32::try_from(row_count).map_err(|_| {
                NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    "embedding row count does not fit the public output contract",
                )
            })?,
            values,
        )?);
    }
    let dimensions = u32::try_from(dimensions.unwrap_or_default()).map_err(|_| {
        NativeError::new(
            NativeErrorCode::ModelInvalid,
            "embedding width does not fit the public output contract",
        )
    })?;
    check_embedding_cancellation(cancellation)?;
    let output_config =
        EmbeddingOutputConfig::new(live_pooling, request.normalization(), dimensions)?;
    EmbeddingBatchOutput::new(
        request.request_id().to_string(),
        request.model_id().to_string(),
        output_config,
        outputs,
        execution_fingerprint,
        EmbeddingTransportEvidence::new(NativeTransport::InProcess, true, false)?,
    )
}

fn embedding_output_width(model: &LlamaModel, pooling: EmbeddingPooling) -> NativeResult<usize> {
    let width = if pooling == EmbeddingPooling::Rank {
        usize::try_from(model.n_cls_out()).map_err(|_| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                "model classification width does not fit this host",
            )
        })?
    } else {
        usize::try_from(model.n_embd_out()).map_err(|_| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                "model embedding width is negative or does not fit this host",
            )
        })?
    };
    if width == 0 || width > MAX_EMBEDDING_DIMENSIONS as usize {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            format!(
                "model reports embedding width {width}; expected 1..={MAX_EMBEDDING_DIMENSIONS}"
            ),
        ));
    }
    Ok(width)
}

fn validate_embedding_output_budget(
    input_token_counts: impl IntoIterator<Item = usize>,
    pooling: EmbeddingPooling,
    width: usize,
) -> NativeResult<()> {
    if width == 0 || width > MAX_EMBEDDING_DIMENSIONS as usize {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            format!(
                "model reports embedding width {width}; expected 1..={MAX_EMBEDDING_DIMENSIONS}"
            ),
        ));
    }
    let mut total_values = 0usize;
    for token_count in input_token_counts {
        let row_count = if pooling == EmbeddingPooling::None {
            token_count
        } else {
            1
        };
        let value_count = row_count.checked_mul(width).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                "embedding output shape overflows this host",
            )
        })?;
        if value_count > MAX_EMBEDDING_VALUES_PER_OUTPUT {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                format!(
                    "one embedding output would exceed {MAX_EMBEDDING_VALUES_PER_OUTPUT} values"
                ),
            ));
        }
        total_values = total_values.checked_add(value_count).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                "embedding batch value count overflows this host",
            )
        })?;
        if total_values > MAX_EMBEDDING_BATCH_VALUES {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                format!("embedding batch would exceed {MAX_EMBEDDING_BATCH_VALUES} total values"),
            ));
        }
    }
    Ok(())
}

fn embedding_execution_fingerprint(
    resident_fingerprint: &ModelFingerprint,
    params: &LlamaContextParams,
) -> ModelFingerprint {
    let (rope_config_sha256, base_kv_layout_sha256) = context_fingerprints(params);
    let embedding_layout = format!(
        "base={base_kv_layout_sha256};embeddings={};pooling={:?}",
        params.embeddings(),
        params.pooling_type(),
    );
    let mut fingerprint = resident_fingerprint.clone();
    fingerprint.context_tokens = params.n_ctx().map_or(0, NonZeroU32::get);
    fingerprint.batch_tokens = params.n_batch();
    fingerprint.max_sequences = params.n_seq_max();
    fingerprint.rope_config_sha256 = rope_config_sha256;
    fingerprint.kv_layout_sha256 = format!("{:x}", Sha256::digest(embedding_layout.as_bytes()));
    fingerprint
}

fn validate_embedding_token_ids(
    model: &LlamaModel,
    request: &EmbeddingBatchRequest,
) -> NativeResult<()> {
    validate_embedding_token_ids_in_vocab(model.n_vocab(), request)
}

fn validate_embedding_token_ids_in_vocab(
    vocabulary_size: i32,
    request: &EmbeddingBatchRequest,
) -> NativeResult<()> {
    if vocabulary_size <= 0 {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "embedding model reported an empty vocabulary",
        ));
    }
    for input in request.inputs() {
        if let Some(invalid) = input
            .token_ids()
            .iter()
            .find(|token_id| **token_id < 0 || **token_id >= vocabulary_size)
        {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                format!(
                    "embedding input {} contains token ID {invalid} outside vocabulary 0..{vocabulary_size}",
                    input.input_id()
                ),
            ));
        }
    }
    Ok(())
}

fn read_embedding_values(
    context: &LlamaContext<'_>,
    pooling: EmbeddingPooling,
    token_count: usize,
) -> NativeResult<(usize, usize, Vec<f32>)> {
    if pooling == EmbeddingPooling::None {
        let first = context
            .embeddings_ith(0)
            .map_err(|error| embedding_read_error(pooling, error))?;
        let width = first.len();
        let value_count = token_count.checked_mul(width).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                "per-token embedding value count overflow",
            )
        })?;
        if value_count > MAX_EMBEDDING_VALUES_PER_OUTPUT {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                format!(
                    "one unpooled embedding cannot materialize more than {MAX_EMBEDDING_VALUES_PER_OUTPUT} values"
                ),
            ));
        }
        let mut values = Vec::with_capacity(value_count);
        values.extend_from_slice(first);
        for row_index in 1..token_count {
            let row_index = i32::try_from(row_index).map_err(|_| {
                NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    "embedding token index does not fit llama.cpp",
                )
            })?;
            let row = context
                .embeddings_ith(row_index)
                .map_err(|error| embedding_read_error(pooling, error))?;
            if row.len() != width {
                return Err(NativeError::new(
                    NativeErrorCode::ModelInvalid,
                    "model changed per-token embedding width inside one input",
                ));
            }
            values.extend_from_slice(row);
        }
        Ok((token_count, width, values))
    } else {
        let embedding = context
            .embeddings_seq_ith(0)
            .map_err(|error| embedding_read_error(pooling, error))?;
        if embedding.len() > MAX_EMBEDDING_VALUES_PER_OUTPUT {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                format!(
                    "one pooled embedding cannot materialize more than {MAX_EMBEDDING_VALUES_PER_OUTPUT} values"
                ),
            ));
        }
        Ok((1, embedding.len(), embedding.to_vec()))
    }
}

fn embedding_read_error(pooling: EmbeddingPooling, error: impl std::fmt::Display) -> NativeError {
    NativeError::new(
        NativeErrorCode::UnsupportedParameter,
        format!("model cannot return {pooling:?} embeddings: {error}"),
    )
}

fn apply_embedding_normalization(
    values: &mut [f32],
    row_count: usize,
    width: usize,
    normalization: EmbeddingNormalization,
) -> NativeResult<()> {
    let expected = row_count.checked_mul(width).ok_or_else(|| {
        NativeError::new(
            NativeErrorCode::InvalidConfig,
            "embedding output shape overflow",
        )
    })?;
    if width == 0 || values.len() != expected || values.iter().any(|value| !value.is_finite()) {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "embedding rows must have a positive stable width and finite values",
        ));
    }
    if normalization == EmbeddingNormalization::None {
        return Ok(());
    }
    for row in values.chunks_exact_mut(width) {
        let norm = row
            .iter()
            .map(|value| f64::from(*value).powi(2))
            .sum::<f64>()
            .sqrt();
        if norm == 0.0 || !norm.is_finite() {
            return Err(NativeError::new(
                NativeErrorCode::ModelInvalid,
                "cannot L2-normalize a zero-norm or non-finite embedding row",
            ));
        }
        for value in row {
            *value = (f64::from(*value) / norm) as f32;
        }
    }
    if values.iter().any(|value| !value.is_finite()) {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "embedding normalization produced a non-finite value",
        ));
    }
    Ok(())
}

fn check_embedding_cancellation(cancellation: &AtomicBool) -> NativeResult<()> {
    if cancellation.load(Ordering::Acquire) {
        Err(NativeError::new(
            NativeErrorCode::Cancelled,
            "embedding request was cancelled",
        ))
    } else {
        Ok(())
    }
}

fn record_embedding_capability(
    status: &Arc<RwLock<ResidentModelStatus>>,
    output: &EmbeddingBatchOutput,
    context_tokens: u32,
) {
    let Ok(mut status) = status.write() else {
        return;
    };
    let Some(descriptor) = status.descriptor.as_mut() else {
        return;
    };
    let previous = descriptor.capabilities.exact.evidence.embeddings;
    let mut pooling = if previous.declaration() == CapabilityDeclarationStatus::Inspected {
        previous.pooling()
    } else {
        EmbeddingPoolingSupport::default()
    };
    match output.config().pooling() {
        EmbeddingPooling::None => pooling.none = true,
        EmbeddingPooling::Mean => pooling.mean = true,
        EmbeddingPooling::Cls => pooling.cls = true,
        EmbeddingPooling::Last => pooling.last = true,
        EmbeddingPooling::Rank => pooling.rank = true,
    }
    let dimensions = if previous.declaration() == CapabilityDeclarationStatus::Inspected
        && previous.dimensions() != Some(output.config().dimensions())
    {
        None
    } else {
        Some(output.config().dimensions())
    };
    if let Ok(capabilities) = EmbeddingCapabilities::new(
        CapabilityDeclarationStatus::Inspected,
        pooling,
        EmbeddingNormalizationSupport {
            none: true,
            l2: true,
        },
        u16::try_from(MAX_EMBEDDING_BATCH_INPUTS).ok(),
        Some(context_tokens.min(MAX_EMBEDDING_INPUT_TOKENS as u32)),
        dimensions,
    ) {
        descriptor.capabilities.exact.evidence.embeddings = capabilities;
    }
}

fn selected_cached_prefix<'a>(
    shared: Option<&'a SequenceStateBlob>,
    branch: &'a BranchRequest,
) -> Option<&'a SequenceStateBlob> {
    shared.or(branch.cached_prefix.as_ref())
}

fn resident_prefix_wins(resident_tokens: usize, supplied_tokens: usize) -> bool {
    resident_tokens > 0 && resident_tokens >= supplied_tokens
}

fn generate_batch(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    request: &SharedPrefixBatchRequest,
    prepared_token_sets: Option<Vec<Vec<LlamaToken>>>,
    exact_cell_budget: Option<&ExactTokenBatchCellBudget>,
    mut supervision: BatchSupervision<'_>,
    state: BatchSequenceState<'_>,
) -> NativeResult<GeneratedBatchExecution> {
    let BatchSequenceState {
        first_word_choices,
        fingerprint,
        mut tracking,
        mut resident,
    } = state;
    let retain_token_piece_traces = supervision.retain_token_piece_traces;
    let started = Instant::now();
    let token_sets = if let Some(token_sets) = prepared_token_sets {
        token_sets
    } else {
        let prompts = render_branch_prompts(model, request)?;
        prompts
            .iter()
            .map(|prompt| {
                model.str_to_token(prompt, AddBos::Always).map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::ModelInvalid,
                        format!("failed to tokenize prompt: {error}"),
                    )
                })
            })
            .collect::<NativeResult<Vec<_>>>()?
    };
    let minimum_tokens = token_sets.iter().map(Vec::len).min().unwrap_or_default();
    if minimum_tokens == 0 {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "generation input produced an empty token sequence",
        ));
    }
    if request.cached_prefix.is_some()
        && request
            .branches
            .iter()
            .any(|branch| branch.cached_prefix.is_some())
    {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "a request-level cache and branch-level caches cannot be combined",
        ));
    }
    let caller_supplied_cache = request.cached_prefix.is_some()
        || request
            .branches
            .iter()
            .any(|branch| branch.cached_prefix.is_some());
    let mut cached_states = request
        .branches
        .iter()
        .map(|branch| selected_cached_prefix(request.cached_prefix.as_ref(), branch))
        .collect::<Vec<_>>();
    // Exact-token authority preflights describe the caller-visible request.
    // Keep their accounting byte-for-byte conservative. For an ordinary
    // single-branch request, compare the supplied snapshot with the worker's
    // token-exact resident state before deciding which one to retain.
    let single_branch = token_sets.len() == 1 && exact_cell_budget.is_none();
    let resident_candidate = if single_branch
        || permits_resident_text_reuse(exact_cell_budget.is_some(), caller_supplied_cache)
    {
        resident.as_ref().map_or(0, |(binding, cache)| {
            cache.reusable_tokens(binding, &token_sets)
        })
    } else {
        0
    };
    let mut resident_prefix = if single_branch
        && cached_states[0].is_some_and(|state| {
            resident_prefix_wins(
                resident_candidate,
                reusable_saved_tokens(state, &token_sets[0]),
            )
        }) {
        cached_states[0] = None;
        resident_candidate
    } else if cached_states[0].is_none() {
        resident_candidate
    } else {
        0
    };
    let mut prefix_lengths = vec![0_usize; request.branches.len()];
    let mut replayed_prefix_lengths = vec![0_usize; request.branches.len()];
    let uncached_indices = cached_states
        .iter()
        .enumerate()
        .filter_map(|(index, state)| state.is_none().then_some(index))
        .collect::<Vec<_>>();
    for (index, state) in cached_states.iter().enumerate() {
        let Some(state) = state else {
            continue;
        };
        let matched = reusable_saved_tokens(state, &token_sets[index]);
        if matched == 0 || (exact_cell_budget.is_some() && matched != state.token_count) {
            return Err(NativeError::new(
                NativeErrorCode::CacheIncompatible,
                "saved KV has no compatible prefix for this generation contract",
            ));
        }
        validate_saved_sequence(state, index as i32, model.n_vocab(), fingerprint)?;
        prefix_lengths[index] = matched;
    }
    let (mut shared_uncached_prefix, required_tokens) = if let Some(budget) = exact_cell_budget {
        exact_budget_execution_values(
            budget,
            request,
            &token_sets,
            &cached_states,
            &mut prefix_lengths,
        )?
    } else {
        let uncached_token_sets = uncached_indices
            .iter()
            .map(|index| token_sets[*index].clone())
            .collect::<Vec<_>>();
        let shared_uncached_prefix = if uncached_token_sets.len() > 1 {
            let uncached_minimum = uncached_token_sets
                .iter()
                .map(Vec::len)
                .min()
                .unwrap_or_default();
            longest_common_prefix(&uncached_token_sets).min(uncached_minimum.saturating_sub(1))
        } else if uncached_indices.first() == Some(&0) {
            resident_prefix
        } else {
            0
        };
        for index in &uncached_indices {
            prefix_lengths[*index] = shared_uncached_prefix;
        }
        let cached_cells = cached_states
            .iter()
            .filter_map(|state| state.map(|state| state.token_count))
            .try_fold(0_usize, |total, count| total.checked_add(count))
            .ok_or_else(|| batch_cell_budget_error("cached-prefix cell count overflowed"))?;
        let branch_cells = token_sets
            .iter()
            .enumerate()
            .try_fold(0_usize, |total, (index, tokens)| {
                let prompt_suffix = tokens.len().checked_sub(prefix_lengths[index])?;
                let case_cells = prompt_suffix
                    .checked_add(request.branches[index].sampling.max_tokens as usize)?;
                total.checked_add(case_cells)
            })
            .ok_or_else(|| batch_cell_budget_error("generation batch cell count overflowed"))?;
        let required_tokens = cached_cells
            .checked_add(shared_uncached_prefix)
            .and_then(|total| total.checked_add(branch_cells))
            .ok_or_else(|| batch_cell_budget_error("generation batch cell count overflowed"))?;
        (shared_uncached_prefix, required_tokens)
    };
    if required_tokens > context.n_ctx() as usize {
        return Err(NativeError::new(
            NativeErrorCode::PromptTooLarge,
            format!(
                "consult requires {required_tokens} context cells but this model context has {}",
                context.n_ctx()
            ),
        ));
    }
    // All supplied prefixes and aggregate cell budgets have passed preflight.
    // Only now may this request clear, restore or decode native state.
    if let Some((_, cache)) = resident.as_mut() {
        cache.invalidate();
    }
    if resident_prefix == 0 {
        context.clear_kv_cache();
    } else {
        let crop_start = u32::try_from(resident_prefix).map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "resident prefix length does not fit the native KV position API",
            )
        })?;
        let cropped = context
            .clear_kv_cache_seq(Some(0), Some(crop_start), None)
            .map_err(|error| {
                native_decode_error("failed to crop the resident text KV prefix", error)
            })?;
        if cropped {
            let prior_sequences = tracking.token_ids.keys().copied().collect::<Vec<_>>();
            for sequence_id in prior_sequences.into_iter().filter(|id| *id != 0) {
                let sequence_id = u32::try_from(sequence_id).map_err(|_| {
                    NativeError::new(
                        NativeErrorCode::Internal,
                        "tracked native sequence ID was negative",
                    )
                })?;
                context
                    .clear_kv_cache_seq(Some(sequence_id), None, None)
                    .map_err(|error| {
                        native_decode_error("failed to clear a prior text KV sequence", error)
                    })?;
            }
        } else {
            // Recurrent/hybrid state may reject partial removal. Its old suffix
            // is still live, so reuse cannot authorize decoding earlier positions.
            context.clear_kv_cache();
            resident_prefix = 0;
            if uncached_indices.len() == 1 {
                // A single branch's shared prefix represented resident reuse
                // alone. Prefill its complete prompt and report no cache hit.
                shared_uncached_prefix = 0;
                prefix_lengths[uncached_indices[0]] = 0;
            }
        }
    }
    tracking.token_counts.clear();
    tracking.token_ids.clear();
    for (index, state) in cached_states.iter().enumerate() {
        if let Some(state) = state {
            let kind = restore_saved_prefix(
                model,
                context,
                fingerprint,
                state,
                index as i32,
                prefix_lengths[index],
                || supervision.cancellations[index].load(Ordering::Acquire),
            )?;
            if kind == SequenceRestoreKind::TokenReplay {
                replayed_prefix_lengths[index] = prefix_lengths[index];
            }
        }
    }
    for (index, branch) in request.branches.iter().enumerate() {
        supervision.emit_state(request, branch, index, 0, GenerationState::Prefilling);
    }
    if shared_uncached_prefix > 0 {
        let source = uncached_indices[0];
        let decode_start = if source == 0 { resident_prefix } else { 0 };
        if decode_start < shared_uncached_prefix {
            decode_tokens_chunked_cancellable(
                context,
                &token_sets[source][decode_start..shared_uncached_prefix],
                source as i32,
                decode_start as i32,
                false,
                || supervision.cancellations[source].load(Ordering::Acquire),
            )?;
        }
        for destination in uncached_indices.iter().copied().skip(1) {
            context
                .copy_kv_cache_seq(
                    source as i32,
                    destination as i32,
                    Some(0),
                    Some(shared_uncached_prefix as u32),
                )
                .map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::DecodeFailed,
                        format!("failed to copy shared KV prefix: {error}"),
                    )
                })?;
        }
    }
    for (sequence_id, tokens) in token_sets.iter().enumerate() {
        let prefix = prefix_lengths[sequence_id];
        let suffix = &tokens[prefix..tokens.len() - 1];
        if !suffix.is_empty() {
            decode_tokens_chunked_cancellable(
                context,
                suffix,
                sequence_id as i32,
                prefix as i32,
                false,
                || supervision.cancellations[sequence_id].load(Ordering::Acquire),
            )?;
        }
    }
    let mut final_prompt_batch = LlamaBatch::new(request.branches.len(), 1);
    for (sequence_id, tokens) in token_sets.iter().enumerate() {
        final_prompt_batch
            .add(
                tokens[tokens.len() - 1],
                (tokens.len() - 1) as i32,
                &[sequence_id as i32],
                true,
            )
            .map_err(|error| native_decode_error("failed to build final prompt batch", error))?;
        tracking
            .token_counts
            .insert(sequence_id as i32, tokens.len());
        tracking.token_ids.insert(
            sequence_id as i32,
            tokens.iter().map(|token| token.0).collect(),
        );
    }
    context
        .decode(&mut final_prompt_batch)
        .map_err(|error| native_decode_error("failed to decode final prompt tokens", error))?;
    let mut branches = request
        .branches
        .iter()
        .enumerate()
        .map(|(index, branch)| {
            let mut sampler = build_sampler(model, &branch.sampling);
            sampler.accept_many(token_sets[index].iter());
            ActiveBranch {
                first_word_choice: None,
                sequence_id: index as i32,
                request: branch,
                sampler,
                decoder: UTF_8.new_decoder(),
                decoder_finalized: false,
                text: String::new(),
                generated_token_ids: Vec::with_capacity(branch.sampling.max_tokens as usize),
                token_piece_trace: retain_token_piece_traces.then(|| {
                    TokenPieceTrace::with_token_capacity(branch.sampling.max_tokens as usize)
                }),
                terminal_sampled_token_id: None,
                generated: 0,
                next_position: token_sets[index].len() as i32,
                logit_index: index as i32,
                state: GenerationState::Generating,
                finish_reason: String::new(),
                event_index: 1,
                first_token_ms: None,
                forced_tokens: VecDeque::new(),
            }
        })
        .collect::<Vec<_>>();
    for branch in &mut branches {
        supervision.emit_state(
            request,
            branch.request,
            branch.sequence_id as usize,
            branch.event_index,
            GenerationState::Generating,
        );
        branch.event_index += 1;
    }
    if let Some(policy) = first_word_choices {
        first_word_runtime::generate(
            model,
            context,
            first_word_runtime::WordChoiceExecution {
                request,
                branches: &mut branches,
                policy,
                started,
            },
            &mut supervision,
            &mut tracking,
        )?;
    } else {
        loop {
            let mut next_tokens = Vec::<(usize, LlamaToken)>::new();
            for (index, branch) in branches.iter_mut().enumerate() {
                if branch.state != GenerationState::Generating {
                    continue;
                }
                if supervision.cancellations[index].load(Ordering::Acquire) {
                    branch.state = GenerationState::Cancelled;
                    branch.finish_reason = "cancelled".to_string();
                    let _ = context.clear_kv_cache_seq(Some(index as u32), None, None);
                    continue;
                }
                if supervision.reasoning_forces[index].load(Ordering::Acquire) {
                    supervision.mark_unrecorded_control();
                    if branch.forced_tokens.is_empty()
                        && let Some(end_marker) = active_reasoning_end_marker(&branch.text)
                    {
                        let tokens =
                            model
                                .str_to_token(end_marker, AddBos::Never)
                                .map_err(|error| {
                                    NativeError::new(
                                        NativeErrorCode::ModelInvalid,
                                        format!(
                                            "failed to tokenize the reasoning end marker: {error}"
                                        ),
                                    )
                                })?;
                        branch.forced_tokens.extend(tokens);
                        supervision.reasoning_forces[index].store(false, Ordering::Release);
                    }
                }
                let token = if let Some(token) = branch.forced_tokens.pop_front() {
                    branch.sampler.accept(token);
                    token
                } else {
                    branch.sampler.sample(context, branch.logit_index)
                };
                let terminal = model.is_eog_token(token);
                supervision.record_runtime_sample(
                    index,
                    branch.generated_token_ids.len(),
                    token.0,
                    terminal,
                );
                if terminal {
                    branch.state = GenerationState::Completed;
                    branch.finish_reason = "end_of_generation".to_string();
                    branch.terminal_sampled_token_id = Some(token.0);
                    continue;
                }
                branch.generated_token_ids.push(token.0);
                let bytes = generated_token_piece(model, token).map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::DecodeFailed,
                        format!("failed to decode generated token: {error}"),
                    )
                })?;
                if let Some(trace) = &mut branch.token_piece_trace {
                    trace.push_piece(&bytes)?;
                }
                let piece = decode_generated_utf8_piece(&mut branch.decoder, &bytes, false)?;
                if branch.first_token_ms.is_none() {
                    branch.first_token_ms = Some(started.elapsed().as_millis());
                }
                append_generated_utf8_piece(&mut branch.text, &piece)?;
                branch.generated += 1;
                if !piece.is_empty() {
                    supervision.emit(GenerationEvent {
                        request_id: request.request_id.clone(),
                        branch_id: branch.request.branch_id.clone(),
                        sequence_id: branch.sequence_id,
                        input_index: index,
                        event_index: branch.event_index,
                        event: GenerationEventKind::Delta { text: piece },
                    });
                    branch.event_index += 1;
                }
                if apply_stop_sequences(&mut branch.text, &branch.request.sampling.stop) {
                    branch.state = GenerationState::Completed;
                    branch.finish_reason = "stop_sequence".to_string();
                } else if branch.generated >= branch.request.sampling.max_tokens as usize {
                    branch.state = GenerationState::Completed;
                    branch.finish_reason = "max_tokens".to_string();
                } else {
                    next_tokens.push((index, token));
                }
            }
            if next_tokens.is_empty() {
                break;
            }
            let mut batch = LlamaBatch::new(next_tokens.len(), 1);
            for (logit_index, (branch_index, token)) in next_tokens.iter().enumerate() {
                let branch = &mut branches[*branch_index];
                batch
                    .add(*token, branch.next_position, &[branch.sequence_id], true)
                    .map_err(|error| {
                        native_decode_error("failed to build generation batch", error)
                    })?;
                branch.logit_index = logit_index as i32;
                branch.next_position += 1;
                tracking
                    .token_counts
                    .insert(branch.sequence_id, branch.next_position as usize);
                tracking
                    .token_ids
                    .entry(branch.sequence_id)
                    .or_default()
                    .push(token.0);
            }
            context
                .decode(&mut batch)
                .map_err(|error| native_decode_error("failed to decode generation batch", error))?;
        }
    }
    for branch in &mut branches {
        let piece = finalize_generated_text_once(
            &mut branch.decoder,
            &mut branch.text,
            branch.finish_reason == "stop_sequence",
            &mut branch.decoder_finalized,
        )?;
        if !piece.is_empty() {
            supervision.emit(GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: branch.request.branch_id.clone(),
                sequence_id: branch.sequence_id,
                input_index: branch.sequence_id as usize,
                event_index: branch.event_index,
                event: GenerationEventKind::Delta { text: piece },
            });
            branch.event_index += 1;
        }
        if matches!(
            branch.state,
            GenerationState::Completed | GenerationState::Cancelled
        ) {
            supervision.emit_state(
                request,
                branch.request,
                branch.sequence_id as usize,
                branch.event_index,
                branch.state,
            );
            branch.event_index += 1;
        }
    }
    let duration_ms = started.elapsed().as_millis();
    let mut outputs = Vec::with_capacity(branches.len());
    let mut terminal_sampled_token_ids = Vec::with_capacity(branches.len());
    let mut token_piece_traces = Vec::with_capacity(branches.len());
    for branch in branches {
        let completion_tokens = branch.generated;
        let tokens_per_second = if duration_ms == 0 {
            0.0
        } else {
            completion_tokens as f64 / (duration_ms as f64 / 1000.0)
        };
        terminal_sampled_token_ids.push(branch.terminal_sampled_token_id);
        if let Some(trace) = branch.token_piece_trace {
            token_piece_traces.push(trace);
        }
        outputs.push(GenerationOutput {
            first_word_choice: branch.first_word_choice,
            request_id: request.request_id.clone(),
            branch_id: branch.request.branch_id.clone(),
            input_index: branch.sequence_id as usize,
            model_id: request.model_id.clone(),
            text: branch.text,
            generated_token_ids: branch.generated_token_ids,
            token_observations: None,
            state: branch.state,
            finish_reason: branch.finish_reason,
            metrics: GenerationMetrics {
                prompt_tokens: token_sets[branch.sequence_id as usize].len(),
                completion_tokens,
                shared_prefix_tokens: prefix_lengths[branch.sequence_id as usize]
                    .saturating_sub(replayed_prefix_lengths[branch.sequence_id as usize]),
                duration_ms,
                first_token_ms: branch.first_token_ms,
                tokens_per_second,
                cache: if let Some(state) = cached_states[branch.sequence_id as usize] {
                    GenerationCacheMetrics {
                        supplied_prefix_tokens: state.token_count,
                        restored_prefix_tokens: prefix_lengths[branch.sequence_id as usize]
                            .saturating_sub(replayed_prefix_lengths[branch.sequence_id as usize]),
                        replayed_prefix_tokens: replayed_prefix_lengths
                            [branch.sequence_id as usize],
                        batch_shared_prefix_tokens: 0,
                        resident_prefix_tokens: 0,
                    }
                } else {
                    implicit_text_cache_metrics(shared_uncached_prefix, resident_prefix)
                },
            },
            real_engine_invoked: true,
            fake_fixture: false,
            transport: NativeTransport::InProcess,
        });
    }
    let sequence_zero_completed = outputs
        .first()
        .is_some_and(|output| output.state == GenerationState::Completed);
    if let Some((binding, cache)) = resident {
        if sequence_zero_completed {
            cache.commit(
                binding,
                tracking.token_counts.get(&0).copied(),
                tracking.token_ids.get(&0),
            );
        } else {
            cache.invalidate();
        }
    }
    Ok(GeneratedBatchExecution {
        outputs,
        terminal_sampled_token_ids,
        token_piece_traces,
    })
}

#[allow(clippy::too_many_arguments)]
fn generate_multimodal_batch(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    multimodal: Option<&MtmdContext>,
    fingerprint: &ModelFingerprint,
    resident: &mut Option<ResidentAudioTextPrefix>,
    kv_unified: bool,
    request: &GenerationBatchRequest,
    mut supervision: BatchSupervision<'_>,
    mut tracking: SequenceTracking<'_>,
) -> NativeResult<GeneratedBatchExecution> {
    let Some(multimodal) = multimodal else {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "multimodal batch generation requires a loaded mmproj GGUF",
        ));
    };
    tracking.token_counts.clear();
    tracking.token_ids.clear();

    let normalized = normalized_generation_batch_request(request);
    let prompts = request
        .cases
        .iter()
        .map(|case| render_multimodal_case_prompt(model, &request.media, &case.input))
        .collect::<NativeResult<Vec<_>>>()?;
    let Some(prompt) = prompts.first() else {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "multimodal batch generation requires at least one case",
        ));
    };
    if prompts.iter().any(|candidate| candidate != prompt) {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedParameter,
            "multimodal batch cases must render one identical common prompt",
        ));
    }

    let supported_media_kinds = media_kinds_for_context(multimodal);
    let bitmaps = request
        .media
        .iter()
        .map(|media| media_bitmap(multimodal, &supported_media_kinds, media))
        .collect::<NativeResult<Vec<_>>>()?;
    let bitmap_refs = bitmaps.iter().collect::<Vec<_>>();
    let chunks = multimodal
        .tokenize(
            MtmdInputText {
                text: prompt.text.clone(),
                add_special: prompt.add_special,
                parse_special: true,
            },
            &bitmap_refs,
        )
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to tokenize multimodal batch prompt: {error}"),
            )
        })?;
    let prompt_tokens = chunks.total_tokens();
    if prompt_tokens == 0 {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "multimodal batch input produced an empty token sequence",
        ));
    }
    let completion_cells = request
        .cases
        .iter()
        .try_fold(0_usize, |total, case| {
            total.checked_add(case.sampling.max_tokens as usize)
        })
        .ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::MemoryBudgetExceeded,
                "multimodal batch completion cell count overflowed",
            )
        })?;
    let required_cells = prompt_tokens.checked_add(completion_cells).ok_or_else(|| {
        NativeError::new(
            NativeErrorCode::MemoryBudgetExceeded,
            "multimodal batch context cell count overflowed",
        )
    })?;
    if required_cells > context.n_ctx() as usize {
        return Err(NativeError::new(
            NativeErrorCode::PromptTooLarge,
            format!(
                "multimodal batch requires {required_cells} context cells but this model context has {}",
                context.n_ctx()
            ),
        ));
    }

    for (index, branch) in normalized.branches.iter().enumerate() {
        supervision.emit_state(&normalized, branch, index, 0, GenerationState::Prefilling);
    }
    let started = Instant::now();
    let audio_sources = audio_frame_sources(model, &bitmaps);
    let prompt_cells = multimodal_prefix_cells(&chunks, &audio_sources)?;
    let cached_prefix = request
        .cases
        .iter()
        .filter_map(|case| case.cached_prefix.as_ref())
        .max_by_key(|state| {
            common_multimodal_prefix(&saved_prefix_cells(state), &prompt_cells, true)
        })
        .cloned();
    let first = &request.cases[0];
    let prefill_request = GenerationRequest {
        request_id: request.request_id.clone(),
        model_id: request.model_id.clone(),
        input: first.input.clone(),
        sampling: first.sampling.clone(),
        media: Vec::new(),
        cached_prefix,
    };
    let retain = kv_unified
        && fingerprint.max_sequences > RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32
        && request.cases.len() <= RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as usize;
    let (next_position, restore_kind, matched) = prefill_multimodal_cached(
        model,
        context,
        multimodal,
        fingerprint,
        &prefill_request,
        &chunks,
        &audio_sources,
        resident,
        kv_unified && fingerprint.max_sequences > RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32,
        || {
            supervision
                .cancellations
                .iter()
                .all(|flag| flag.load(Ordering::Acquire))
        },
        true,
    )?;
    if !retain {
        invalidate_resident_audio_text_prefix(context, resident);
    }
    let reused = if restore_kind == Some(SequenceRestoreKind::TokenReplay) {
        0
    } else {
        matched
    };
    let copy_end = u32::try_from(next_position).map_err(|_| {
        NativeError::new(
            NativeErrorCode::DecodeFailed,
            "multimodal prompt position does not fit the KV sequence API",
        )
    })?;
    for destination in 1..request.cases.len() {
        context
            .copy_kv_cache_seq(0, destination as i32, Some(0), Some(copy_end))
            .map_err(|error| {
                NativeError::new(
                    NativeErrorCode::DecodeFailed,
                    format!("failed to copy multimodal shared KV prefix: {error}"),
                )
            })?;
    }
    for sequence_id in 0..request.cases.len() {
        tracking
            .token_counts
            .insert(sequence_id as i32, prompt_tokens);
        tracking.token_ids.insert(sequence_id as i32, Vec::new());
    }

    let retain_token_piece_traces = supervision.retain_token_piece_traces;
    let mut branches = normalized
        .branches
        .iter()
        .enumerate()
        .map(|(index, branch)| ActiveBranch {
            first_word_choice: None,
            sequence_id: index as i32,
            request: branch,
            sampler: build_sampler(model, &branch.sampling),
            decoder: UTF_8.new_decoder(),
            decoder_finalized: false,
            text: String::new(),
            generated_token_ids: Vec::with_capacity(branch.sampling.max_tokens as usize),
            token_piece_trace: retain_token_piece_traces
                .then(|| TokenPieceTrace::with_token_capacity(branch.sampling.max_tokens as usize)),
            terminal_sampled_token_id: None,
            generated: 0,
            next_position,
            // `eval_chunks(..., logits_last = true)` exposes only the final
            // common-prompt row. llama.cpp addresses that row as `-1`; there
            // is no per-sequence logit row until the first sampled tokens are
            // decoded below.
            logit_index: -1,
            state: GenerationState::Generating,
            finish_reason: String::new(),
            event_index: 1,
            first_token_ms: None,
            forced_tokens: VecDeque::new(),
        })
        .collect::<Vec<_>>();
    for branch in &mut branches {
        supervision.emit_state(
            &normalized,
            branch.request,
            branch.sequence_id as usize,
            branch.event_index,
            GenerationState::Generating,
        );
        branch.event_index += 1;
    }

    if let Some(policy) = request.first_word_choices {
        first_word_runtime::generate(
            model,
            context,
            first_word_runtime::WordChoiceExecution {
                request: &normalized,
                branches: &mut branches,
                policy,
                started,
            },
            &mut supervision,
            &mut tracking,
        )?;
    } else {
        loop {
            let mut next_tokens = Vec::<(usize, LlamaToken)>::new();
            for (index, branch) in branches.iter_mut().enumerate() {
                if branch.state != GenerationState::Generating {
                    continue;
                }
                if supervision.cancellations[index].load(Ordering::Acquire) {
                    branch.state = GenerationState::Cancelled;
                    branch.finish_reason = "cancelled".to_string();
                    let _ = context.clear_kv_cache_seq(Some(index as u32), None, None);
                    continue;
                }
                if supervision.reasoning_forces[index].load(Ordering::Acquire) {
                    supervision.mark_unrecorded_control();
                    if branch.forced_tokens.is_empty()
                        && let Some(end_marker) = active_reasoning_end_marker(&branch.text)
                    {
                        let tokens =
                            model
                                .str_to_token(end_marker, AddBos::Never)
                                .map_err(|error| {
                                    NativeError::new(
                                        NativeErrorCode::ModelInvalid,
                                        format!(
                                            "failed to tokenize the reasoning end marker: {error}"
                                        ),
                                    )
                                })?;
                        branch.forced_tokens.extend(tokens);
                        supervision.reasoning_forces[index].store(false, Ordering::Release);
                    }
                }
                let token = if let Some(token) = branch.forced_tokens.pop_front() {
                    branch.sampler.accept(token);
                    token
                } else {
                    branch.sampler.sample(context, branch.logit_index)
                };
                let terminal = model.is_eog_token(token);
                supervision.record_runtime_sample(
                    index,
                    branch.generated_token_ids.len(),
                    token.0,
                    terminal,
                );
                if terminal {
                    branch.state = GenerationState::Completed;
                    branch.finish_reason = "end_of_generation".to_string();
                    branch.terminal_sampled_token_id = Some(token.0);
                    continue;
                }
                branch.generated_token_ids.push(token.0);
                let bytes = generated_token_piece(model, token).map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::DecodeFailed,
                        format!("failed to decode generated token: {error}"),
                    )
                })?;
                if let Some(trace) = &mut branch.token_piece_trace {
                    trace.push_piece(&bytes)?;
                }
                let piece = decode_generated_utf8_piece(&mut branch.decoder, &bytes, false)?;
                if branch.first_token_ms.is_none() {
                    branch.first_token_ms = Some(started.elapsed().as_millis());
                }
                append_generated_utf8_piece(&mut branch.text, &piece)?;
                branch.generated += 1;
                if !piece.is_empty() {
                    supervision.emit(GenerationEvent {
                        request_id: request.request_id.clone(),
                        branch_id: branch.request.branch_id.clone(),
                        sequence_id: branch.sequence_id,
                        input_index: index,
                        event_index: branch.event_index,
                        event: GenerationEventKind::Delta { text: piece },
                    });
                    branch.event_index += 1;
                }
                if apply_stop_sequences(&mut branch.text, &branch.request.sampling.stop) {
                    branch.state = GenerationState::Completed;
                    branch.finish_reason = "stop_sequence".to_string();
                } else if branch.generated >= branch.request.sampling.max_tokens as usize {
                    branch.state = GenerationState::Completed;
                    branch.finish_reason = "max_tokens".to_string();
                } else {
                    next_tokens.push((index, token));
                }
            }
            if next_tokens.is_empty() {
                break;
            }
            let mut batch = LlamaBatch::new(next_tokens.len(), 1);
            for (logit_index, (branch_index, token)) in next_tokens.iter().enumerate() {
                let branch = &mut branches[*branch_index];
                batch
                    .add(*token, branch.next_position, &[branch.sequence_id], true)
                    .map_err(|error| {
                        native_decode_error("failed to build multimodal generation batch", error)
                    })?;
                branch.logit_index = logit_index as i32;
                branch.next_position += 1;
                tracking
                    .token_counts
                    .insert(branch.sequence_id, branch.next_position as usize);
                tracking
                    .token_ids
                    .entry(branch.sequence_id)
                    .or_default()
                    .push(token.0);
            }
            context.decode(&mut batch).map_err(|error| {
                native_decode_error("failed to decode multimodal generation batch", error)
            })?;
        }
    }
    for branch in &mut branches {
        let piece = finalize_generated_text_once(
            &mut branch.decoder,
            &mut branch.text,
            branch.finish_reason == "stop_sequence",
            &mut branch.decoder_finalized,
        )?;
        if !piece.is_empty() {
            supervision.emit(GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: branch.request.branch_id.clone(),
                sequence_id: branch.sequence_id,
                input_index: branch.sequence_id as usize,
                event_index: branch.event_index,
                event: GenerationEventKind::Delta { text: piece },
            });
            branch.event_index += 1;
        }
        if matches!(
            branch.state,
            GenerationState::Completed | GenerationState::Cancelled
        ) {
            supervision.emit_state(
                &normalized,
                branch.request,
                branch.sequence_id as usize,
                branch.event_index,
                branch.state,
            );
            branch.event_index += 1;
        }
    }

    let duration_ms = started.elapsed().as_millis();
    let mut outputs = Vec::with_capacity(branches.len());
    let mut terminal_sampled_token_ids = Vec::with_capacity(branches.len());
    let mut token_piece_traces = Vec::with_capacity(branches.len());
    for branch in branches {
        let completion_tokens = branch.generated;
        let tokens_per_second = if duration_ms == 0 {
            0.0
        } else {
            completion_tokens as f64 / (duration_ms as f64 / 1000.0)
        };
        terminal_sampled_token_ids.push(branch.terminal_sampled_token_id);
        if let Some(trace) = branch.token_piece_trace {
            token_piece_traces.push(trace);
        }
        outputs.push(GenerationOutput {
            first_word_choice: branch.first_word_choice,
            request_id: request.request_id.clone(),
            branch_id: branch.request.branch_id.clone(),
            input_index: branch.sequence_id as usize,
            model_id: request.model_id.clone(),
            text: branch.text,
            generated_token_ids: branch.generated_token_ids,
            token_observations: None,
            state: branch.state,
            finish_reason: branch.finish_reason,
            metrics: GenerationMetrics {
                prompt_tokens,
                completion_tokens,
                shared_prefix_tokens: prompt_tokens,
                duration_ms,
                first_token_ms: branch.first_token_ms,
                tokens_per_second,
                cache: GenerationCacheMetrics {
                    supplied_prefix_tokens: prefill_request
                        .cached_prefix
                        .as_ref()
                        .map_or(0, |state| state.token_count),
                    restored_prefix_tokens: if restore_kind
                        == Some(SequenceRestoreKind::NativeState)
                    {
                        reused
                    } else {
                        0
                    },
                    replayed_prefix_tokens: if restore_kind
                        == Some(SequenceRestoreKind::TokenReplay)
                    {
                        matched
                    } else {
                        0
                    },
                    batch_shared_prefix_tokens: prompt_tokens.saturating_sub(reused),
                    resident_prefix_tokens: if restore_kind.is_none() { reused } else { 0 },
                },
            },
            real_engine_invoked: true,
            fake_fixture: false,
            transport: NativeTransport::InProcess,
        });
    }
    Ok(GeneratedBatchExecution {
        outputs,
        terminal_sampled_token_ids,
        token_piece_traces,
    })
}

fn normalized_generation_batch_request(
    request: &GenerationBatchRequest,
) -> SharedPrefixBatchRequest {
    SharedPrefixBatchRequest {
        request_id: request.request_id.clone(),
        model_id: request.model_id.clone(),
        common_messages: Vec::new(),
        chat_template: ChatTemplateChoice::ModelDefault,
        branches: request
            .cases
            .iter()
            .map(|case| BranchRequest {
                branch_id: case.case_id.clone(),
                label: case.case_id.clone(),
                instruction: String::new(),
                sampling: case.sampling.clone(),
                messages: Vec::new(),
                cached_prefix: case.cached_prefix.clone(),
            })
            .collect(),
        cached_prefix: None,
    }
}

fn prepare_generation_batch(
    model: &LlamaModel,
    request: &GenerationBatchRequest,
) -> NativeResult<(SharedPrefixBatchRequest, Vec<Vec<LlamaToken>>)> {
    let token_sets = request
        .cases
        .iter()
        .enumerate()
        .map(|(index, case)| generation_case_tokens(model, case, index))
        .collect::<NativeResult<Vec<_>>>()?;
    Ok((normalized_generation_batch_request(request), token_sets))
}

fn exact_generation_case_token_ids(case: &GenerationCase) -> Option<&[i32]> {
    match &case.input {
        GenerationInput::Completion { prompts } => match prompts.as_slice() {
            [CompletionPrompt::Tokens { token_ids }] if !token_ids.is_empty() => Some(token_ids),
            _ => None,
        },
        GenerationInput::Chat { .. } | GenerationInput::FillInMiddle { .. } => None,
    }
}

fn is_exact_token_generation_batch(request: &GenerationBatchRequest) -> bool {
    !request.cases.is_empty()
        && request
            .cases
            .iter()
            .all(|case| exact_generation_case_token_ids(case).is_some())
}

fn exact_batch_shared_prefix_tokens(request: &GenerationBatchRequest) -> Option<usize> {
    usize::try_from(
        exact_token_batch_cell_budget(request)
            .ok()?
            .shared_uncached_prefix_tokens(),
    )
    .ok()
}

fn is_statically_sealable_generation_batch(
    request: &GenerationBatchRequest,
    admission: GenerationBatchAdmission,
) -> bool {
    matches!(
        admission,
        GenerationBatchAdmission::ExactBatch | GenerationBatchAdmission::Cooperative
    ) && request.first_word_choices.is_none()
        && request.media.is_empty()
        && is_exact_token_generation_batch(request)
        && request
            .cases
            .iter()
            .all(|case| case.cached_prefix.is_none() && case.sampling.seed != u32::MAX)
}

fn is_sealable_generation_batch(
    request: &GenerationBatchRequest,
    admission: GenerationBatchAdmission,
    unrecorded_control_used: bool,
) -> bool {
    is_statically_sealable_generation_batch(request, admission) && !unrecorded_control_used
}

fn should_retain_authority_evidence(
    statically_sealable: bool,
    strict_precheck: &NativeResult<()>,
) -> bool {
    statically_sealable && strict_precheck.is_ok()
}

fn verify_generation_batch_authority(
    model: &LlamaModel,
    request: GenerationBatchRequest,
    model_fingerprint: ModelFingerprint,
    outputs: &[GenerationOutput],
    capture: GenerationAuthorityCapture,
    artifacts: &ModelArtifactGuards,
) -> NativeResult<VerifiedGenerationEvidence> {
    let GenerationAuthorityCapture {
        terminal_sampled_token_ids,
        events,
        token_piece_traces,
    } = capture;
    if token_piece_traces.len() != outputs.len() {
        return Err(generation_verification_error(
            "token-piece trace count does not match the generated outputs",
        ));
    }
    let decoded_token_text = outputs
        .iter()
        .zip(&token_piece_traces)
        .map(|(output, trace)| {
            validate_live_token_piece_trace(model, output, trace)?;
            strict_verified_utf8_bytes(trace.raw_piece_bytes())
        })
        .collect::<NativeResult<Vec<_>>>()?;
    validate_verified_generation_batch(
        &request,
        &model_fingerprint,
        outputs,
        &terminal_sampled_token_ids,
        &events,
        &decoded_token_text,
        |token_id| model.is_eog_token(LlamaToken::new(token_id)),
    )?;
    // This is deliberately the last fallible check before producing the
    // private evidence that `wait_verified` can turn into authority, after all
    // tokenizer/EOG queries made during validation.
    artifacts.verify_strict_unchanged(&model_fingerprint)?;
    Ok(VerifiedGenerationEvidence {
        request,
        model_fingerprint,
        terminal_sampled_token_ids,
        events,
        token_piece_traces,
    })
}

fn validate_live_token_piece_trace(
    model: &LlamaModel,
    output: &GenerationOutput,
    trace: &TokenPieceTrace,
) -> NativeResult<()> {
    trace.validate(output.generated_token_ids.len())?;
    for (index, (token_id, boundaries)) in output
        .generated_token_ids
        .iter()
        .zip(trace.cumulative_boundaries.windows(2))
        .enumerate()
    {
        let start = usize::try_from(boundaries[0]).map_err(|_| {
            generation_verification_error("token-piece start boundary does not fit usize")
        })?;
        let end = usize::try_from(boundaries[1]).map_err(|_| {
            generation_verification_error("token-piece end boundary does not fit usize")
        })?;
        let captured = trace.raw_piece_bytes.get(start..end).ok_or_else(|| {
            generation_verification_error("token-piece boundary falls outside captured bytes")
        })?;
        let expected =
            generated_token_piece(model, LlamaToken::new(*token_id)).map_err(|error| {
                generation_verification_error(format!(
                    "failed to verify generated token piece {index}: {error}"
                ))
            })?;
        if captured != expected {
            return Err(generation_verification_error(
                "captured token-piece bytes disagree with the sampled token ID",
            ));
        }
    }
    Ok(())
}

fn validate_verified_generation_batch<F>(
    request: &GenerationBatchRequest,
    model_fingerprint: &ModelFingerprint,
    outputs: &[GenerationOutput],
    terminal_sampled_token_ids: &[Option<i32>],
    events: &[GenerationEvent],
    decoded_token_text: &[String],
    is_eog_token: F,
) -> NativeResult<()>
where
    F: Fn(i32) -> bool,
{
    if !is_exact_token_generation_batch(request) {
        return Err(generation_verification_error(
            "only exact-token completion batches can receive owner-worker authority",
        ));
    }
    if request
        .cases
        .iter()
        .any(|case| case.cached_prefix.is_some())
    {
        return Err(generation_verification_error(
            "caller-supplied cached state cannot receive owner-worker authority",
        ));
    }
    if request
        .cases
        .iter()
        .any(|case| case.sampling.seed == u32::MAX)
    {
        return Err(generation_verification_error(
            "the random default-seed sentinel cannot receive owner-worker authority",
        ));
    }
    if request.model_id != model_fingerprint.model_id {
        return Err(generation_verification_error(
            "request and live model fingerprint IDs disagree",
        ));
    }
    if outputs.len() != request.cases.len()
        || decoded_token_text.len() != outputs.len()
        || terminal_sampled_token_ids.len() != outputs.len()
    {
        return Err(generation_verification_error(
            "verified output count does not match the exact submitted batch",
        ));
    }
    let expected_shared_prefix = exact_batch_shared_prefix_tokens(request).ok_or_else(|| {
        generation_verification_error("failed to derive exact batch prefix metrics")
    })?;

    let mut next_event_indexes = vec![0_u64; request.cases.len()];
    let mut terminal_states = vec![None; request.cases.len()];
    let mut delta_text = vec![String::new(); request.cases.len()];
    for event in events {
        let Some(case) = request.cases.get(event.input_index) else {
            return Err(generation_verification_error(
                "retained event input index is outside the submitted batch",
            ));
        };
        let expected_sequence_id = i32::try_from(event.input_index).map_err(|_| {
            generation_verification_error("retained event input index does not fit sequence ID")
        })?;
        if event.request_id != request.request_id
            || event.branch_id != case.case_id
            || event.sequence_id != expected_sequence_id
        {
            return Err(generation_verification_error(
                "retained event request, case, or sequence identity disagrees",
            ));
        }
        let expected_event_index = next_event_indexes[event.input_index];
        if event.event_index != expected_event_index {
            return Err(generation_verification_error(
                "retained event indexes are not contiguous per case",
            ));
        }
        if terminal_states[event.input_index].is_some() {
            return Err(generation_verification_error(
                "retained ledger contains an event after a case terminal",
            ));
        }
        match &event.event {
            GenerationEventKind::State {
                state: GenerationState::Prefilling,
            } if event.event_index == 0 => {}
            GenerationEventKind::State {
                state: GenerationState::Generating,
            } if event.event_index == 1 => {}
            GenerationEventKind::State { state }
                if event.event_index >= 2
                    && matches!(
                        state,
                        GenerationState::Completed | GenerationState::Cancelled
                    ) =>
            {
                terminal_states[event.input_index] = Some(*state);
            }
            GenerationEventKind::Delta { text } if event.event_index >= 2 && !text.is_empty() => {
                delta_text[event.input_index].push_str(text);
            }
            _ => {
                return Err(generation_verification_error(
                    "retained ledger contains an impossible generation event transition",
                ));
            }
        }
        next_event_indexes[event.input_index] = expected_event_index
            .checked_add(1)
            .ok_or_else(|| generation_verification_error("retained event index overflowed"))?;
    }

    for (index, (case, output)) in request.cases.iter().zip(outputs).enumerate() {
        let prompt_token_ids = exact_generation_case_token_ids(case).ok_or_else(|| {
            generation_verification_error("verified case lost its exact token prompt")
        })?;
        if output.request_id != request.request_id
            || output.model_id != request.model_id
            || output.branch_id != case.case_id
            || output.input_index != index
        {
            return Err(generation_verification_error(
                "ordered output identity disagrees with the submitted request",
            ));
        }
        if !output.real_engine_invoked
            || output.fake_fixture
            || output.transport != NativeTransport::InProcess
        {
            return Err(generation_verification_error(
                "verified output lacks real in-process engine evidence",
            ));
        }
        if output.generated_token_ids.len() != output.metrics.completion_tokens {
            return Err(generation_verification_error(
                "generated token evidence disagrees with completion metrics",
            ));
        }
        if output.metrics.prompt_tokens != prompt_token_ids.len()
            || output.generated_token_ids.len() > case.sampling.max_tokens as usize
            || output.metrics.shared_prefix_tokens != expected_shared_prefix
            || output.metrics.cache.supplied_prefix_tokens != 0
            || output.metrics.cache.restored_prefix_tokens != 0
            || output.metrics.cache.replayed_prefix_tokens != 0
            || output.metrics.cache.batch_shared_prefix_tokens != expected_shared_prefix
        {
            return Err(generation_verification_error(
                "output prompt, generation, or uncached-prefix metrics disagree",
            ));
        }
        if output
            .generated_token_ids
            .iter()
            .copied()
            .any(&is_eog_token)
        {
            return Err(generation_verification_error(
                "generated prose token evidence contains an unseparated EOG token",
            ));
        }
        if !matches!(
            output.state,
            GenerationState::Completed | GenerationState::Cancelled
        ) || terminal_states[index] != Some(output.state)
        {
            return Err(generation_verification_error(
                "output and retained terminal states disagree",
            ));
        }
        if delta_text[index] != decoded_token_text[index] {
            return Err(generation_verification_error(
                "retained delta text disagrees with the exact generated token IDs",
            ));
        }
        let terminal_sampled_token_id = terminal_sampled_token_ids[index];
        match (output.state, output.finish_reason.as_str()) {
            (GenerationState::Cancelled, "cancelled")
                if terminal_sampled_token_id.is_none()
                    && output.text == decoded_token_text[index] => {}
            (GenerationState::Completed, "end_of_generation")
                if terminal_sampled_token_id.is_some_and(&is_eog_token)
                    && output.text == decoded_token_text[index] => {}
            (GenerationState::Completed, "max_tokens")
                if terminal_sampled_token_id.is_none()
                    && output.text == decoded_token_text[index]
                    && output.generated_token_ids.len() == case.sampling.max_tokens as usize => {}
            (GenerationState::Completed, "stop_sequence")
                if terminal_sampled_token_id.is_none()
                    && stop_sequence_start(&decoded_token_text[index], &case.sampling.stop)
                        .is_some_and(|start| output.text == decoded_token_text[index][..start]) => {
            }
            _ => {
                return Err(generation_verification_error(
                    "output text, stop condition, state, and finish reason disagree",
                ));
            }
        }
    }
    Ok(())
}

/// Preserve the spelling of every sampled non-EOG token, including controls.
/// llama.cpp deliberately emits zero bytes for controls when `special` is
/// false; the Rust binding reports that legitimate suppression as an unknown
/// token type. Explicit rendering preserves both output and replay evidence.
/// Actual unsupported tokens and oversized pieces still return their errors.
fn generated_token_piece(
    model: &LlamaModel,
    token: LlamaToken,
) -> Result<Vec<u8>, llama_cpp_2::TokenToStringError> {
    model.token_to_piece_bytes(token, MAX_TOKEN_PIECE_BYTES, true, None)
}

fn decode_verified_token_text(model: &LlamaModel, token_ids: &[i32]) -> NativeResult<String> {
    let mut pieces = Vec::with_capacity(token_ids.len());
    for token_id in token_ids {
        let bytes = generated_token_piece(model, LlamaToken::new(*token_id)).map_err(|error| {
            generation_verification_error(format!(
                "failed to re-decode generated token evidence: {error}"
            ))
        })?;
        pieces.push(bytes);
    }
    strict_verified_utf8(&pieces)
}

fn strict_verified_utf8(pieces: &[Vec<u8>]) -> NativeResult<String> {
    let byte_count = pieces.iter().try_fold(0_usize, |total, piece| {
        checked_generated_output_len(total, piece.len())
    })?;
    let mut bytes = Vec::with_capacity(byte_count);
    for piece in pieces {
        bytes.extend_from_slice(piece);
    }
    strict_verified_utf8_bytes(&bytes)
}

fn strict_verified_utf8_bytes(bytes: &[u8]) -> NativeResult<String> {
    std::str::from_utf8(bytes)
        .map(str::to_owned)
        .map_err(|error| {
            generation_verification_error(format!(
                "generated token pieces are not complete canonical UTF-8: {error}"
            ))
        })
}

/// Match the earliest byte position, independent of stop-list ordering. `find`
/// returns a UTF-8 boundary and catches delimiters split across sampled pieces.
fn stop_sequence_start(text: &str, stops: &[String]) -> Option<usize> {
    stops
        .iter()
        .filter(|stop| !stop.is_empty())
        .filter_map(|stop| text.find(stop.as_str()))
        .min()
}

fn apply_stop_sequences(text: &mut String, stops: &[String]) -> bool {
    let Some(start) = stop_sequence_start(text, stops) else {
        return false;
    };
    text.truncate(start);
    true
}

/// Flush the exact sampled-byte stream for event evidence, but never append
/// decoder residue to authoritative text after a stop boundary was accepted.
fn finalize_generated_text(
    decoder: &mut encoding_rs::Decoder,
    text: &mut String,
    stopped: bool,
) -> NativeResult<String> {
    let piece = decode_generated_utf8_piece(decoder, &[], true)?;
    if !stopped {
        append_generated_utf8_piece(text, &piece)?;
    }
    Ok(piece)
}

/// Word admission may finish UTF-8 at EOG before the common terminal-event
/// path runs. encoding_rs forbids reusing a finished decoder, even with no bytes.
fn finalize_generated_text_once(
    decoder: &mut encoding_rs::Decoder,
    text: &mut String,
    stopped: bool,
    finalized: &mut bool,
) -> NativeResult<String> {
    if *finalized {
        return Ok(String::new());
    }
    let piece = finalize_generated_text(decoder, text, stopped)?;
    *finalized = true;
    Ok(piece)
}

fn append_generated_utf8_piece(output: &mut String, piece: &str) -> NativeResult<()> {
    let _ = checked_generated_output_len(output.len(), piece.len())?;
    output.push_str(piece);
    Ok(())
}

fn decode_generated_utf8_piece(
    decoder: &mut encoding_rs::Decoder,
    bytes: &[u8],
    last: bool,
) -> NativeResult<String> {
    let capacity = decoder.max_utf8_buffer_length(bytes.len()).ok_or_else(|| {
        NativeError::new(
            NativeErrorCode::MemoryBudgetExceeded,
            "generated UTF-8 decoder capacity overflowed",
        )
    })?;
    let mut piece = String::new();
    piece.try_reserve_exact(capacity).map_err(|error| {
        NativeError::new(
            NativeErrorCode::MemoryBudgetExceeded,
            format!("generated UTF-8 decoder allocation failed: {error}"),
        )
    })?;
    let mut remaining = bytes;
    loop {
        let (result, read, _had_errors) = decoder.decode_to_string(remaining, &mut piece, last);
        remaining = remaining.get(read..).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::DecodeFailed,
                "generated UTF-8 decoder consumed beyond its input",
            )
        })?;
        match result {
            CoderResult::InputEmpty if remaining.is_empty() => return Ok(piece),
            CoderResult::InputEmpty => {
                return Err(NativeError::new(
                    NativeErrorCode::DecodeFailed,
                    "generated UTF-8 decoder left unconsumed input",
                ));
            }
            CoderResult::OutputFull => {
                let additional =
                    decoder
                        .max_utf8_buffer_length(remaining.len())
                        .ok_or_else(|| {
                            NativeError::new(
                                NativeErrorCode::MemoryBudgetExceeded,
                                "generated UTF-8 decoder retry capacity overflowed",
                            )
                        })?;
                piece.try_reserve(additional.max(1)).map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::MemoryBudgetExceeded,
                        format!("generated UTF-8 decoder retry allocation failed: {error}"),
                    )
                })?;
            }
        }
    }
}

fn checked_generated_output_len(current: usize, additional: usize) -> NativeResult<usize> {
    let next = current.checked_add(additional).ok_or_else(|| {
        NativeError::new(
            NativeErrorCode::MemoryBudgetExceeded,
            "generated UTF-8 output byte count overflowed",
        )
    })?;
    if next > MAX_GENERATED_OUTPUT_BYTES {
        return Err(NativeError::new(
            NativeErrorCode::MemoryBudgetExceeded,
            format!(
                "generated UTF-8 output exceeds the {MAX_GENERATED_OUTPUT_BYTES}-byte per-case ceiling"
            ),
        ));
    }
    Ok(next)
}

fn generation_verification_error(message: impl Into<String>) -> NativeError {
    NativeError::new(NativeErrorCode::Internal, message)
}

fn generation_case_tokens(
    model: &LlamaModel,
    case: &GenerationCase,
    case_index: usize,
) -> NativeResult<Vec<LlamaToken>> {
    match &case.input {
        GenerationInput::Chat { messages, template } => {
            let rendered =
                render_messages_prompt_with_template(model, messages.clone(), true, template)?;
            model
                .str_to_token(&rendered, AddBos::Always)
                .map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::ModelInvalid,
                        format!("failed to tokenize generation case {case_index}: {error}"),
                    )
                })
        }
        GenerationInput::Completion { prompts } => {
            let Some(prompt) = prompts.first() else {
                return Err(NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    format!("generation case {case_index} has no completion prompt"),
                ));
            };
            completion_prompt_tokens(model, prompt, case_index)
        }
        GenerationInput::FillInMiddle { .. } => Err(NativeError::new(
            NativeErrorCode::UnsupportedPromptForm,
            format!(
                "generation case {case_index} requested fill-in-middle without a verified model-specific token contract"
            ),
        )),
    }
}

fn completion_prompt_tokens(
    model: &LlamaModel,
    prompt: &CompletionPrompt,
    index: usize,
) -> NativeResult<Vec<LlamaToken>> {
    match prompt {
        CompletionPrompt::Text {
            text,
            special_tokens,
        } => model
            .str_to_token(
                text,
                match special_tokens {
                    SpecialTokenPolicy::NoBosParseSpecial => AddBos::Never,
                    SpecialTokenPolicy::AddBosParseSpecial => AddBos::Always,
                },
            )
            .map_err(|error| {
                NativeError::new(
                    NativeErrorCode::ModelInvalid,
                    format!("failed to tokenize completion prompt {index}: {error}"),
                )
            }),
        CompletionPrompt::Tokens { token_ids } => {
            let vocabulary_size = model.n_vocab();
            if let Some(invalid) = token_ids
                .iter()
                .find(|token| **token < 0 || **token >= vocabulary_size)
            {
                return Err(NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    format!(
                        "completion prompt {index} contains token ID {invalid} outside vocabulary 0..{vocabulary_size}"
                    ),
                ));
            }
            Ok(token_ids.iter().copied().map(LlamaToken::new).collect())
        }
    }
}

fn prepare_input(model: &LlamaModel, input: GenerationInput) -> NativeResult<Vec<PreparedPrompt>> {
    match input {
        GenerationInput::Chat { messages, template } => {
            let rendered = render_messages_prompt_with_template(model, messages, true, &template)?;
            let tokens = model
                .str_to_token(&rendered, AddBos::Always)
                .map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::ModelInvalid,
                        format!("failed to tokenize rendered chat prompt: {error}"),
                    )
                })?;
            Ok(vec![PreparedPrompt {
                input_index: 0,
                prompt_form: PromptForm::Chat,
                token_policy: PromptTokenPolicy::ChatTemplate,
                source_sha256: format!("{:x}", Sha256::digest(rendered.as_bytes())),
                token_ids: tokens.into_iter().map(|token| token.0).collect(),
            }])
        }
        GenerationInput::Completion { prompts } => prompts
            .iter()
            .enumerate()
            .map(|(index, prompt)| {
                let tokens = completion_prompt_tokens(model, prompt, index)?;
                let (token_policy, source_sha256) = match prompt {
                    CompletionPrompt::Text {
                        text,
                        special_tokens,
                    } => (
                        match special_tokens {
                            SpecialTokenPolicy::NoBosParseSpecial => {
                                PromptTokenPolicy::NoBosParseSpecial
                            }
                            SpecialTokenPolicy::AddBosParseSpecial => {
                                PromptTokenPolicy::AddBosParseSpecial
                            }
                        },
                        format!("{:x}", Sha256::digest(text.as_bytes())),
                    ),
                    CompletionPrompt::Tokens { token_ids } => {
                        let mut hasher = Sha256::new();
                        for token in token_ids {
                            hasher.update(token.to_le_bytes());
                        }
                        (
                            PromptTokenPolicy::ExactTokenIds,
                            format!("{:x}", hasher.finalize()),
                        )
                    }
                };
                Ok(PreparedPrompt {
                    input_index: index,
                    prompt_form: PromptForm::Completion,
                    token_policy,
                    source_sha256,
                    token_ids: tokens.into_iter().map(|token| token.0).collect(),
                })
            })
            .collect(),
        GenerationInput::FillInMiddle { .. } => Err(NativeError::new(
            NativeErrorCode::UnsupportedPromptForm,
            "fill-in-middle prompt preparation requires a verified model-specific FIM token contract",
        )),
    }
}

#[cfg(test)]
static SAVED_PREFIX_REPLAY_DECODES: std::sync::atomic::AtomicUsize =
    std::sync::atomic::AtomicUsize::new(0);

#[cfg(test)]
static FAIL_NEXT_REPLAY_AFTER_DECODE: AtomicBool = AtomicBool::new(false);

fn reusable_saved_tokens(state: &SequenceStateBlob, prompt: &[LlamaToken]) -> usize {
    state
        .token_ids
        .iter()
        .zip(prompt)
        .take(prompt.len().saturating_sub(1))
        .take_while(|(a, b)| **a == b.0)
        .count()
}

#[allow(clippy::too_many_arguments)]
fn restore_saved_prefix(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    fingerprint: &ModelFingerprint,
    state: &SequenceStateBlob,
    destination: i32,
    matched: usize,
    cancelled: impl Fn() -> bool,
) -> NativeResult<SequenceRestoreKind> {
    validate_saved_sequence(state, destination, model.n_vocab(), fingerprint)?;
    if matched == 0 || matched > state.token_count {
        return Err(NativeError::new(
            NativeErrorCode::CacheIncompatible,
            "empty or oversized shared cache prefix",
        ));
    }
    if cancelled() {
        return Err(NativeError::new(
            NativeErrorCode::Cancelled,
            "cancelled before cache restore",
        ));
    }
    if state_buffer::import_sequence(context, fingerprint, state, destination)?
        && (matched == state.token_count
            || context
                .clear_kv_cache_seq(Some(destination as u32), Some(matched as u32), None)
                .map_err(|e| native_decode_error("failed to crop restored prefix", e))?)
    {
        return Ok(SequenceRestoreKind::NativeState);
    }
    if !state.cells.is_empty() {
        return Err(NativeError::new(
            NativeErrorCode::CacheIncompatible,
            "mixed audio state requires an authenticated rewindable native export",
        ));
    }
    // Some recurrent architectures cannot roll back arbitrary positions. Only
    // report native reuse if the backend actually retained the common prefix.
    let cleared = context
        .clear_kv_cache_seq(Some(destination as u32), None, None)
        .map_err(|e| native_decode_error("failed to clear replay sequence", e))?;
    let tokens = state.token_ids[..matched]
        .iter()
        .copied()
        .map(LlamaToken)
        .collect::<Vec<_>>();
    replay_after_sequence_clear(cleared, || {
        decode_tokens_chunked_cancellable(context, &tokens, destination, 0, false, cancelled)
    })?;
    Ok(SequenceRestoreKind::TokenReplay)
}

fn restore_saved_sequence(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    fingerprint: &ModelFingerprint,
    state: &SequenceStateBlob,
    destination_sequence_id: i32,
) -> NativeResult<SequenceRestoreKind> {
    validate_saved_sequence(state, destination_sequence_id, model.n_vocab(), fingerprint)?;
    if state_buffer::import_sequence(context, fingerprint, state, destination_sequence_id)? {
        return Ok(SequenceRestoreKind::NativeState);
    }
    if !state.cells.is_empty() {
        return Err(NativeError::new(
            NativeErrorCode::CacheIncompatible,
            "mixed audio state cannot be reconstructed by token replay",
        ));
    }
    // Serialized data is not native parser authority. Recompute a durable
    // prefix through the ordinary checked token decode path instead.
    let cleared = context
        .clear_kv_cache_seq(Some(destination_sequence_id as u32), None, None)
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::CacheIncompatible,
                format!("failed to clear saved sequence: {error}"),
            )
        })?;
    let tokens = state
        .token_ids
        .iter()
        .copied()
        .map(LlamaToken)
        .collect::<Vec<_>>();
    replay_after_sequence_clear(cleared, || {
        #[cfg(test)]
        SAVED_PREFIX_REPLAY_DECODES.fetch_add(1, Ordering::SeqCst);
        decode_tokens_chunked_cancellable(
            context,
            &tokens,
            destination_sequence_id,
            0,
            false,
            || false,
        )
    })?;
    #[cfg(test)]
    if FAIL_NEXT_REPLAY_AFTER_DECODE.swap(false, Ordering::SeqCst) {
        return Err(NativeError::new(
            NativeErrorCode::DecodeFailed,
            "injected replay decode failure",
        ));
    }
    Ok(SequenceRestoreKind::TokenReplay)
}

fn replay_after_sequence_clear(
    cleared: bool,
    decode: impl FnOnce() -> NativeResult<()>,
) -> NativeResult<()> {
    if !cleared {
        return Err(NativeError::new(
            NativeErrorCode::CacheIncompatible,
            "native context rejected sequence removal before replay",
        ));
    }
    decode()
}

fn validate_saved_sequence(
    state: &SequenceStateBlob,
    destination: i32,
    vocabulary_size: i32,
    fingerprint: &ModelFingerprint,
) -> NativeResult<()> {
    if destination < 0
        || destination as u32 >= fingerprint.max_sequences
        || state.token_count == 0
        || (state.cells.is_empty() && state.token_count != state.token_ids.len())
        || (!state.cells.is_empty() && (state.cells.len() != state.token_count
            || leading_cell_tokens(&state.cells) != state.token_ids
            || state.cells.iter().any(|cell| matches!(cell, MultimodalPrefixCell::Text(token) if *token < 0 || *token >= vocabulary_size))))
        || state.token_count > fingerprint.context_tokens as usize
        || state
            .token_ids
            .iter()
            .any(|token| *token < 0 || *token >= vocabulary_size)
    {
        return Err(NativeError::new(
            NativeErrorCode::CacheIncompatible,
            "saved sequence token metadata is outside the resident context",
        ));
    }
    state_buffer::validate_binding(state, fingerprint)
}

#[cfg(test)]
static PREFIX_PREFILL_REUSED_TOKENS: AtomicUsize = AtomicUsize::new(0);

fn prefill_shared_prefix(
    model: &LlamaModel,
    fingerprint: &ModelFingerprint,
    context: &mut LlamaContext<'_>,
    request: &SharedPrefixBatchRequest,
    sequence_token_counts: &mut HashMap<i32, usize>,
    sequence_token_ids: &mut HashMap<i32, Vec<i32>>,
    resident: (&[i32], Option<&ResidentAudioTextPrefix>),
) -> NativeResult<Vec<i32>> {
    sequence_token_counts.clear();
    sequence_token_ids.clear();
    let prompt = render_messages_prompt_with_template(
        model,
        request.common_messages.clone(),
        false,
        &request.chat_template,
    )?;
    let tokens = model
        .str_to_token(&prompt, AddBos::Always)
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to tokenize the common cache prefix: {error}"),
            )
        })?;
    if tokens.is_empty() {
        return Err(NativeError::new(
            NativeErrorCode::CacheIncompatible,
            "the common messages produced no reusable rendered prompt prefix",
        ));
    }
    if tokens.len() > context.n_ctx() as usize {
        return Err(NativeError::new(
            NativeErrorCode::PromptTooLarge,
            "the common cache prefix exceeds the native context",
        ));
    }
    let shared = |cached: &[i32]| {
        cached
            .iter()
            .zip(&tokens)
            .take_while(|(a, b)| **a == b.0)
            .count()
    };
    let text_match = shared(resident.0);
    let media_match = resident.1.map_or(0, |prefix| shared(&prefix.token_ids));
    let (source, resident_match) = if media_match > text_match {
        (
            resident.1.map_or(0, |prefix| prefix.sequence_id),
            media_match,
        )
    } else {
        (0, text_match)
    };
    let supplied_match = request
        .cached_prefix
        .as_ref()
        .map_or(0, |state| reusable_saved_tokens(state, &tokens));
    let mut matched = 0;
    if resident_prefix_wins(resident_match, supplied_match) {
        clear_audio_working_sequences(context, fingerprint.max_sequences, Some(source))?;
        let trimmed = context
            .clear_kv_cache_seq(Some(source as u32), Some(resident_match as u32), None)
            .map_err(|error| {
                native_decode_error("failed to trim cache preparation prefix", error)
            })?;
        if trimmed {
            if source != 0 {
                context
                    .copy_kv_cache_seq(source, 0, Some(0), Some(resident_match as u32))
                    .map_err(|error| {
                        native_decode_error("failed to reuse cache preparation prefix", error)
                    })?;
                context
                    .clear_kv_cache_seq(Some(source as u32), None, None)
                    .map_err(|error| {
                        native_decode_error("failed to release cache preparation lane", error)
                    })?;
            }
            matched = resident_match;
        } else {
            context.clear_kv_cache();
        }
    } else {
        if let Some(state) = request
            .cached_prefix
            .as_ref()
            .filter(|_| supplied_match > 0)
        {
            validate_saved_sequence(state, 0, model.n_vocab(), fingerprint)?;
        }
        context.clear_kv_cache();
        if let Some(state) = request
            .cached_prefix
            .as_ref()
            .filter(|_| supplied_match > 0)
        {
            restore_saved_prefix(
                model,
                context,
                fingerprint,
                state,
                0,
                supplied_match,
                || false,
            )?;
            matched = supplied_match;
        }
    }
    #[cfg(test)]
    PREFIX_PREFILL_REUSED_TOKENS.store(matched, Ordering::SeqCst);
    decode_tokens_chunked_cancellable(
        context,
        &tokens[matched..],
        0,
        matched as i32,
        false,
        || false,
    )?;
    let token_ids = tokens.iter().map(|token| token.0).collect::<Vec<_>>();
    sequence_token_counts.insert(0, tokens.len());
    sequence_token_ids.insert(0, token_ids.clone());
    Ok(token_ids)
}

// Cache keys describe evaluated positions, including verified media content.
// Text substitution stops reuse at the first changed token; an unchanged audio
// chunk is reusable only in full, never from a partially matched embedding.
// Gemma 4 UA projects independent 640-sample frames. Identity is the padded
// PCM frame, not its WAV container, transport packet, or position in a file.
fn audio_frame_cell(samples: &[f32]) -> MultimodalPrefixCell {
    let mut hash = Sha256::new();
    hash.update(b"gemma4ua-pcm-frame-v1");
    for index in 0..INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES {
        hash.update(samples.get(index).copied().unwrap_or(0.0).to_le_bytes());
    }
    MultimodalPrefixCell::AudioFrame {
        digest: hash.finalize().into(),
    }
}

type AudioFrameSources = HashMap<String, Vec<f32>>;

fn audio_frame_sources(model: &LlamaModel, bitmaps: &[MtmdBitmap]) -> AudioFrameSources {
    if !model
        .meta_val_str("general.architecture")
        .is_ok_and(|value| value == "gemma4")
    {
        return HashMap::new();
    }
    bitmaps
        .iter()
        .filter(|bitmap| bitmap.is_audio())
        .filter_map(|bitmap| {
            let id = bitmap.id()?;
            let samples = bitmap
                .data()
                .chunks_exact(4)
                .map(|bytes| f32::from_ne_bytes(bytes.try_into().expect("four byte sample")))
                .collect();
            Some((id, samples))
        })
        .collect()
}

fn saved_prefix_cells(state: &SequenceStateBlob) -> Vec<MultimodalPrefixCell> {
    if state.cells.is_empty() {
        state
            .token_ids
            .iter()
            .copied()
            .map(MultimodalPrefixCell::Text)
            .collect()
    } else {
        state.cells.clone()
    }
}

fn leading_cell_tokens(cells: &[MultimodalPrefixCell]) -> Vec<i32> {
    cells
        .iter()
        .map_while(|cell| match cell {
            MultimodalPrefixCell::Text(token) => Some(*token),
            _ => None,
        })
        .collect()
}

fn multimodal_prefix_cells(
    chunks: &MtmdInputChunks,
    audio_sources: &AudioFrameSources,
) -> NativeResult<Vec<MultimodalPrefixCell>> {
    let mut cells = Vec::with_capacity(chunks.total_tokens());
    let mut media_parts = HashMap::<String, usize>::new();
    for index in 0..chunks.len() {
        let chunk = chunks
            .get(index)
            .ok_or_else(|| native_decode_error("missing prompt chunk", index))?;
        if let Some(tokens) = chunk.text_tokens() {
            cells.extend(
                tokens
                    .iter()
                    .map(|token| MultimodalPrefixCell::Text(token.0)),
            );
        } else {
            // Image position encodings need their own cache contract. Retain
            // the proven prefix before them, never invent linear positions.
            if chunk.chunk_type() != MtmdInputChunkType::Audio {
                break;
            }
            let Some(id) = chunk.id().filter(|id| !id.is_empty()) else {
                break;
            };
            let part = media_parts.entry(id.clone()).or_default();
            if let Some(samples) = audio_sources.get(&id)
                && chunk.n_tokens()
                    == samples
                        .len()
                        .div_ceil(INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES)
            {
                cells.extend(
                    samples
                        .chunks(INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES)
                        .map(audio_frame_cell),
                );
                *part += 1;
                continue;
            }
            let digest = Sha256::digest(id.as_bytes()).into();
            cells.extend(
                (0..chunk.n_tokens()).map(|offset| MultimodalPrefixCell::Media {
                    digest,
                    chunk: *part,
                    offset,
                }),
            );
            *part += 1;
        }
    }
    Ok(cells)
}

fn common_multimodal_prefix(
    cached: &[MultimodalPrefixCell],
    prompt: &[MultimodalPrefixCell],
    final_logits: bool,
) -> usize {
    let limit = prompt.len().saturating_sub(usize::from(final_logits));
    let mut matched = cached
        .iter()
        .zip(prompt)
        .take(limit)
        .take_while(|(a, b)| a == b)
        .count();
    // If a media chunk changes length, its common cells are not an authorized
    // partial projection. Crop back to its beginning.
    if let Some(MultimodalPrefixCell::Media { offset, .. }) = prompt.get(matched) {
        matched = matched.saturating_sub(*offset);
    }
    matched
}

#[allow(clippy::too_many_arguments)]
fn prefill_multimodal_cached(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    multimodal: &MtmdContext,
    fingerprint: &ModelFingerprint,
    request: &GenerationRequest,
    chunks: &MtmdInputChunks,
    audio_sources: &AudioFrameSources,
    resident: &mut Option<ResidentAudioTextPrefix>,
    cache_supported: bool,
    cancelled: impl Fn() -> bool,
    final_logits: bool,
) -> NativeResult<(i32, Option<SequenceRestoreKind>, usize)> {
    let cells = multimodal_prefix_cells(chunks, audio_sources)?;
    let leading_text = cells
        .iter()
        .take_while(|cell| matches!(cell, MultimodalPrefixCell::Text(_)))
        .filter_map(|cell| {
            if let MultimodalPrefixCell::Text(token) = cell {
                Some(*token)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();
    let mut resident_tokens = if cache_supported {
        resident.as_ref().map_or(0, |prefix| {
            common_multimodal_prefix(&prefix.cells, &cells, final_logits)
        })
    } else {
        0
    };
    let mut retained_source = resident.as_ref().and_then(|prefix| {
        (prefix.source_cell_count > 0 && resident_tokens > 0).then(|| {
            (
                prefix.source_request_id.clone(),
                prefix.source_cell_count.min(resident_tokens),
            )
        })
    });
    let supplied_tokens = request.cached_prefix.as_ref().map_or(0, |state| {
        common_multimodal_prefix(&saved_prefix_cells(state), &cells, final_logits)
    });
    let supplied = request
        .cached_prefix
        .as_ref()
        .filter(|_| supplied_tokens > resident_tokens);
    if let Some(state) = supplied {
        validate_saved_sequence(state, 0, model.n_vocab(), fingerprint)?;
    }
    if cancelled() {
        return Err(NativeError::new(
            NativeErrorCode::Cancelled,
            "cancelled before media prefill",
        ));
    }
    let (mut position, kind, reused) = if let Some(state) = supplied {
        // Import allocates the full saved sequence before cropping it. Keeping
        // an obsolete resident lane alongside it can exhaust the unified KV
        // pool even though either prompt fits alone.
        resident.take();
        clear_audio_working_sequences(context, fingerprint.max_sequences, None)?;
        let kind = restore_saved_prefix(
            model,
            context,
            fingerprint,
            state,
            0,
            supplied_tokens,
            &cancelled,
        )?;
        (supplied_tokens, Some(kind), supplied_tokens)
    } else {
        clear_audio_working_sequences(
            context,
            fingerprint.max_sequences,
            resident.as_ref().map(|p| p.sequence_id),
        )?;
        if let Some(prefix) = resident.as_mut() {
            // Only the shared prefix remains useful. Release the divergent
            // tail before allocating any new prompt cells, and keep metadata
            // accurate if the following prefill is cancelled.
            let trimmed = context
                .clear_kv_cache_seq(
                    Some(prefix.sequence_id as u32),
                    Some(resident_tokens as u32),
                    None,
                )
                .map_err(|e| native_decode_error("failed to trim media prefix", e))?;
            if trimmed && resident_tokens > 0 {
                prefix.cells.truncate(resident_tokens);
                prefix.token_ids.truncate(resident_tokens);
                prefix.source_cell_count = prefix.source_cell_count.min(resident_tokens);
                if prefix.source_cell_count == 0 {
                    prefix.source_request_id = None;
                }
            } else {
                // Architectures without partial removal cannot promise a
                // rewindable prefix. Drop that lane and evaluate from zero.
                context
                    .clear_kv_cache_seq(Some(prefix.sequence_id as u32), None, None)
                    .map_err(|e| native_decode_error("failed to release media prefix", e))?;
                resident.take();
                resident_tokens = 0;
                retained_source = None;
            }
        }
        if resident_tokens > 0 {
            context
                .copy_kv_cache_seq(
                    RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE,
                    0,
                    Some(0),
                    Some(resident_tokens as u32),
                )
                .map_err(|e| native_decode_error("failed to reuse media prefix", e))?;
        }
        (resident_tokens, None, resident_tokens)
    };
    let mut chunk_start = 0;
    for index in 0..chunks.len() {
        if cancelled() {
            return Err(NativeError::new(
                NativeErrorCode::Cancelled,
                "cancelled during media prefill",
            ));
        }
        let chunk = chunks
            .get(index)
            .ok_or_else(|| native_decode_error("missing prompt chunk", index))?;
        let end = chunk_start + chunk.n_tokens();
        if end <= position {
            chunk_start = end;
            continue;
        }
        if end.saturating_add(request.sampling.max_tokens as usize) > context.n_ctx() as usize {
            return Err(NativeError::new(
                NativeErrorCode::PromptTooLarge,
                "media prompt and completion exceed the native context",
            ));
        }
        if let Some(tokens) = chunk.text_tokens() {
            let offset = position.saturating_sub(chunk_start);
            decode_tokens_chunked_cancellable(
                context,
                &tokens[offset..],
                0,
                position as i32,
                final_logits && index + 1 == chunks.len(),
                &cancelled,
            )?;
            position = end;
        } else {
            if position != chunk_start {
                let samples = chunk
                    .id()
                    .and_then(|id| audio_sources.get(&id))
                    .filter(|_| {
                        matches!(
                            cells.get(position),
                            Some(MultimodalPrefixCell::AudioFrame { .. })
                        )
                    })
                    .ok_or_else(|| {
                        NativeError::new(
                            NativeErrorCode::CacheIncompatible,
                            "cached prefix splits an indivisible media chunk",
                        )
                    })?;
                let offset = (position - chunk_start) * INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES;
                let tail = MtmdBitmap::from_audio_data(&samples[offset..]).map_err(|e| {
                    native_decode_error("failed to construct uncached audio frames", e)
                })?;
                let tail_chunks = multimodal
                    .tokenize(
                        MtmdInputText {
                            text: mtmd_default_marker().to_string(),
                            add_special: false,
                            parse_special: true,
                        },
                        &[&tail],
                    )
                    .map_err(|e| {
                        native_decode_error("failed to tokenize uncached audio frames", e)
                    })?;
                for tail_index in 0..tail_chunks.len() {
                    let tail_chunk = tail_chunks
                        .get(tail_index)
                        .ok_or_else(|| native_decode_error("missing audio tail", tail_index))?;
                    if tail_chunk.chunk_type() == MtmdInputChunkType::Audio {
                        position = tail_chunk
                            .eval(
                                multimodal,
                                context,
                                position as i32,
                                0,
                                context.n_batch() as i32,
                                final_logits && index + 1 == chunks.len(),
                            )
                            .map_err(|e| {
                                native_decode_error("failed to evaluate uncached audio frames", e)
                            })?
                            .max(0) as usize;
                    }
                }
                if position != end {
                    return Err(NativeError::new(
                        NativeErrorCode::CacheIncompatible,
                        "audio frame accounting changed",
                    ));
                }
                chunk_start = end;
                continue;
            }
            position = chunk
                .eval(
                    multimodal,
                    context,
                    position as i32,
                    0,
                    context.n_batch() as i32,
                    final_logits && index + 1 == chunks.len(),
                )
                .map_err(|e| native_decode_error("failed to evaluate media chunk", e))?
                .max(0) as usize;
        }
        chunk_start = position;
    }
    if cache_supported && !cells.is_empty() {
        // Promote only after successful evaluation; a cancelled prefill never
        // makes metadata describe cells that were not actually decoded.
        resident.take();
        context
            .clear_kv_cache_seq(Some(RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32), None, None)
            .map_err(|e| native_decode_error("failed to clear media prefix", e))?;
        context
            .copy_kv_cache_seq(
                0,
                RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE,
                Some(0),
                Some(cells.len() as u32),
            )
            .map_err(|e| native_decode_error("failed to retain media prefix", e))?;
        *resident = Some(ResidentAudioTextPrefix {
            source_request_id: None,
            source_cell_count: 0,
            sequence_id: RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE,
            token_ids: leading_text,
            cells,
        });
        if let Some((source_request_id, count)) = retained_source
            && let Some(prefix) = resident.as_mut()
        {
            prefix.source_request_id = source_request_id;
            prefix.source_cell_count = count;
        }
    }
    Ok((position as i32, kind, reused))
}

#[derive(Debug, Clone, PartialEq)]
struct ResidentAudioCheckpoint {
    sequence_id: i32,
    resume_key: String,
    request_identity: IncrementalAudioRequestIdentity,
    next_position: i32,
    prompt_tokens: usize,
    projected_samples: usize,
    cells: Vec<MultimodalPrefixCell>,
}

/// Verified text/audio prompt state retained inside the live Gemma worker for
/// the next microphone turn. Keeping this sequence resident avoids exporting and then
/// importing hundreds of megabytes of hybrid recurrent state merely to reuse
/// a persona/history prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ResidentAudioTextPrefix {
    source_request_id: Option<String>,
    source_cell_count: usize,
    sequence_id: i32,
    token_ids: Vec<i32>,
    cells: Vec<MultimodalPrefixCell>,
}

impl ResidentAudioTextPrefix {
    fn reusable_tokens(&self, rendered_prefix: &[i32]) -> usize {
        // Leave at least one token for ordinary evaluation. This matches the
        // text-generation resident cache and prevents a fully cached prompt
        // from reaching decode without logits for its terminal token.
        let limit = rendered_prefix.len().saturating_sub(1);
        self.token_ids
            .iter()
            .zip(rendered_prefix)
            .take(limit)
            .take_while(|(cached, rendered)| cached == rendered)
            .count()
    }
}

const RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE: i32 = 3;

fn invalidate_resident_audio_text_prefix(
    context: &mut LlamaContext<'_>,
    prefix: &mut Option<ResidentAudioTextPrefix>,
) {
    if let Some(prefix) = prefix.take() {
        let _ = context.clear_kv_cache_seq(Some(prefix.sequence_id as u32), None, None);
    }
}

fn clear_audio_working_sequences(
    context: &mut LlamaContext<'_>,
    max_sequences: u32,
    retained_sequence: Option<i32>,
) -> NativeResult<()> {
    for sequence in 0..max_sequences {
        let sequence = i32::try_from(sequence).map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "resident sequence identifier exceeded the native sequence API",
            )
        })?;
        if retained_sequence == Some(sequence) {
            continue;
        }
        context
            .clear_kv_cache_seq(Some(sequence as u32), None, None)
            .map_err(|error| {
                native_decode_error("failed to clear an audio work sequence", error)
            })?;
    }
    Ok(())
}

fn retain_multimodal_prefix(
    context: &mut LlamaContext<'_>,
    source: i32,
    cells: Vec<MultimodalPrefixCell>,
    resident: &mut Option<ResidentAudioTextPrefix>,
) -> NativeResult<()> {
    if cells.is_empty() || source == RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE {
        return Ok(());
    }
    resident.take();
    context
        .clear_kv_cache_seq(Some(RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32), None, None)
        .map_err(|e| native_decode_error("failed to release prior conversation prefix", e))?;
    context
        .copy_kv_cache_seq(
            source,
            RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE,
            Some(0),
            Some(cells.len() as u32),
        )
        .map_err(|e| native_decode_error("failed to retain completed conversation", e))?;
    *resident = Some(ResidentAudioTextPrefix {
        source_request_id: None,
        source_cell_count: 0,
        sequence_id: RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE,
        token_ids: leading_cell_tokens(&cells),
        cells,
    });
    Ok(())
}

fn retain_incremental_audio_text_prefix(
    context: &mut LlamaContext<'_>,
    source_sequence_id: i32,
    token_ids: &[i32],
    prefix: &mut Option<ResidentAudioTextPrefix>,
) -> NativeResult<()> {
    let destination = RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE;
    if source_sequence_id == destination || token_ids.is_empty() {
        invalidate_resident_audio_text_prefix(context, prefix);
        return Ok(());
    }
    // From this point the old destination is being mutated. Revoke its local
    // reuse authority before touching native state so a failed clear or copy
    // cannot leave a stale token description attached to uncertain KV cells.
    prefix.take();
    context
        .clear_kv_cache_seq(Some(destination as u32), None, None)
        .map_err(|error| native_decode_error("failed to clear the resident audio prefix", error))?;
    let end = u32::try_from(token_ids.len()).map_err(|_| {
        NativeError::new(
            NativeErrorCode::PromptTooLarge,
            "incremental audio prefix exceeded the native sequence API",
        )
    })?;
    context
        .copy_kv_cache_seq(source_sequence_id, destination, Some(0), Some(end))
        .map_err(|error| {
            native_decode_error("failed to retain the resident audio prefix", error)
        })?;
    *prefix = Some(ResidentAudioTextPrefix {
        source_request_id: None,
        source_cell_count: 0,
        sequence_id: destination,
        token_ids: token_ids.to_vec(),
        cells: token_ids
            .iter()
            .copied()
            .map(MultimodalPrefixCell::Text)
            .collect(),
    });
    Ok(())
}

fn invalidate_resident_audio_checkpoint(
    context: &mut LlamaContext<'_>,
    checkpoint: &mut Option<ResidentAudioCheckpoint>,
) {
    if let Some(checkpoint) = checkpoint.take() {
        let _ = context.clear_kv_cache_seq(Some(checkpoint.sequence_id as u32), None, None);
    }
}

/// A retry is an in-process equality decision, not a cryptographic identity.
/// Keep one shared request snapshot; checkpoint updates clone only its Arc.
#[derive(Debug, Clone)]
struct IncrementalAudioRequestIdentity(Arc<GenerationRequest>);

impl IncrementalAudioRequestIdentity {
    fn matches(&self, request: &GenerationRequest) -> bool {
        let original = self.0.as_ref();
        original.model_id == request.model_id
            && original.input == request.input
            && original.sampling == request.sampling
            && original.media == request.media
            && match (&original.cached_prefix, &request.cached_prefix) {
                (None, None) => true,
                (Some(a), Some(b)) => {
                    Arc::ptr_eq(&a.bytes, &b.bytes)
                        && a.sequence_id == b.sequence_id
                        && a.token_count == b.token_count
                        && a.token_ids == b.token_ids
                        && a.cells == b.cells
                }
                _ => false,
            }
    }
}

impl PartialEq for IncrementalAudioRequestIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.matches(&other.0)
    }
}

fn incremental_audio_request_identity(
    request: &GenerationRequest,
) -> IncrementalAudioRequestIdentity {
    IncrementalAudioRequestIdentity(Arc::new(request.clone()))
}

struct AudioCheckpointContents<'a> {
    resume_key: &'a str,
    request_identity: &'a IncrementalAudioRequestIdentity,
    next_position: i32,
    prompt_tokens: usize,
    projected_samples: usize,
    cells: &'a [MultimodalPrefixCell],
}

fn fork_resident_audio_checkpoint(
    context: &mut LlamaContext<'_>,
    source_sequence_id: i32,
    contents: AudioCheckpointContents<'_>,
) -> NativeResult<ResidentAudioCheckpoint> {
    let AudioCheckpointContents {
        resume_key,
        request_identity,
        next_position,
        prompt_tokens,
        projected_samples,
        cells,
    } = contents;
    let destination_sequence_id = alternate_checkpoint_sequence(source_sequence_id)?;
    let copy_end = u32::try_from(next_position).map_err(|_| {
        NativeError::new(
            NativeErrorCode::Internal,
            "incremental audio checkpoint position exceeded the native sequence API",
        )
    })?;
    context
        .clear_kv_cache_seq(Some(destination_sequence_id as u32), None, None)
        .map_err(|error| {
            native_decode_error("failed to clear the prior audio checkpoint", error)
        })?;
    context
        .copy_kv_cache_seq(
            source_sequence_id,
            destination_sequence_id,
            Some(0),
            Some(copy_end),
        )
        .map_err(|error| native_decode_error("failed to fork the audio KV checkpoint", error))?;
    Ok(ResidentAudioCheckpoint {
        sequence_id: destination_sequence_id,
        resume_key: resume_key.to_owned(),
        request_identity: request_identity.clone(),
        next_position,
        prompt_tokens,
        projected_samples,
        cells: cells.to_vec(),
    })
}

#[expect(
    clippy::too_many_arguments,
    reason = "checkpoint captures the exact audio sequence state"
)]
fn capture_resident_audio_checkpoint(
    context: &mut LlamaContext<'_>,
    fingerprint: &ModelFingerprint,
    source_sequence_id: i32,
    resume_key: &str,
    request_identity: &IncrementalAudioRequestIdentity,
    next_position: i32,
    prompt_tokens: usize,
    projected_samples: usize,
    cells: &[MultimodalPrefixCell],
) -> NativeResult<ResidentAudioCheckpoint> {
    if fingerprint.max_sequences >= 2 {
        return fork_resident_audio_checkpoint(
            context,
            source_sequence_id,
            AudioCheckpointContents {
                resume_key,
                request_identity,
                next_position,
                prompt_tokens,
                projected_samples,
                cells,
            },
        );
    }
    Ok(ResidentAudioCheckpoint {
        sequence_id: source_sequence_id,
        resume_key: resume_key.to_owned(),
        request_identity: request_identity.clone(),
        next_position,
        prompt_tokens,
        projected_samples,
        cells: cells.to_vec(),
    })
}

fn publish_cancelled_audio_checkpoint(
    context: &mut LlamaContext<'_>,
    active_sequence_id: i32,
    checkpoint: ResidentAudioCheckpoint,
    resident_audio_checkpoint: &mut Option<ResidentAudioCheckpoint>,
) -> NativeResult<()> {
    if checkpoint.sequence_id == active_sequence_id {
        let crop_start = u32::try_from(checkpoint.next_position).map_err(|_| {
            NativeError::new(
                NativeErrorCode::Internal,
                "incremental audio checkpoint position exceeded the native sequence API",
            )
        })?;
        context
            .clear_kv_cache_seq(Some(active_sequence_id as u32), Some(crop_start), None)
            .map_err(|error| {
                native_decode_error("failed to roll back speculative audio decode", error)
            })?;
    } else {
        let _ = context.clear_kv_cache_seq(Some(active_sequence_id as u32), None, None);
    }
    *resident_audio_checkpoint = Some(checkpoint);
    Ok(())
}

fn alternate_checkpoint_sequence(source_sequence_id: i32) -> NativeResult<i32> {
    match source_sequence_id {
        0 => Ok(1),
        1 => Ok(0),
        _ => Err(NativeError::new(
            NativeErrorCode::Internal,
            "incremental audio checkpoint source was outside the two-sequence pool",
        )),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "incremental audio shares one resident worker state"
)]
fn generate_incremental_audio(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    multimodal: Option<&MtmdContext>,
    fingerprint: &ModelFingerprint,
    request: &GenerationRequest,
    resume_key: Option<&str>,
    audio: &IncrementalAudioBuffer,
    resume_tx: &Sender<NativeResult<IncrementalAudioResume>>,
    resident_audio_checkpoint: &mut Option<ResidentAudioCheckpoint>,
    resident_audio_text_prefix: &mut Option<ResidentAudioTextPrefix>,
    audio_checkpoint_supported: bool,
    supervision: SingleSequenceSupervision<'_>,
    tracking: SequenceTracking<'_>,
) -> NativeResult<GenerationOutput> {
    let Some(multimodal) = multimodal else {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "incremental audio generation requires a loaded mmproj GGUF",
        ));
    };
    if !media_kinds_for_context(multimodal).contains(&MediaKind::Audio) {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedParameter,
            "the loaded multimodal projector does not accept audio",
        ));
    }
    let started = Instant::now();
    let marker = mtmd_default_marker();
    let marker_media = MediaInput {
        id: "live-microphone".to_string(),
        kind: MediaKind::Audio,
        mime: "audio/pcm;rate=16000;channels=1".to_string(),
        sha256: String::new(),
        bytes: Vec::new(),
    };
    let mut all_media = request.media.clone();
    all_media.push(marker_media);
    let rendered = render_multimodal_case_prompt(model, &all_media, &request.input)?;
    let Some((prefix, suffix)) = rendered.text.rsplit_once(marker) else {
        return Err(NativeError::new(
            NativeErrorCode::Internal,
            "incremental audio prompt did not contain its reserved media marker",
        ));
    };
    emit_generation_state(
        supervision.event_tx,
        request,
        0,
        GenerationState::Prefilling,
    );
    let supported_media_kinds = media_kinds_for_context(multimodal);
    let historical_bitmaps = request
        .media
        .iter()
        .map(|media| media_bitmap(multimodal, &supported_media_kinds, media))
        .collect::<NativeResult<Vec<_>>>()?;
    let bitmap_refs = historical_bitmaps.iter().collect::<Vec<_>>();
    let no_bitmaps: Vec<&MtmdBitmap> = Vec::new();
    let prefix_started_us = audio.elapsed_us();
    let prefix_started = Instant::now();
    let prefix_chunks = multimodal
        .tokenize(
            MtmdInputText {
                text: prefix.to_string(),
                add_special: rendered.add_special,
                parse_special: true,
            },
            &bitmap_refs,
        )
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to tokenize incremental audio prefix: {error}"),
            )
        })?;
    let audio_sources = audio_frame_sources(model, &historical_bitmaps);
    let mut prefix_token_ids = Vec::with_capacity(prefix_chunks.total_tokens());
    // Text before the first historical recording is still an exact reusable
    // prefix. The projector's later chunks do not invalidate those cells.
    // Stop at the first media boundary; never describe media KV as text KV.
    for index in 0..prefix_chunks.len() {
        let chunk = prefix_chunks.get(index).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::Internal,
                "incremental audio prefix chunk disappeared during validation",
            )
        })?;
        let Some(tokens) = chunk.text_tokens() else {
            break;
        };
        prefix_token_ids.extend(tokens.iter().map(|token| token.0));
    }
    if request.media.is_empty() && prefix_token_ids.len() != prefix_chunks.total_tokens() {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "incremental audio prefix token accounting changed during validation",
        ));
    }
    // Validation and selection below are read-only. Mutate resident KV state
    // only after the selected prefix is proven to match this audio turn.
    let binding_started = Instant::now();
    let checkpoint_available = resident_audio_checkpoint.is_some();
    let resume_key_matched = resident_audio_checkpoint
        .as_ref()
        .is_some_and(|checkpoint| resume_key == Some(checkpoint.resume_key.as_str()));
    let request_matched = resident_audio_checkpoint
        .as_ref()
        .is_some_and(|checkpoint| checkpoint.request_identity.matches(request));
    let request_identity = if request_matched {
        resident_audio_checkpoint
            .as_ref()
            .expect("matched checkpoint")
            .request_identity
            .clone()
    } else {
        incremental_audio_request_identity(request)
    };
    let binding_us = binding_started
        .elapsed()
        .as_micros()
        .min(u128::from(u64::MAX)) as u64;
    let audio_checkpoint_matches =
        audio_checkpoint_supported && resume_key_matched && request_matched;
    let resident_text_prefix_supported = audio_checkpoint_supported
        && fingerprint.max_sequences > RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE as u32;
    let mut resident_prefix_tokens = if !audio_checkpoint_matches && resident_text_prefix_supported
    {
        resident_audio_text_prefix
            .as_ref()
            .map_or(0, |prefix| prefix.reusable_tokens(&prefix_token_ids))
    } else {
        0
    };
    // The runtime's saved prefix may predate the resident text prefix. Use
    // whichever covers more of this exact rendered prompt; importing a shorter
    // saved state would discard useful KV already in the worker.
    let cached_prefix = request.cached_prefix.as_ref();
    let prior_audio = resident_audio_checkpoint.take();
    tracking.token_counts.clear();
    tracking.token_ids.clear();
    let matched_audio = prior_audio.filter(|_| audio_checkpoint_matches);
    if !resident_text_prefix_supported {
        invalidate_resident_audio_text_prefix(context, resident_audio_text_prefix);
    }
    let restore_started = Instant::now();
    let (
        active_sequence_id,
        mut next_position,
        restored_prefix_kind,
        mut prompt_tokens,
        mut projected_full_samples,
    ) = if let Some(checkpoint) = matched_audio.as_ref() {
        tracking.token_counts.insert(
            checkpoint.sequence_id,
            checkpoint.next_position.max(0) as usize,
        );
        tracking
            .token_ids
            .insert(checkpoint.sequence_id, Vec::new());
        (
            checkpoint.sequence_id,
            checkpoint.next_position,
            None,
            checkpoint.prompt_tokens,
            checkpoint.projected_samples,
        )
    } else {
        let (position, kind, reused) = prefill_multimodal_cached(
            model,
            context,
            multimodal,
            fingerprint,
            request,
            &prefix_chunks,
            &audio_sources,
            resident_audio_text_prefix,
            resident_text_prefix_supported,
            || supervision.cancellation.load(Ordering::Acquire),
            false,
        )?;
        resident_prefix_tokens = reused;
        (0, position, kind, prefix_chunks.total_tokens(), 0)
    };
    let mut evaluated_cells = if let Some(checkpoint) = matched_audio.as_ref() {
        checkpoint.cells.clone()
    } else {
        multimodal_prefix_cells(&prefix_chunks, &audio_sources)?
    };
    let mut cells_complete = evaluated_cells.len() == next_position.max(0) as usize
        && model
            .meta_val_str("general.architecture")
            .is_ok_and(|value| value == "gemma4");
    let resume = IncrementalAudioResume {
        reused: matched_audio.is_some(),
        sample_offset: projected_full_samples,
        resident_max_sequences: fingerprint.max_sequences,
        checkpoint_supported: audio_checkpoint_supported,
        checkpoint_available,
        resume_key_matched,
        request_matched,
        binding_us,
        restore_us: restore_started
            .elapsed()
            .as_micros()
            .min(u128::from(u64::MAX)) as u64,
    };
    let _ = resume_tx.send(Ok(resume));
    audio.record_prefix(
        prefix_started_us,
        prefix_started.elapsed(),
        prefix_chunks.total_tokens(),
        if restored_prefix_kind == Some(SequenceRestoreKind::TokenReplay) {
            0
        } else {
            resident_prefix_tokens
        },
    );
    let mut audio_block = Vec::with_capacity(INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES);
    let mut admitted_audio = projected_full_samples != 0;
    let mut deferred_audio_end: Vec<MtmdInputChunk> = Vec::new();
    let mut next_checkpoint = None;
    loop {
        if supervision.cancellation.load(Ordering::Acquire) {
            audio.record_cancellation_observed();
            if audio_checkpoint_supported && let Some(resume_key) = resume_key {
                let checkpoint = match next_checkpoint.take() {
                    Some(checkpoint) => checkpoint,
                    None => capture_resident_audio_checkpoint(
                        context,
                        fingerprint,
                        active_sequence_id,
                        resume_key,
                        &request_identity,
                        next_position,
                        prompt_tokens,
                        projected_full_samples,
                        &evaluated_cells,
                    )?,
                };
                publish_cancelled_audio_checkpoint(
                    context,
                    active_sequence_id,
                    checkpoint,
                    resident_audio_checkpoint,
                )?;
                return Err(NativeError::new(
                    NativeErrorCode::Cancelled,
                    "incremental audio generation was cancelled",
                ));
            }
            let _ = context.clear_kv_cache_seq(Some(active_sequence_id as u32), None, None);
            return Err(NativeError::new(
                NativeErrorCode::Cancelled,
                "incremental audio generation was cancelled",
            ));
        }
        let read = match audio.read_into(&mut audio_block, supervision.cancellation) {
            Ok(read) => read,
            Err(error) => {
                if error.code == NativeErrorCode::Cancelled
                    && audio_checkpoint_supported
                    && let Some(resume_key) = resume_key
                {
                    let checkpoint = match next_checkpoint.take() {
                        Some(checkpoint) => checkpoint,
                        None => capture_resident_audio_checkpoint(
                            context,
                            fingerprint,
                            active_sequence_id,
                            resume_key,
                            &request_identity,
                            next_position,
                            prompt_tokens,
                            projected_full_samples,
                            &evaluated_cells,
                        )?,
                    };
                    publish_cancelled_audio_checkpoint(
                        context,
                        active_sequence_id,
                        checkpoint,
                        resident_audio_checkpoint,
                    )?;
                    return Err(error);
                }
                let _ = context.clear_kv_cache_seq(Some(active_sequence_id as u32), None, None);
                return Err(error);
            }
        };
        match read {
            true => {
                audio.record_first_read();
                let projector_started_us = audio.elapsed_us();
                let projector_started = Instant::now();
                let tail = audio_block.len() < INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES;
                if tail
                    && next_checkpoint.is_none()
                    && audio_checkpoint_supported
                    && let Some(resume_key) = resume_key
                {
                    next_checkpoint = Some(capture_resident_audio_checkpoint(
                        context,
                        fingerprint,
                        active_sequence_id,
                        resume_key,
                        &request_identity,
                        next_position,
                        prompt_tokens,
                        projected_full_samples,
                        &evaluated_cells,
                    )?);
                }
                let bitmap = MtmdBitmap::from_audio_data(&audio_block).map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::InvalidConfig,
                        format!("failed to construct incremental audio bitmap: {error}"),
                    )
                })?;
                let audio_chunks = multimodal
                    .tokenize(
                        MtmdInputText {
                            text: marker.to_string(),
                            add_special: false,
                            parse_special: true,
                        },
                        &[&bitmap],
                    )
                    .map_err(|error| {
                        NativeError::new(
                            NativeErrorCode::ModelInvalid,
                            format!("failed to tokenize incremental audio block: {error}"),
                        )
                    })?;
                let chunk_types = (0..audio_chunks.len())
                    .filter_map(|index| audio_chunks.get(index).map(|chunk| chunk.chunk_type()))
                    .collect::<Vec<_>>();
                let Some(first_audio) = chunk_types
                    .iter()
                    .position(|kind| *kind == MtmdInputChunkType::Audio)
                else {
                    return Err(NativeError::new(
                        NativeErrorCode::ModelInvalid,
                        "incremental audio tokenization produced no audio chunk",
                    ));
                };
                let last_audio = chunk_types
                    .iter()
                    .rposition(|kind| *kind == MtmdInputChunkType::Audio)
                    .unwrap_or(first_audio);
                if chunk_types.contains(&MtmdInputChunkType::Image) {
                    return Err(NativeError::new(
                        NativeErrorCode::ModelInvalid,
                        "incremental audio tokenization produced an image chunk",
                    ));
                }
                let first_block = !admitted_audio;
                for index in 0..audio_chunks.len() {
                    let chunk = audio_chunks.get(index).ok_or_else(|| {
                        NativeError::new(
                            NativeErrorCode::Internal,
                            "incremental audio chunk disappeared during evaluation",
                        )
                    })?;
                    let evaluate = chunk.chunk_type() == MtmdInputChunkType::Audio
                        || (first_block
                            && chunk.chunk_type() == MtmdInputChunkType::Text
                            && index < first_audio);
                    if deferred_audio_end.is_empty()
                        && chunk.chunk_type() == MtmdInputChunkType::Text
                        && index > last_audio
                    {
                        deferred_audio_end.push(chunk.copy().map_err(|error| {
                            NativeError::new(
                                NativeErrorCode::Internal,
                                format!("failed to retain incremental audio boundary: {error}"),
                            )
                        })?);
                    }
                    if !evaluate {
                        continue;
                    }
                    let chunk_tokens = chunk.n_tokens();
                    if prompt_tokens
                        .saturating_add(chunk_tokens)
                        .saturating_add(request.sampling.max_tokens as usize)
                        > context.n_ctx() as usize
                    {
                        return Err(NativeError::new(
                            NativeErrorCode::PromptTooLarge,
                            "incremental audio and completion exceed the native context",
                        ));
                    }
                    if chunk.chunk_type() == MtmdInputChunkType::Text {
                        // The upstream single-chunk helper reports a text
                        // chunk's relative token count rather than the new
                        // absolute n_past. Accepting that return value resets
                        // the following audio embedding to position one after
                        // `<|audio>`, while the prefix remains at (for example)
                        // position nine. Decode boundary tokens through the
                        // ordinary path so the one authoritative absolute
                        // position advances monotonically.
                        let tokens = chunk.text_tokens().ok_or_else(|| {
                            NativeError::new(
                                NativeErrorCode::ModelInvalid,
                                "incremental audio boundary was not text",
                            )
                        })?;
                        decode_tokens_chunked_cancellable(
                            context,
                            tokens,
                            active_sequence_id,
                            next_position,
                            false,
                            || supervision.cancellation.load(Ordering::Acquire),
                        )?;
                        next_position =
                            next_position
                                .saturating_add(i32::try_from(tokens.len()).map_err(|_| {
                                NativeError::new(
                                    NativeErrorCode::PromptTooLarge,
                                    "incremental audio boundary exceeded the native position range",
                                )
                            })?);
                    } else {
                        next_position = chunk
                            .eval(
                                multimodal,
                                context,
                                next_position,
                                active_sequence_id,
                                context.n_batch() as i32,
                                false,
                            )
                            .map_err(|error| {
                                NativeError::new(
                                    NativeErrorCode::DecodeFailed,
                                    format!(
                                        "failed to prefill incremental audio block at position {next_position} after {prompt_tokens} prompt tokens (chunk tokens: {chunk_tokens}, cached prefix tokens: {}): {error}",
                                        cached_prefix.map_or(0, |state| state.token_count),
                                    ),
                                )
                            })?;
                    }
                    if cells_complete {
                        if let Some(tokens) = chunk.text_tokens() {
                            evaluated_cells.extend(
                                tokens
                                    .iter()
                                    .map(|token| MultimodalPrefixCell::Text(token.0)),
                            );
                        } else if chunk_tokens == 1
                            && audio_block.len() <= INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES
                        {
                            evaluated_cells.push(audio_frame_cell(&audio_block));
                        } else {
                            cells_complete = false;
                        }
                    }
                    prompt_tokens = prompt_tokens.saturating_add(chunk_tokens);
                }
                admitted_audio = true;
                tracking
                    .token_counts
                    .insert(active_sequence_id, next_position.max(0) as usize);
                audio.record_projector(
                    projector_started_us,
                    projector_started.elapsed(),
                    audio_block.len(),
                    tail,
                );
                if !tail {
                    projected_full_samples =
                        projected_full_samples.saturating_add(audio_block.len());
                }
            }
            false => break,
        }
    }
    if !admitted_audio {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "incremental audio generation received no voiced PCM",
        ));
    }
    if next_checkpoint.is_none()
        && audio_checkpoint_supported
        && let Some(resume_key) = resume_key
    {
        next_checkpoint = Some(capture_resident_audio_checkpoint(
            context,
            fingerprint,
            active_sequence_id,
            resume_key,
            &request_identity,
            next_position,
            prompt_tokens,
            projected_full_samples,
            &evaluated_cells,
        )?);
    }
    if deferred_audio_end.is_empty() {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "incremental audio tokenization omitted its closing boundary",
        ));
    }
    for chunk in &deferred_audio_end {
        let tokens = chunk.text_tokens().ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                "incremental audio closing boundary was not text",
            )
        })?;
        let chunk_tokens = tokens.len();
        if prompt_tokens
            .saturating_add(chunk_tokens)
            .saturating_add(request.sampling.max_tokens as usize)
            > context.n_ctx() as usize
        {
            return Err(NativeError::new(
                NativeErrorCode::PromptTooLarge,
                "incremental audio and completion exceed the native context",
            ));
        }
        decode_tokens_chunked_cancellable(
            context,
            tokens,
            active_sequence_id,
            next_position,
            false,
            || supervision.cancellation.load(Ordering::Acquire),
        )?;
        next_position =
            next_position.saturating_add(i32::try_from(chunk_tokens).map_err(|_| {
                NativeError::new(
                    NativeErrorCode::PromptTooLarge,
                    "incremental audio closing boundary exceeded the native position range",
                )
            })?);
        if cells_complete {
            evaluated_cells.extend(
                tokens
                    .iter()
                    .map(|token| MultimodalPrefixCell::Text(token.0)),
            );
        }
        prompt_tokens = prompt_tokens.saturating_add(chunk_tokens);
    }
    audio.record_closing_boundary_finish();
    let suffix_chunks = multimodal
        .tokenize(
            MtmdInputText {
                text: suffix.to_string(),
                add_special: false,
                parse_special: true,
            },
            &no_bitmaps,
        )
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to tokenize incremental audio suffix: {error}"),
            )
        })?;
    let mut suffix_tokens = Vec::with_capacity(suffix_chunks.total_tokens());
    for index in 0..suffix_chunks.len() {
        let chunk = suffix_chunks.get(index).ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::Internal,
                "incremental audio suffix chunk disappeared during evaluation",
            )
        })?;
        let tokens = chunk.text_tokens().ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                "incremental audio suffix unexpectedly contained media",
            )
        })?;
        suffix_tokens.extend_from_slice(tokens);
    }
    audio.record_suffix_tokenize_finish();
    prompt_tokens = prompt_tokens.saturating_add(suffix_tokens.len());
    if prompt_tokens.saturating_add(request.sampling.max_tokens as usize) > context.n_ctx() as usize
    {
        return Err(NativeError::new(
            NativeErrorCode::PromptTooLarge,
            "incremental audio and completion exceed the native context",
        ));
    }
    decode_tokens_chunked_cancellable(
        context,
        &suffix_tokens,
        active_sequence_id,
        next_position,
        true,
        || supervision.cancellation.load(Ordering::Acquire),
    )?;
    next_position =
        next_position.saturating_add(i32::try_from(suffix_tokens.len()).map_err(|_| {
            NativeError::new(
                NativeErrorCode::PromptTooLarge,
                "incremental audio suffix exceeded the native position range",
            )
        })?);
    tracking
        .token_counts
        .insert(active_sequence_id, next_position.max(0) as usize);
    if cells_complete {
        evaluated_cells.extend(
            suffix_tokens
                .iter()
                .map(|token| MultimodalPrefixCell::Text(token.0)),
        );
    }
    audio.record_suffix_eval_finish();
    emit_generation_state(
        supervision.event_tx,
        request,
        1,
        GenerationState::Generating,
    );
    let completion = complete_multimodal_generation(
        model,
        context,
        request,
        supervision,
        SequenceTracking {
            token_counts: tracking.token_counts,
            token_ids: tracking.token_ids,
        },
        prompt_tokens,
        next_position,
        active_sequence_id,
        started,
        2,
        Some(audio),
    );
    let mut output = match completion {
        Ok(output) => output,
        Err(error) => {
            // An errored decode cannot be resumed safely because it may have
            // mutated the active sequence after the immutable audio fork. Leave no invisible
            // resident branch behind for a later request to consume.
            if let Some(checkpoint) = next_checkpoint.as_ref() {
                let _ = context.clear_kv_cache_seq(Some(checkpoint.sequence_id as u32), None, None);
            }
            let _ = context.clear_kv_cache_seq(Some(active_sequence_id as u32), None, None);
            *resident_audio_checkpoint = None;
            return Err(error);
        }
    };
    if output.state == GenerationState::Cancelled {
        audio.record_cancellation_observed();
        // Resumed speech deliberately cancels decode after the block-aligned
        // audio prefix was forked. Publish that exact fork only now, once the
        // cancelled request has stopped touching the shared context.
        if let Some(checkpoint) = next_checkpoint {
            publish_cancelled_audio_checkpoint(
                context,
                active_sequence_id,
                checkpoint,
                resident_audio_checkpoint,
            )?;
        } else {
            let _ = context.clear_kv_cache_seq(Some(active_sequence_id as u32), None, None);
            *resident_audio_checkpoint = None;
        }
    } else {
        if cells_complete && resident_text_prefix_supported {
            let decoded = tracking
                .token_counts
                .get(&active_sequence_id)
                .copied()
                .unwrap_or(0);
            let completed = decoded.saturating_sub(evaluated_cells.len());
            evaluated_cells.extend(
                output
                    .generated_token_ids
                    .iter()
                    .take(completed)
                    .copied()
                    .map(MultimodalPrefixCell::Text),
            );
            if evaluated_cells.len() == decoded {
                retain_multimodal_prefix(
                    context,
                    active_sequence_id,
                    evaluated_cells,
                    resident_audio_text_prefix,
                )?;
                if let Some(prefix) = resident_audio_text_prefix.as_mut() {
                    prefix.source_request_id = Some(request.request_id.clone());
                    prefix.source_cell_count = prefix.cells.len();
                }
            }
        }
        if let Some(checkpoint) = next_checkpoint.as_ref() {
            let _ = context.clear_kv_cache_seq(Some(checkpoint.sequence_id as u32), None, None);
        }
        let _ = context.clear_kv_cache_seq(Some(active_sequence_id as u32), None, None);
        *resident_audio_checkpoint = None;
    }
    if let Some(state) = cached_prefix.filter(|_| restored_prefix_kind.is_some()) {
        output.metrics.cache.supplied_prefix_tokens = state.token_count;
        match restored_prefix_kind {
            Some(SequenceRestoreKind::NativeState) => {
                output.metrics.cache.restored_prefix_tokens = resident_prefix_tokens;
                output.metrics.shared_prefix_tokens = resident_prefix_tokens;
            }
            Some(SequenceRestoreKind::TokenReplay) => {
                output.metrics.cache.replayed_prefix_tokens = resident_prefix_tokens;
            }
            None => {}
        }
    } else if resident_prefix_tokens > 0 {
        output.metrics.cache.resident_prefix_tokens = resident_prefix_tokens;
        output.metrics.shared_prefix_tokens = resident_prefix_tokens;
    }
    Ok(output)
}

#[cfg(test)]
fn validate_incremental_audio_prefix_tokens(
    state: &SequenceStateBlob,
    rendered_prefix: &[i32],
) -> NativeResult<()> {
    if state.token_count == 0
        || state.token_count != state.token_ids.len()
        || state.token_count > rendered_prefix.len()
        || state.token_ids.as_slice() != &rendered_prefix[..state.token_count]
    {
        return Err(NativeError::new(
            NativeErrorCode::CacheIncompatible,
            "saved KV prefix does not match the rendered incremental audio prefix",
        ));
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn generate_multimodal(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    multimodal: Option<&MtmdContext>,
    fingerprint: &ModelFingerprint,
    resident_prefix: &mut Option<ResidentAudioTextPrefix>,
    cache_supported: bool,
    request: &GenerationRequest,
    supervision: SingleSequenceSupervision<'_>,
    tracking: SequenceTracking<'_>,
) -> NativeResult<GenerationOutput> {
    let Some(multimodal) = multimodal else {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "multimodal generation requires a loaded mmproj GGUF",
        ));
    };
    tracking.token_counts.clear();
    tracking.token_ids.clear();
    let started = Instant::now();
    let prompt = render_multimodal_prompt(model, request)?;
    let supported_media_kinds = media_kinds_for_context(multimodal);
    let bitmaps = request
        .media
        .iter()
        .map(|media| media_bitmap(multimodal, &supported_media_kinds, media))
        .collect::<NativeResult<Vec<_>>>()?;
    let bitmap_refs = bitmaps.iter().collect::<Vec<_>>();
    let chunks = multimodal
        .tokenize(
            MtmdInputText {
                text: prompt.text,
                add_special: prompt.add_special,
                parse_special: true,
            },
            &bitmap_refs,
        )
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to tokenize multimodal prompt: {error}"),
            )
        })?;
    let prompt_tokens = chunks.total_tokens();
    if prompt_tokens.saturating_add(request.sampling.max_tokens as usize) > context.n_ctx() as usize
    {
        return Err(NativeError::new(
            NativeErrorCode::PromptTooLarge,
            "multimodal prompt and completion exceed the native context",
        ));
    }
    emit_generation_state(
        supervision.event_tx,
        request,
        0,
        GenerationState::Prefilling,
    );
    let audio_sources = audio_frame_sources(model, &bitmaps);
    let (next_position, restore_kind, reused) = prefill_multimodal_cached(
        model,
        context,
        multimodal,
        fingerprint,
        request,
        &chunks,
        &audio_sources,
        resident_prefix,
        cache_supported,
        || supervision.cancellation.load(Ordering::Acquire),
        true,
    )?;
    tracking
        .token_counts
        .insert(0, next_position.max(0) as usize);
    emit_generation_state(
        supervision.event_tx,
        request,
        1,
        GenerationState::Generating,
    );
    let mut output = complete_multimodal_generation(
        model,
        context,
        request,
        supervision,
        SequenceTracking {
            token_counts: tracking.token_counts,
            token_ids: tracking.token_ids,
        },
        prompt_tokens,
        next_position,
        0,
        started,
        2,
        None,
    )?;
    if output.state == GenerationState::Completed && cache_supported {
        let mut cells = multimodal_prefix_cells(&chunks, &audio_sources)?;
        if cells.len() == prompt_tokens {
            let decoded = tracking.token_counts.get(&0).copied().unwrap_or(0);
            cells.extend(
                output
                    .generated_token_ids
                    .iter()
                    .take(decoded.saturating_sub(prompt_tokens))
                    .copied()
                    .map(MultimodalPrefixCell::Text),
            );
            if cells.len() == decoded {
                retain_multimodal_prefix(context, 0, cells, resident_prefix)?;
                if let Some(prefix) = resident_prefix.as_mut() {
                    prefix.source_request_id = Some(request.request_id.clone());
                    prefix.source_cell_count = prefix.cells.len();
                }
            }
        }
    }
    output.metrics.cache.supplied_prefix_tokens = request
        .cached_prefix
        .as_ref()
        .map_or(0, |state| state.token_count);
    match restore_kind {
        Some(SequenceRestoreKind::NativeState) => {
            output.metrics.cache.restored_prefix_tokens = reused;
            output.metrics.shared_prefix_tokens = reused;
        }
        Some(SequenceRestoreKind::TokenReplay) => {
            output.metrics.cache.replayed_prefix_tokens = reused
        }
        None => {
            output.metrics.cache.resident_prefix_tokens = reused;
            output.metrics.shared_prefix_tokens = reused;
        }
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
fn complete_multimodal_generation(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    request: &GenerationRequest,
    supervision: SingleSequenceSupervision<'_>,
    tracking: SequenceTracking<'_>,
    prompt_tokens: usize,
    mut next_position: i32,
    sequence_id: i32,
    started: Instant,
    mut event_index: u64,
    audio: Option<&IncrementalAudioBuffer>,
) -> NativeResult<GenerationOutput> {
    if let Some(audio) = audio {
        audio.record_sampler_start();
    }
    let mut sampler = build_sampler(model, &request.sampling);
    if let Some(audio) = audio {
        audio.record_sampler_ready();
    }
    let mut decoder = UTF_8.new_decoder();
    let mut text = String::new();
    let mut generated_token_ids = Vec::with_capacity(request.sampling.max_tokens as usize);
    let mut generated = 0_usize;
    let mut first_token_ms = None;
    let mut forced_tokens = VecDeque::new();
    let finish_reason = loop {
        if supervision.cancellation.load(Ordering::Acquire) {
            let _ = context.clear_kv_cache_seq(Some(sequence_id as u32), None, None);
            break "cancelled".to_string();
        }
        if supervision.reasoning_force.load(Ordering::Acquire)
            && forced_tokens.is_empty()
            && let Some(end_marker) = active_reasoning_end_marker(&text)
        {
            let tokens = model
                .str_to_token(end_marker, AddBos::Never)
                .map_err(|error| {
                    NativeError::new(
                        NativeErrorCode::ModelInvalid,
                        format!("failed to tokenize the reasoning end marker: {error}"),
                    )
                })?;
            forced_tokens.extend(tokens);
            supervision.reasoning_force.store(false, Ordering::Release);
        }
        // `sample` samples and accepts. Only an externally forced token needs
        // an explicit accept here; accepting again corrupts stateful samplers.
        if first_token_ms.is_none()
            && let Some(audio) = audio
        {
            audio.record_sample_start();
        }
        let token = if let Some(token) = forced_tokens.pop_front() {
            sampler.accept(token);
            token
        } else {
            sampler.sample(context, -1)
        };
        if first_token_ms.is_none()
            && let Some(audio) = audio
        {
            audio.record_sample_finish();
        }
        if model.is_eog_token(token) {
            break "end_of_generation".to_string();
        }
        generated_token_ids.push(token.0);
        let bytes = generated_token_piece(model, token).map_err(|error| {
            NativeError::new(
                NativeErrorCode::DecodeFailed,
                format!("failed to decode generated token: {error}"),
            )
        })?;
        let piece = decode_generated_utf8_piece(&mut decoder, &bytes, false)?;
        if let Some(audio) = audio {
            audio.record_token_piece(!piece.is_empty());
        }
        if first_token_ms.is_none() {
            first_token_ms = Some(started.elapsed().as_millis());
        }
        append_generated_utf8_piece(&mut text, &piece)?;
        generated += 1;
        if !piece.is_empty() {
            try_emit_nonterminal(
                supervision.event_tx,
                GenerationEvent {
                    request_id: request.request_id.clone(),
                    branch_id: "assistant".to_string(),
                    sequence_id,
                    input_index: 0,
                    event_index,
                    event: GenerationEventKind::Delta { text: piece },
                },
            );
            if first_token_ms.is_some()
                && let Some(audio) = audio
            {
                audio.record_token_event();
            }
            event_index += 1;
        }
        if apply_stop_sequences(&mut text, &request.sampling.stop) {
            break "stop_sequence".to_string();
        }
        if generated >= request.sampling.max_tokens as usize {
            break "max_tokens".to_string();
        }
        let mut batch = LlamaBatch::new(1, 1);
        batch
            .add(token, next_position, &[sequence_id], true)
            .map_err(|error| {
                native_decode_error("failed to build multimodal decode batch", error)
            })?;
        if !yield_to_scheduled_compute(&request.request_id, supervision.cancellation) {
            let _ = context.clear_kv_cache_seq(Some(sequence_id as u32), None, None);
            break "cancelled".to_string();
        }
        if let Some(audio) = audio {
            audio.record_continuation_decode_start();
        }
        let decode_started = Instant::now();
        context
            .decode(&mut batch)
            .map_err(|error| native_decode_error("failed to continue multimodal decode", error))?;
        if let Some(audio) = audio {
            audio.record_continuation_decode_finish(decode_started.elapsed());
        }
        next_position += 1;
        tracking
            .token_counts
            .insert(sequence_id, next_position as usize);
    };
    let final_piece =
        finalize_generated_text(&mut decoder, &mut text, finish_reason == "stop_sequence")?;
    if !final_piece.is_empty() {
        try_emit_nonterminal(
            supervision.event_tx,
            GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: "assistant".to_string(),
                sequence_id,
                input_index: 0,
                event_index,
                event: GenerationEventKind::Delta { text: final_piece },
            },
        );
        event_index += 1;
    }
    let state = if finish_reason == "cancelled" {
        GenerationState::Cancelled
    } else {
        GenerationState::Completed
    };
    emit_generation_state(supervision.event_tx, request, event_index, state);
    let duration_ms = started.elapsed().as_millis();
    Ok(GenerationOutput {
        first_word_choice: None,
        request_id: request.request_id.clone(),
        branch_id: "assistant".to_string(),
        input_index: 0,
        model_id: request.model_id.clone(),
        text,
        generated_token_ids,
        token_observations: None,
        state,
        finish_reason,
        metrics: GenerationMetrics {
            prompt_tokens,
            completion_tokens: generated,
            shared_prefix_tokens: 0,
            duration_ms,
            first_token_ms,
            tokens_per_second: if duration_ms == 0 {
                0.0
            } else {
                generated as f64 / (duration_ms as f64 / 1000.0)
            },
            cache: GenerationCacheMetrics::default(),
        },
        real_engine_invoked: true,
        fake_fixture: false,
        transport: NativeTransport::InProcess,
    })
}

struct SequenceTracking<'a> {
    token_counts: &'a mut HashMap<i32, usize>,
    token_ids: &'a mut HashMap<i32, Vec<i32>>,
}

struct BatchSequenceState<'a> {
    first_word_choices: Option<FirstWordChoicePolicy>,
    fingerprint: &'a ModelFingerprint,
    tracking: SequenceTracking<'a>,
    resident: Option<(
        &'a ResidentTextPrefixBinding,
        &'a mut ResidentTextPrefixCache,
    )>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct ResidentTextPrefixBinding {
    worker_address: usize,
    fingerprint: ModelFingerprint,
}

impl ResidentTextPrefixBinding {
    fn new(fingerprint: &ModelFingerprint, worker_identity: &Arc<WorkerIdentity>) -> Self {
        Self {
            worker_address: Arc::as_ptr(worker_identity) as usize,
            fingerprint: fingerprint.clone(),
        }
    }
}

#[derive(Debug)]
struct ResidentTextPrefixCache {
    source_request_id: Option<String>,
    binding: ResidentTextPrefixBinding,
    token_ids: Vec<i32>,
}

impl ResidentTextPrefixCache {
    fn commit_restore(
        &mut self,
        binding: &ResidentTextPrefixBinding,
        sequence_id: i32,
        kind: Option<&SequenceRestoreKind>,
        count: Option<usize>,
        tokens: Option<&Vec<i32>>,
    ) {
        if sequence_id == 0 && kind == Some(&SequenceRestoreKind::NativeState) {
            self.commit(binding, count, tokens);
        }
    }
    fn new(binding: ResidentTextPrefixBinding) -> Self {
        Self {
            source_request_id: None,
            binding,
            token_ids: Vec::new(),
        }
    }

    fn reusable_tokens(
        &self,
        binding: &ResidentTextPrefixBinding,
        token_sets: &[Vec<LlamaToken>],
    ) -> usize {
        if &self.binding != binding || self.token_ids.is_empty() || token_sets.is_empty() {
            return 0;
        }
        let prompt_limit = token_sets
            .iter()
            .map(Vec::len)
            .min()
            .unwrap_or_default()
            .saturating_sub(1);
        self.token_ids
            .iter()
            .enumerate()
            .take(prompt_limit)
            .take_while(|(index, token)| {
                token_sets.iter().all(|tokens| tokens[*index].0 == **token)
            })
            .count()
    }

    fn invalidate(&mut self) {
        self.source_request_id = None;
        self.token_ids.clear();
    }

    fn commit(
        &mut self,
        binding: &ResidentTextPrefixBinding,
        token_count: Option<usize>,
        token_ids: Option<&Vec<i32>>,
    ) {
        let Some(token_ids) = token_ids else {
            self.invalidate();
            return;
        };
        if &self.binding != binding || token_count != Some(token_ids.len()) || token_ids.is_empty()
        {
            self.invalidate();
            return;
        }
        self.source_request_id = None;
        self.token_ids.clone_from(token_ids);
    }
}

fn implicit_text_cache_metrics(
    shared_prefix_tokens: usize,
    resident_prefix_tokens: usize,
) -> GenerationCacheMetrics {
    GenerationCacheMetrics {
        supplied_prefix_tokens: 0,
        restored_prefix_tokens: 0,
        replayed_prefix_tokens: 0,
        batch_shared_prefix_tokens: shared_prefix_tokens.saturating_sub(resident_prefix_tokens),
        resident_prefix_tokens,
    }
}

const fn permits_resident_text_reuse(
    has_exact_cell_budget: bool,
    has_caller_supplied_cache: bool,
) -> bool {
    !has_exact_cell_budget && !has_caller_supplied_cache
}

struct BatchSupervision<'a> {
    event_tx: &'a Sender<GenerationEvent>,
    retained_events: Option<&'a mut Vec<GenerationEvent>>,
    retain_token_piece_traces: bool,
    unrecorded_control_used: Option<&'a mut bool>,
    runtime_sample_trace: Option<&'a mut Vec<RuntimeSampleSelection>>,
    cancellations: &'a [Arc<AtomicBool>],
    reasoning_forces: &'a [Arc<AtomicBool>],
}

impl BatchSupervision<'_> {
    fn mark_unrecorded_control(&mut self) {
        if let Some(used) = self.unrecorded_control_used.as_deref_mut() {
            *used = true;
        }
    }

    fn record_runtime_sample(
        &mut self,
        case_index: usize,
        generated_index: usize,
        token_id: i32,
        terminal: bool,
    ) {
        if let Some(trace) = self.runtime_sample_trace.as_deref_mut() {
            trace.push(RuntimeSampleSelection {
                case_index,
                generated_index,
                token_id,
                terminal,
            });
        }
    }

    fn emit(&mut self, event: GenerationEvent) {
        if let Some(retained_events) = self.retained_events.as_deref_mut() {
            retained_events.push(event.clone());
        }
        if matches!(
            &event.event,
            GenerationEventKind::State { state } if is_terminal_state(*state)
        ) {
            try_emit_terminal(self.event_tx, event);
        } else {
            try_emit_nonterminal(self.event_tx, event);
        }
    }

    fn emit_state(
        &mut self,
        request: &SharedPrefixBatchRequest,
        branch: &BranchRequest,
        sequence_id: usize,
        event_index: u64,
        state: GenerationState,
    ) {
        self.emit(GenerationEvent {
            request_id: request.request_id.clone(),
            branch_id: branch.branch_id.clone(),
            sequence_id: sequence_id as i32,
            input_index: sequence_id,
            event_index,
            event: GenerationEventKind::State { state },
        });
    }
}

struct SingleSequenceSupervision<'a> {
    event_tx: &'a Sender<GenerationEvent>,
    cancellation: &'a Arc<AtomicBool>,
    reasoning_force: &'a Arc<AtomicBool>,
}

fn media_kinds_for_context(context: &MtmdContext) -> Vec<MediaKind> {
    media_kinds_from_support(context.support_vision(), context.support_audio())
}

fn media_kinds_from_support(support_vision: bool, support_audio: bool) -> Vec<MediaKind> {
    let mut media_kinds = Vec::with_capacity(2);
    if support_vision {
        media_kinds.push(MediaKind::Image);
    }
    if support_audio {
        media_kinds.push(MediaKind::Audio);
    }
    media_kinds
}

fn validate_declared_media_kind(
    media_id: &str,
    declared_kind: MediaKind,
    supported_media_kinds: &[MediaKind],
) -> NativeResult<()> {
    if supported_media_kinds.contains(&declared_kind) {
        return Ok(());
    }
    Err(NativeError::new(
        NativeErrorCode::UnsupportedMedia,
        format!(
            "media {media_id} declares {} input, which the loaded multimodal projector does not support",
            media_kind_name(declared_kind)
        ),
    ))
}

fn validate_decoded_media_kind(
    media_id: &str,
    declared_kind: MediaKind,
    decoded_is_audio: bool,
) -> NativeResult<()> {
    let decoded_kind = if decoded_is_audio {
        MediaKind::Audio
    } else {
        MediaKind::Image
    };
    if decoded_kind == declared_kind {
        return Ok(());
    }
    Err(NativeError::new(
        NativeErrorCode::UnsupportedMedia,
        format!(
            "media {media_id} declares {} input but decoded as {}",
            media_kind_name(declared_kind),
            media_kind_name(decoded_kind)
        ),
    ))
}

fn media_kind_name(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Image => "image",
        MediaKind::Audio => "audio",
    }
}

fn media_bitmap(
    context: &MtmdContext,
    supported_media_kinds: &[MediaKind],
    media: &MediaInput,
) -> NativeResult<MtmdBitmap> {
    validate_declared_media_kind(&media.id, media.kind, supported_media_kinds)?;
    let bitmap = MtmdBitmap::from_buffer(context, &media.bytes, false).map_err(|error| {
        NativeError::new(
            NativeErrorCode::ModelInvalid,
            format!("failed to decode media {}: {error}", media.id),
        )
    })?;
    validate_decoded_media_kind(&media.id, media.kind, bitmap.is_audio())?;
    bitmap
        .set_id(&format!("{:x}", Sha256::digest(&media.bytes)))
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::InvalidConfig,
                format!("invalid media identity {}: {error}", media.id),
            )
        })?;
    Ok(bitmap)
}

#[derive(Debug, PartialEq, Eq)]
struct RenderedMultimodalPrompt {
    text: String,
    add_special: bool,
}

fn measure_prompt_tokens(
    model: &LlamaModel,
    multimodal: Option<&MtmdContext>,
    input: GenerationInput,
    media: &[MediaInput],
) -> NativeResult<usize> {
    if media.is_empty() {
        return Ok(prepare_input(model, input)?
            .iter()
            .map(|prompt| prompt.token_ids.len())
            .sum());
    }
    let multimodal = multimodal.ok_or_else(|| {
        NativeError::new(
            NativeErrorCode::InvalidConfig,
            "measuring a media prompt requires a loaded projector",
        )
    })?;
    let rendered = render_multimodal_case_prompt(model, media, &input)?;
    let supported = media_kinds_for_context(multimodal);
    let bitmaps = media
        .iter()
        .map(|item| media_bitmap(multimodal, &supported, item))
        .collect::<NativeResult<Vec<_>>>()?;
    let bitmap_refs = bitmaps.iter().collect::<Vec<_>>();
    let chunks = multimodal
        .tokenize(
            MtmdInputText {
                text: rendered.text,
                add_special: rendered.add_special,
                parse_special: true,
            },
            &bitmap_refs,
        )
        .map_err(|error| native_decode_error("failed to measure media prompt", error))?;
    Ok(chunks.total_tokens())
}

fn render_multimodal_prompt(
    model: &LlamaModel,
    request: &GenerationRequest,
) -> NativeResult<RenderedMultimodalPrompt> {
    render_multimodal_case_prompt(model, &request.media, &request.input)
}

fn render_multimodal_case_prompt(
    model: &LlamaModel,
    media: &[MediaInput],
    input: &GenerationInput,
) -> NativeResult<RenderedMultimodalPrompt> {
    if let GenerationInput::Completion { prompts } = input {
        return render_raw_multimodal_prompt(prompts, media.len());
    }
    let GenerationInput::Chat { messages, template } = input else {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedPromptForm,
            "multimodal generation requires chat or one text completion prompt",
        ));
    };
    let mut messages = messages.clone();
    // Product-authored, source-bound placeholders keep recordings in the
    // turn which owns them. Unplaced media (including the live microphone)
    // goes at the current user boundary. Require one occurrence and native
    // payload order so textual markup cannot reorder opaque media inputs.
    let mut unplaced = Vec::new();
    let mut previous = None;
    let mut placements = Vec::new();
    for item in media {
        let placeholder = format!("[[native-media:{}]]", item.id);
        let occurrences = messages
            .iter()
            .enumerate()
            .flat_map(|(index, message)| {
                message
                    .content
                    .match_indices(&placeholder)
                    .map(move |(offset, _)| (index, offset))
            })
            .collect::<Vec<_>>();
        if occurrences.len() > 1 {
            return Err(NativeError::new(
                NativeErrorCode::UnsupportedPromptForm,
                "media placeholder must occur once",
            ));
        }
        if let Some(&(index, offset)) = occurrences.first() {
            if previous.is_some_and(|prior| prior > (index, offset)) || !unplaced.is_empty() {
                return Err(NativeError::new(
                    NativeErrorCode::UnsupportedPromptForm,
                    "media placeholders do not follow payload order",
                ));
            }
            previous = Some((index, offset));
            placements.push((index, placeholder));
        } else {
            unplaced.push(format!("{}\n{}", item.id, mtmd_default_marker()));
        }
    }
    // Validate every offset against the original strings; replacing a long
    // marker first must not make later markers appear to move backwards.
    for (index, placeholder) in placements {
        messages[index].content =
            messages[index]
                .content
                .replacen(&placeholder, mtmd_default_marker(), 1);
    }
    if !unplaced.is_empty() {
        let markers = unplaced.join("\n\n");
        if let Some(message) = messages
            .iter_mut()
            .rev()
            .find(|message| message.role == ChatRole::User)
        {
            message.content = format!("{}\n\n{markers}", message.content);
        } else {
            messages.push(ChatMessage {
                role: ChatRole::User,
                content: markers,
            });
        }
    }
    Ok(RenderedMultimodalPrompt {
        text: render_messages_prompt_with_template(model, messages, true, template)?,
        add_special: true,
    })
}

/// Raw media prefix contract: one marker per payload in request order, then
/// two newlines and the untouched text. No roles, instructions, or filenames.
fn render_raw_multimodal_prompt(
    prompts: &[CompletionPrompt],
    media_count: usize,
) -> NativeResult<RenderedMultimodalPrompt> {
    let [
        CompletionPrompt::Text {
            text,
            special_tokens,
        },
    ] = prompts
    else {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedPromptForm,
            "raw multimodal generation requires exactly one text prompt, not token IDs",
        ));
    };
    let marker = mtmd_default_marker();
    if text.contains(marker) {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "raw media prompt contains a reserved media marker; payload markers are supplied in request order",
        ));
    }
    let markers = std::iter::repeat_n(marker, media_count)
        .collect::<Vec<_>>()
        .join("\n");
    Ok(RenderedMultimodalPrompt {
        text: format!("{markers}\n\n{text}"),
        add_special: *special_tokens == SpecialTokenPolicy::AddBosParseSpecial,
    })
}

fn emit_generation_state(
    event_tx: &Sender<GenerationEvent>,
    request: &GenerationRequest,
    event_index: u64,
    state: GenerationState,
) {
    let event = GenerationEvent {
        request_id: request.request_id.clone(),
        branch_id: "assistant".to_string(),
        sequence_id: 0,
        input_index: 0,
        event_index,
        event: GenerationEventKind::State { state },
    };
    if is_terminal_state(state) {
        try_emit_terminal(event_tx, event);
    } else {
        try_emit_nonterminal(event_tx, event);
    }
}

struct ActiveBranch<'a> {
    first_word_choice: Option<FirstWordChoiceEvidence>,
    sequence_id: i32,
    request: &'a BranchRequest,
    sampler: LlamaSampler,
    decoder: encoding_rs::Decoder,
    decoder_finalized: bool,
    text: String,
    generated_token_ids: Vec<i32>,
    token_piece_trace: Option<TokenPieceTrace>,
    terminal_sampled_token_id: Option<i32>,
    generated: usize,
    next_position: i32,
    logit_index: i32,
    state: GenerationState,
    finish_reason: String,
    event_index: u64,
    first_token_ms: Option<u128>,
    forced_tokens: VecDeque<LlamaToken>,
}

fn active_reasoning_end_marker(text: &str) -> Option<&'static str> {
    [
        ("<think>", "</think>"),
        (
            "<<<reasoning_content_start>>>",
            "<<<reasoning_content_end>>>",
        ),
        ("[Start thinking]", "[End thinking]"),
    ]
    .into_iter()
    .find_map(|(start, end)| {
        let latest_start = text.rfind(start)?;
        let latest_end = text.rfind(end);
        (latest_end.is_none_or(|end_index| latest_start > end_index)).then_some(end)
    })
}

fn require_batch_capacity(rows: usize, native_batch_tokens: u32) -> NativeResult<()> {
    if rows > native_batch_tokens as usize {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            format!(
                "batch needs {rows} simultaneous logit rows; native n_batch is {native_batch_tokens}"
            ),
        ));
    }
    Ok(())
}

fn ignore_prefill_cancellation(result: NativeResult<()>) -> NativeResult<()> {
    match result {
        Err(error) if error.code == NativeErrorCode::Cancelled => Ok(()),
        result => result,
    }
}

fn for_each_prefill_chunk<T>(
    tokens: &[T],
    chunk_size: usize,
    cancelled: impl Fn() -> bool,
    mut decode: impl FnMut(usize, &[T]) -> NativeResult<()>,
) -> NativeResult<()> {
    let chunk_size = chunk_size.max(1);
    for (chunk_index, chunk) in tokens.chunks(chunk_size).enumerate() {
        if cancelled() {
            return Err(NativeError::new(
                NativeErrorCode::Cancelled,
                "generation cancelled during prompt prefill",
            ));
        }
        decode(chunk_index * chunk_size, chunk)?;
    }
    Ok(())
}

fn decode_tokens_chunked(
    context: &mut LlamaContext<'_>,
    tokens: &[LlamaToken],
    sequence_id: i32,
    start_position: i32,
    final_logits: bool,
) -> NativeResult<()> {
    decode_tokens_chunked_cancellable(
        context,
        tokens,
        sequence_id,
        start_position,
        final_logits,
        || false,
    )
}

fn decode_tokens_chunked_cancellable(
    context: &mut LlamaContext<'_>,
    tokens: &[LlamaToken],
    sequence_id: i32,
    start_position: i32,
    final_logits: bool,
    cancelled: impl Fn() -> bool,
) -> NativeResult<()> {
    let chunk_size = context.n_batch().max(1) as usize;
    for_each_prefill_chunk(tokens, chunk_size, cancelled, |chunk_start, chunk| {
        let mut batch = LlamaBatch::new(chunk.len(), 1);
        for (offset, token) in chunk.iter().enumerate() {
            let absolute_offset = chunk_start + offset;
            batch
                .add(
                    *token,
                    start_position + absolute_offset as i32,
                    &[sequence_id],
                    final_logits && absolute_offset + 1 == tokens.len(),
                )
                .map_err(|error| native_decode_error("failed to build prompt batch", error))?;
        }
        context
            .decode(&mut batch)
            .map_err(|error| native_decode_error("failed to decode prompt batch", error))
    })
}

fn render_branch_prompts(
    model: &LlamaModel,
    request: &SharedPrefixBatchRequest,
) -> NativeResult<Vec<String>> {
    request
        .branches
        .iter()
        .map(|branch| {
            let mut messages = if branch.messages.is_empty() {
                request.common_messages.clone()
            } else {
                branch.messages.clone()
            };
            if !branch.instruction.trim().is_empty() {
                messages.push(ChatMessage {
                    role: ChatRole::User,
                    content: format!(
                        "For this response, use this reasoning perspective:\n{}",
                        branch.instruction.trim()
                    ),
                });
            }
            apply_model_chat_template(model, messages, true, &request.chat_template)
        })
        .collect()
}

fn render_messages_prompt_with_template(
    model: &LlamaModel,
    messages: Vec<ChatMessage>,
    add_assistant: bool,
    choice: &ChatTemplateChoice,
) -> NativeResult<String> {
    apply_model_chat_template(model, messages, add_assistant, choice)
}

fn apply_model_chat_template(
    model: &LlamaModel,
    messages: Vec<ChatMessage>,
    add_assistant: bool,
    choice: &ChatTemplateChoice,
) -> NativeResult<String> {
    let template = match choice {
        ChatTemplateChoice::Gemma4NonThinking => {
            return render_gemma4_non_thinking(&messages, add_assistant);
        }
        ChatTemplateChoice::ModelDefault | ChatTemplateChoice::PreferNonThinking => {
            let template = model.chat_template(None).map_err(|error| {
                NativeError::new(
                    NativeErrorCode::ModelInvalid,
                    format!("model has no usable chat template: {error}"),
                )
            })?;
            if model
                .meta_val_str("general.architecture")
                .is_ok_and(|architecture| architecture == "gemma4")
            {
                // The pinned simple-template API does not execute Jinja and
                // cannot represent Gemma 4 using its older `gemma` renderer.
                // Google's embedded canonical template defaults thinking off.
                let source = template.to_str().unwrap_or_default();
                if !is_supported_gemma4_template(source) {
                    return Err(NativeError::new(
                        NativeErrorCode::ModelInvalid,
                        "Gemma 4 requires a supported canonical embedded chat template or an explicit template choice",
                    ));
                }
                return render_gemma4_non_thinking(&messages, add_assistant);
            }
            template
        }
        ChatTemplateChoice::Override(template) => {
            LlamaChatTemplate::new(template).map_err(|error| {
                NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    format!("invalid frozen chat template: {error}"),
                )
            })?
        }
    };
    let native_messages = native_chat_messages(messages)?;
    match model.apply_chat_template(&template, &native_messages, add_assistant) {
        Ok(rendered) => Ok(rendered),
        Err(primary_error) => {
            if matches!(choice, ChatTemplateChoice::Override(_)) {
                return Err(NativeError::new(
                    NativeErrorCode::ModelInvalid,
                    format!("failed to apply frozen chat template: {primary_error}"),
                ));
            }
            let embedded_template = template.to_str().unwrap_or_default();
            let architecture = model
                .meta_val_str("general.architecture")
                .unwrap_or_default();
            let Some(fallback_name) = fallback_chat_template_name(&architecture, embedded_template)
            else {
                return Err(NativeError::new(
                    NativeErrorCode::ModelInvalid,
                    format!("failed to apply model chat template: {primary_error}"),
                ));
            };
            let fallback = LlamaChatTemplate::new(fallback_name).map_err(|error| {
                NativeError::new(
                    NativeErrorCode::ModelInvalid,
                    format!(
                        "failed to construct `{fallback_name}` chat-template fallback: {error}"
                    ),
                )
            })?;
            model
                .apply_chat_template(&fallback, &native_messages, add_assistant)
                .map_err(|fallback_error| {
                    NativeError::new(
                        NativeErrorCode::ModelInvalid,
                        format!(
                            "failed to apply embedded chat template ({primary_error}) and model-compatible `{fallback_name}` fallback ({fallback_error})"
                        ),
                    )
                })
        }
    }
}

// Exact tokenizer.chat_template identity from the frozen Gemma 4 canonical
// fixture. Recognizing a few marker substrings is unsafe: a behaviorally
// different Jinja program can retain every marker while changing framing.
const GEMMA4_CANONICAL_TEMPLATE_SHA256: &str =
    "ae53464bf3be25802b3a5b37def7fd89667067d7577049b3b2d74c4d8de4c6d4";

fn is_supported_gemma4_template(source: &str) -> bool {
    format!("{:x}", Sha256::digest(source.as_bytes())) == GEMMA4_CANONICAL_TEMPLATE_SHA256
}

fn render_gemma4_non_thinking(
    messages: &[ChatMessage],
    add_assistant: bool,
) -> NativeResult<String> {
    let mut rendered = String::new();
    // Text-only projection of the official Gemma 4 canonical template embedded
    // in google/gemma-4-12B-it-qat-q4_0-gguf at 29d097773436b69ff9feafd636ab4cf873786537.
    // Tokenization adds BOS. Structured tool turns need metadata ChatMessage
    // does not carry, so they cannot be represented by this text boundary.
    for (index, message) in messages.iter().enumerate() {
        if message.content.contains('\0') {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                "chat message contains a NUL byte",
            ));
        }
        let role = match message.role {
            ChatRole::Assistant => "model",
            ChatRole::Tool => {
                return Err(NativeError::new(
                    NativeErrorCode::UnsupportedPromptForm,
                    "Gemma 4 tool turns require structured tool-call metadata",
                ));
            }
            _ => role_name(message.role),
        };
        if message.role != ChatRole::Assistant
            || index == 0
            || messages[index - 1].role != ChatRole::Assistant
        {
            rendered.push_str("<|turn>");
            rendered.push_str(role);
            rendered.push('\n');
        }
        if message.role == ChatRole::Assistant {
            // Canonical history excludes previous thought channels. This is
            // input rendering, not filtering or repairing generated output.
            let content = message
                .content
                .split("<channel|>")
                .map(|part| part.split_once("<|channel>").map_or(part, |(text, _)| text))
                .collect::<String>();
            rendered.push_str(content.trim());
        } else {
            rendered.push_str(message.content.trim());
        }
        if message.role != ChatRole::Assistant
            || messages
                .get(index + 1)
                .is_none_or(|next| next.role != ChatRole::Assistant)
        {
            rendered.push_str("<turn|>\n");
        }
    }
    if add_assistant {
        rendered.push_str("<|turn>model\n<|channel>thought\n<channel|>");
    }
    Ok(rendered)
}

fn fallback_chat_template_name<'a>(
    architecture: &str,
    embedded_template: &'a str,
) -> Option<&'a str> {
    if architecture == "gemma4" {
        None
    } else if matches!(architecture, "gemma" | "gemma2" | "gemma3")
        || embedded_template.contains("<start_of_turn>")
    {
        Some("gemma")
    } else {
        None
    }
}

fn tokenize_messages(
    model: &LlamaModel,
    messages: Vec<ChatMessage>,
    chat_template: &ChatTemplateChoice,
) -> NativeResult<TokenizedPrompt> {
    let rendered = render_messages_prompt_with_template(model, messages, true, chat_template)?;
    let tokens = model
        .str_to_token(&rendered, AddBos::Always)
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to tokenize rendered chat prompt: {error}"),
            )
        })?;
    Ok(TokenizedPrompt {
        rendered_sha256: format!("{:x}", Sha256::digest(rendered.as_bytes())),
        resident_text_prefix_tokens: 0,
        resident_media_prefix_tokens: 0,
        token_ids: tokens.into_iter().map(|token| token.0).collect(),
    })
}

fn native_chat_messages(messages: Vec<ChatMessage>) -> NativeResult<Vec<LlamaChatMessage>> {
    messages
        .into_iter()
        .map(|message| {
            LlamaChatMessage::new(role_name(message.role).to_string(), message.content).map_err(
                |error| {
                    NativeError::new(
                        NativeErrorCode::InvalidConfig,
                        format!("chat message contains invalid data: {error}"),
                    )
                },
            )
        })
        .collect()
}

fn role_name(role: ChatRole) -> &'static str {
    match role {
        ChatRole::System => "system",
        ChatRole::User => "user",
        ChatRole::Assistant => "assistant",
        ChatRole::Tool => "tool",
    }
}

fn build_sampler(model: &LlamaModel, config: &SamplingConfig) -> LlamaSampler {
    finish_sampling_chain(build_sampling_transforms(model, config), config)
}

fn finish_sampling_chain(mut samplers: Vec<LlamaSampler>, config: &SamplingConfig) -> LlamaSampler {
    samplers.push(if config.temperature <= 0.0 {
        LlamaSampler::greedy()
    } else {
        LlamaSampler::dist(config.seed)
    });
    LlamaSampler::chain_simple(samplers)
}

fn build_sampling_transforms(model: &LlamaModel, config: &SamplingConfig) -> Vec<LlamaSampler> {
    let mut samplers = Vec::new();
    for kind in &config.sampler_order {
        match kind {
            SamplerKind::Penalties
                if config.repeat_penalty != 1.0
                    || config.frequency_penalty != 0.0
                    || config.presence_penalty != 0.0 =>
            {
                samplers.push(LlamaSampler::penalties(
                    config.repeat_last_n,
                    config.repeat_penalty,
                    config.frequency_penalty,
                    config.presence_penalty,
                ));
            }
            SamplerKind::Dry if config.dry_multiplier > 0.0 => {
                samplers.push(LlamaSampler::dry(
                    model,
                    config.dry_multiplier,
                    config.dry_base,
                    config.dry_allowed_length,
                    config.dry_penalty_last_n,
                    ["\n", ":", "\"", "*"],
                ));
            }
            SamplerKind::TopK if config.top_k > 0 => {
                samplers.push(LlamaSampler::top_k(config.top_k));
            }
            SamplerKind::TypicalP if config.typical_p < 1.0 => {
                samplers.push(LlamaSampler::typical(config.typical_p, 1));
            }
            SamplerKind::TopP if config.top_p < 1.0 => {
                samplers.push(LlamaSampler::top_p(config.top_p, 1));
            }
            SamplerKind::MinP if config.min_p > 0.0 => {
                samplers.push(LlamaSampler::min_p(config.min_p, 1));
            }
            SamplerKind::Xtc if config.xtc_probability > 0.0 => {
                samplers.push(LlamaSampler::xtc(
                    config.xtc_probability,
                    config.xtc_threshold,
                    1,
                    config.seed,
                ));
            }
            SamplerKind::Temperature => {
                if config.dynamic_temperature_range > 0.0 {
                    samplers.push(LlamaSampler::temp_ext(
                        config.temperature,
                        config.dynamic_temperature_range,
                        config.dynamic_temperature_exponent,
                    ));
                } else if config.temperature > 0.0 {
                    samplers.push(LlamaSampler::temp(config.temperature));
                }
            }
            _ => {}
        }
    }
    samplers
}

fn longest_common_prefix(token_sets: &[Vec<LlamaToken>]) -> usize {
    let Some(first) = token_sets.first() else {
        return 0;
    };
    (0..first.len())
        .take_while(|index| {
            token_sets
                .iter()
                .skip(1)
                .all(|tokens| tokens.get(*index) == first.get(*index))
        })
        .count()
}

fn exact_budget_execution_values(
    budget: &ExactTokenBatchCellBudget,
    request: &SharedPrefixBatchRequest,
    token_sets: &[Vec<LlamaToken>],
    cached_states: &[Option<&SequenceStateBlob>],
    prefix_lengths: &mut [usize],
) -> NativeResult<(usize, usize)> {
    if budget.cases().len() != request.branches.len()
        || token_sets.len() != request.branches.len()
        || cached_states.len() != request.branches.len()
        || prefix_lengths.len() != request.branches.len()
    {
        return Err(generation_verification_error(
            "preflight exact-token cell budget lost batch cardinality",
        ));
    }
    let shared_uncached_prefix = usize::try_from(budget.shared_uncached_prefix_tokens())
        .map_err(|_| batch_cell_budget_error("shared prefix does not fit this host"))?;
    let required_cells = usize::try_from(budget.required_cells())
        .map_err(|_| batch_cell_budget_error("required cells do not fit this host"))?;

    let mut observed_cached_prefix_tokens = 0_u64;
    for (index, case_budget) in budget.cases().iter().enumerate() {
        let actual_cached_prefix = cached_states[index].map_or(0, |state| state.token_count);
        let actual_cached_prefix = u64::try_from(actual_cached_prefix)
            .map_err(|_| batch_cell_budget_error("cached prefix does not fit u64"))?;
        let expected_reused_prefix = if cached_states[index].is_some() {
            actual_cached_prefix
        } else {
            budget.shared_uncached_prefix_tokens()
        };
        let actual_prompt_tokens = u64::try_from(token_sets[index].len())
            .map_err(|_| batch_cell_budget_error("prompt length does not fit u64"))?;
        if case_budget.input_index() != index
            || case_budget.prompt_tokens() != actual_prompt_tokens
            || case_budget.cached_prefix_tokens() != actual_cached_prefix
            || case_budget.reused_prefix_tokens() != expected_reused_prefix
            || case_budget.maximum_sampled_tokens()
                != u64::from(request.branches[index].sampling.max_tokens)
        {
            return Err(generation_verification_error(
                "preflight exact-token cell budget disagrees with prepared execution",
            ));
        }
        observed_cached_prefix_tokens = observed_cached_prefix_tokens
            .checked_add(actual_cached_prefix)
            .ok_or_else(|| batch_cell_budget_error("cached-prefix cell count overflowed"))?;
        prefix_lengths[index] = usize::try_from(case_budget.reused_prefix_tokens())
            .map_err(|_| batch_cell_budget_error("reused prefix does not fit this host"))?;
    }
    if observed_cached_prefix_tokens != budget.cached_prefix_tokens() {
        return Err(generation_verification_error(
            "preflight exact-token cached-prefix total disagrees with execution",
        ));
    }
    Ok((shared_uncached_prefix, required_cells))
}

fn batch_cell_budget_error(message: impl Into<String>) -> NativeError {
    NativeError::new(NativeErrorCode::MemoryBudgetExceeded, message)
}

fn validate_config(config: &NativeModelConfig) -> NativeResult<()> {
    if !config.kv_unified && config.mmproj_path.is_some() {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedParameter,
            "independent KV streams support text generation without a multimodal projector",
        ));
    }
    if config.max_sequences == 0 || config.max_sequences > MAX_PARALLEL_SEQUENCES {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            format!("max_sequences must be between 1 and {MAX_PARALLEL_SEQUENCES}"),
        ));
    }
    if config.batch_tokens == 0 || config.context_tokens < 512 {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "batch_tokens must be positive and context_tokens must be at least 512",
        ));
    }
    if !config.model_path.is_file() {
        return Err(NativeError::new(
            NativeErrorCode::ModelMissing,
            format!("model file does not exist: {}", config.model_path.display()),
        ));
    }
    validate_expected_sha256(
        "expected_model_sha256",
        config.expected_model_sha256.as_deref(),
    )?;
    validate_expected_sha256(
        "expected_mmproj_sha256",
        config.expected_mmproj_sha256.as_deref(),
    )?;
    if config.expected_mmproj_sha256.is_some() && config.mmproj_path.is_none() {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "expected_mmproj_sha256 requires a multimodal projector path",
        ));
    }
    validate_gguf_header(&config.model_path)
}

fn validate_gguf_header(path: &Path) -> NativeResult<()> {
    let mut header = [0_u8; 4];
    File::open(path)
        .and_then(|mut file| file.read_exact(&mut header))
        .map_err(|error| {
            NativeError::new(
                NativeErrorCode::ModelInvalid,
                format!("failed to inspect local model header: {error}"),
            )
        })?;
    if &header != b"GGUF" {
        return Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "native model does not have a GGUF header",
        ));
    }
    Ok(())
}

fn validate_expected_sha256(field: &str, value: Option<&str>) -> NativeResult<()> {
    if let Some(value) = value
        && (value.len() != 64
            || !value
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)))
    {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            format!("{field} must be exactly 64 lowercase hexadecimal characters"),
        ));
    }
    Ok(())
}

fn validate_batch_request(
    request: &SharedPrefixBatchRequest,
    status: &ResidentModelStatus,
) -> NativeResult<()> {
    if request.model_id != status.model_id {
        return Err(NativeError::new(
            NativeErrorCode::ModelNotLoaded,
            format!("model {} is not resident", request.model_id),
        ));
    }
    if request.branches.is_empty() || request.branches.len() > status.max_sequences as usize {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            format!("generation requires 1 to {} branches", status.max_sequences),
        ));
    }
    if request.common_messages.is_empty()
        && request
            .branches
            .iter()
            .any(|branch| branch.messages.is_empty())
    {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "generation requires common messages or complete per-branch messages",
        ));
    }
    let mut ids = std::collections::HashSet::new();
    for branch in &request.branches {
        branch.sampling.validate()?;
        if branch.branch_id.trim().is_empty() || !ids.insert(branch.branch_id.as_str()) {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                "branch IDs must be non-empty and unique",
            ));
        }
        if branch.sampling.max_tokens == 0 {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                "max_tokens must be positive",
            ));
        }
    }
    Ok(())
}

fn validate_multimodal_input(input: &GenerationInput, media_count: usize) -> NativeResult<()> {
    match input {
        GenerationInput::Chat { messages, .. } if !messages.is_empty() => Ok(()),
        GenerationInput::Completion { prompts } => {
            render_raw_multimodal_prompt(prompts, media_count).map(|_| ())
        }
        _ => Err(NativeError::new(
            NativeErrorCode::UnsupportedPromptForm,
            "multimodal generation requires nonempty chat or one text completion prompt",
        )),
    }
}

fn validate_generation_request(
    request: &GenerationRequest,
    status: &ResidentModelStatus,
) -> NativeResult<()> {
    if request.model_id != status.model_id {
        return Err(NativeError::new(
            NativeErrorCode::ModelNotLoaded,
            format!("model {} is not resident", request.model_id),
        ));
    }
    validate_multimodal_input(&request.input, request.media.len())?;
    request.sampling.validate()?;
    if request.sampling.max_tokens == 0 {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "multimodal generation requires a positive token limit",
        ));
    }
    if request.media.is_empty() {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "multimodal generation requires at least one media item",
        ));
    }
    let supported_media_kinds = status
        .descriptor
        .as_ref()
        .map(|descriptor| descriptor.capabilities.media_kinds.as_slice())
        .unwrap_or_default();
    for media in &request.media {
        validate_declared_media_kind(&media.id, media.kind, supported_media_kinds)?;
    }
    Ok(())
}

fn validate_incremental_audio_request(
    request: &GenerationRequest,
    status: &ResidentModelStatus,
) -> NativeResult<()> {
    if request.model_id != status.model_id {
        return Err(NativeError::new(
            NativeErrorCode::ModelNotLoaded,
            format!("model {} is not resident", request.model_id),
        ));
    }
    if request
        .media
        .iter()
        .any(|media| media.kind != MediaKind::Audio)
    {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedMedia,
            "incremental audio history accepts only earlier audio recordings",
        ));
    }
    if !matches!(request.input, GenerationInput::Chat { .. }) {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedPromptForm,
            "incremental audio generation requires chat input",
        ));
    }
    request.sampling.validate()?;
    if request.sampling.max_tokens == 0 {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            "incremental audio generation requires a positive token limit",
        ));
    }
    let supports_audio = status.descriptor.as_ref().is_some_and(|descriptor| {
        descriptor
            .capabilities
            .media_kinds
            .contains(&MediaKind::Audio)
    });
    if !supports_audio {
        return Err(NativeError::new(
            NativeErrorCode::UnsupportedParameter,
            "the resident model does not declare native audio input",
        ));
    }
    Ok(())
}

fn validate_generation_batch_request(
    request: &GenerationBatchRequest,
    status: &ResidentModelStatus,
) -> NativeResult<()> {
    if request.first_word_choices.is_some() {
        if request.cases.len() > FIRST_WORD_CHOICE_MAX_CASES
            || request
                .cases
                .iter()
                .any(|case| case.sampling.seed == u32::MAX)
        {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                "distinct first-word batches require at most four cases and explicit deterministic seeds",
            ));
        }
        if request
            .cases
            .iter()
            .any(|case| case.cached_prefix.is_some())
        {
            return Err(NativeError::new(
                NativeErrorCode::UnsupportedParameter,
                "distinct first-word batches do not accept caller-supplied sequence state",
            ));
        }
    }
    if request.model_id != status.model_id {
        return Err(NativeError::new(
            NativeErrorCode::ModelNotLoaded,
            format!("model {} is not resident", request.model_id),
        ));
    }
    if request.cases.is_empty() || request.cases.len() > status.max_sequences as usize {
        return Err(NativeError::new(
            NativeErrorCode::InvalidConfig,
            format!(
                "batch generation requires 1 to {} cases",
                status.max_sequences
            ),
        ));
    }
    let mut case_ids = std::collections::HashSet::with_capacity(request.cases.len());
    for (index, case) in request.cases.iter().enumerate() {
        case.sampling.validate()?;
        if case.case_id.trim().is_empty() || !case_ids.insert(case.case_id.as_str()) {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                "generation case IDs must be non-empty and unique",
            ));
        }
        if case.sampling.max_tokens == 0 {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                format!("generation case {index} has a zero token limit"),
            ));
        }
        match &case.input {
            GenerationInput::Chat { messages, .. } if messages.is_empty() => {
                return Err(NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    format!("generation case {index} has no chat messages"),
                ));
            }
            GenerationInput::Completion { prompts } if prompts.len() != 1 => {
                return Err(NativeError::new(
                    NativeErrorCode::InvalidConfig,
                    format!("generation case {index} must contain exactly one completion prompt"),
                ));
            }
            GenerationInput::Completion { prompts } => {
                let empty = match &prompts[0] {
                    CompletionPrompt::Text { text, .. } => text.is_empty(),
                    CompletionPrompt::Tokens { token_ids } => token_ids.is_empty(),
                };
                if empty && request.media.is_empty() {
                    return Err(NativeError::new(
                        NativeErrorCode::InvalidConfig,
                        format!("generation case {index} has an empty completion prompt"),
                    ));
                }
            }
            GenerationInput::FillInMiddle { .. } => {
                return Err(NativeError::new(
                    NativeErrorCode::UnsupportedPromptForm,
                    format!(
                        "generation case {index} requested fill-in-middle without a verified model-specific token contract"
                    ),
                ));
            }
            GenerationInput::Chat { .. } => {}
        }
    }
    if !request.media.is_empty() {
        for case in &request.cases {
            validate_multimodal_input(&case.input, request.media.len())?;
        }
        let supported_media_kinds = status
            .descriptor
            .as_ref()
            .map(|descriptor| descriptor.capabilities.media_kinds.as_slice())
            .unwrap_or_default();
        for media in &request.media {
            validate_declared_media_kind(&media.id, media.kind, supported_media_kinds)?;
        }
    }
    Ok(())
}

fn exact_token_budget_for_submission(
    request: &GenerationBatchRequest,
    status: &ResidentModelStatus,
) -> NativeResult<Option<ExactTokenBatchCellBudget>> {
    if !request.media.is_empty() {
        return Ok(None);
    }
    let budget = match exact_token_batch_cell_budget(request) {
        Ok(budget) => budget,
        Err(ExactTokenBatchBudgetError::NonExactTokenCase { .. }) => return Ok(None),
        Err(ExactTokenBatchBudgetError::InvalidCachedPrefix { index }) => {
            return Err(NativeError::new(
                NativeErrorCode::CacheIncompatible,
                format!("generation case {index} has an invalid exact-token cached prefix"),
            ));
        }
        Err(
            error @ (ExactTokenBatchBudgetError::EmptyBatch
            | ExactTokenBatchBudgetError::EmptyPrompt { .. }
            | ExactTokenBatchBudgetError::NegativeTokenId { .. }
            | ExactTokenBatchBudgetError::ZeroCompletionBudget { .. }
            | ExactTokenBatchBudgetError::ArithmeticOverflow),
        ) => {
            return Err(NativeError::new(
                NativeErrorCode::InvalidConfig,
                error.to_string(),
            ));
        }
    };
    let context_tokens = status
        .fingerprint
        .as_ref()
        .map(|fingerprint| fingerprint.context_tokens)
        .ok_or_else(|| {
            NativeError::new(
                NativeErrorCode::ModelNotLoaded,
                "resident model has no exact context fingerprint",
            )
        })?;
    let stream_tokens = status
        .descriptor
        .as_ref()
        .map_or(context_tokens, |descriptor| descriptor.context_tokens);
    if budget.cases().iter().any(|case| {
        case.prompt_tokens()
            .saturating_add(case.maximum_resident_completion_tokens())
            > u64::from(stream_tokens)
    }) {
        return Err(NativeError::new(
            NativeErrorCode::PromptTooLarge,
            "exact-token case exceeds its resident sequence stream",
        ));
    }
    if !budget.fits(u64::from(context_tokens)) {
        return Err(NativeError::new(
            NativeErrorCode::PromptTooLarge,
            format!(
                "exact-token batch requires {} KV cells but the resident context has {context_tokens}",
                budget.required_cells()
            ),
        ));
    }
    Ok(Some(budget))
}

fn validate_embedding_batch_request(
    request: &EmbeddingBatchRequest,
    status: &ResidentModelStatus,
) -> NativeResult<()> {
    if status.state != ModelRuntimeState::Ready || status.fingerprint.is_none() {
        return Err(NativeError::new(
            NativeErrorCode::ModelNotLoaded,
            format!("model {} is not ready for embeddings", status.model_id),
        ));
    }
    if request.model_id() != status.model_id {
        return Err(NativeError::new(
            NativeErrorCode::ModelNotLoaded,
            format!("model {} is not resident", request.model_id()),
        ));
    }
    Ok(())
}

fn backend() -> NativeResult<&'static LlamaBackend> {
    match BACKEND.get_or_init(|| LlamaBackend::init().map_err(|error| error.to_string())) {
        Ok(backend) => Ok(backend),
        Err(message) => Err(NativeError::new(
            NativeErrorCode::Internal,
            format!("failed to initialize llama.cpp backend: {message}"),
        )),
    }
}

fn native_thread_count() -> i32 {
    std::thread::available_parallelism()
        .map(|parallelism| parallelism.get().min(16) as i32)
        .unwrap_or(4)
}

fn elapsed_micros(started: Instant) -> u64 {
    started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

fn fingerprint_model(
    config: &NativeModelConfig,
    model: &LlamaModel,
    artifacts: &ModelArtifactGuards,
    execution_backend: &str,
    context_tokens: u32,
    rope_config_sha256: String,
    kv_layout_sha256: String,
) -> NativeResult<ModelFingerprint> {
    artifacts.verify_loaded_identities()?;
    let model_sha256 = artifacts.model.expected_sha256.clone();
    let chat_template = model
        .chat_template(None)
        .ok()
        .and_then(|template| template.to_string().ok())
        .unwrap_or_default();
    let chat_template_sha256 = format!("{:x}", Sha256::digest(chat_template.as_bytes()));
    let multimodal_projector_sha256 = artifacts
        .projector
        .as_ref()
        .map(|projector| projector.expected_sha256.clone());
    // This binds the private compiler recipe, reviewed static dependency
    // artifacts, and selected backend. It deliberately does not claim to hash
    // a loaded process image or a pathname-resolved host executable.
    let build_id = native_build_id(execution_backend);
    Ok(ModelFingerprint {
        model_id: config.model_id.clone(),
        model_size: artifacts.model.initial_state.length(),
        model_sha256: model_sha256.clone(),
        // The tokenizer is embedded in GGUF. Using the complete GGUF hash is
        // conservative: any tokenizer or model tensor change invalidates state.
        tokenizer_sha256: model_sha256,
        chat_template_sha256,
        multimodal_projector_sha256,
        binding_version: LLAMA_CPP_BINDING_VERSION.to_string(),
        build_id,
        backend: execution_backend.to_string(),
        context_tokens,
        batch_tokens: config.batch_tokens,
        max_sequences: config.max_sequences,
        rope_config_sha256,
        kv_layout_sha256,
    })
}

fn native_build_id(execution_backend: &str) -> String {
    native_build_id_from_private_digest(LLAMA_NATIVE_BUILD_MANIFEST_SHA256, execution_backend)
}

fn native_build_id_from_private_digest(
    private_build_digest: &str,
    execution_backend: &str,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"llama-native-build-recipe-v3\0");
    hasher.update((private_build_digest.len() as u64).to_le_bytes());
    hasher.update(private_build_digest.as_bytes());
    hasher.update((execution_backend.len() as u64).to_le_bytes());
    hasher.update(execution_backend.as_bytes());
    format!("llama-native-build-v3-{:x}", hasher.finalize())
}

fn describe_model(
    config: &NativeModelConfig,
    model: &LlamaModel,
    fingerprint: &ModelFingerprint,
    media_kinds: Vec<MediaKind>,
    load_metrics: NativeModelLoadMetrics,
    model_file_identity: String,
    mmproj_file_identity: Option<String>,
) -> NativeModelDescriptor {
    let declared_name = model
        .meta_val_str("general.name")
        .ok()
        .filter(|name| !name.trim().is_empty());
    let base_model_name = model
        .meta_val_str("general.base_model.0.name")
        .ok()
        .filter(|name| !name.trim().is_empty());
    let display_name = inspected_display_name(
        declared_name.as_deref(),
        base_model_name.as_deref(),
        &config.model_id,
    );
    let architecture = model
        .meta_val_str("general.architecture")
        .unwrap_or_else(|_| "unknown".to_string());
    let chat_template_available = model
        .chat_template(None)
        .ok()
        .and_then(|template| template.to_string().ok())
        .is_some_and(|template| !template.trim().is_empty());
    let mut prompt_forms = vec![PromptForm::Completion];
    if chat_template_available {
        prompt_forms.insert(0, PromptForm::Chat);
    }
    let multimodal = !media_kinds.is_empty();
    let exact = inspected_capabilities(
        chat_template_available,
        fingerprint.max_sequences,
        &media_kinds,
    );
    NativeModelDescriptor {
        stable_model_id: format!("sha256:{}", fingerprint.model_sha256),
        model_id: config.model_id.clone(),
        display_name,
        architecture,
        parameter_count: model.n_params(),
        model_size: fingerprint.model_size,
        context_tokens: if config.kv_unified {
            fingerprint.context_tokens
        } else {
            fingerprint.context_tokens / fingerprint.max_sequences
        },
        max_sequences: fingerprint.max_sequences,
        backend: fingerprint.backend.clone(),
        load_metrics,
        model_file_identity,
        mmproj_file_identity,
        capabilities: ModelCapabilities {
            prompt_forms,
            chat_template_available,
            multimodal,
            media_kinds,
            streaming: true,
            cancellation: true,
            max_batch_inputs: fingerprint.max_sequences,
            sampling_parameters: vec![
                SamplingParameter::Seed,
                SamplingParameter::Temperature,
                SamplingParameter::DynamicTemperature,
                SamplingParameter::TopK,
                SamplingParameter::TopP,
                SamplingParameter::MinP,
                SamplingParameter::TypicalP,
                SamplingParameter::Xtc,
                SamplingParameter::RepeatPenalty,
                SamplingParameter::FrequencyPenalty,
                SamplingParameter::PresencePenalty,
                SamplingParameter::Dry,
                SamplingParameter::SamplerOrder,
                SamplingParameter::MaxTokens,
                SamplingParameter::Stop,
            ],
            exact,
        },
    }
}

fn inspected_display_name(
    declared_name: Option<&str>,
    base_model_name: Option<&str>,
    configured_model_id: &str,
) -> String {
    let declared_name = declared_name.map(str::trim).filter(|name| !name.is_empty());
    let declared_is_placeholder = declared_name
        .is_some_and(|name| matches!(name.to_ascii_lowercase().as_str(), "hf" | "gguf" | "model"));
    if !declared_is_placeholder && let Some(name) = declared_name {
        return name.to_string();
    }
    base_model_name
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .or(declared_name)
        .unwrap_or(configured_model_id)
        .to_string()
}

fn inspected_capabilities(
    chat_template_available: bool,
    max_sequences: u32,
    media_kinds: &[MediaKind],
) -> ExactModelCapabilities {
    let structured_constraints = llama_native_types::StructuredConstraintCapabilities::new(
        CapabilityDeclarationStatus::Inspected,
        true,
        true,
        Some(llama_native_types::MAX_CONSTRAINT_ARTIFACT_BYTES),
    )
    .unwrap_or_else(|error| panic!("static structured capabilities are invalid: {error}"));
    let distribution_observations = llama_native_types::DistributionObservationCapabilities::new(
        CapabilityDeclarationStatus::Inspected,
        llama_native_types::ProbabilityStageSupport {
            raw_model: true,
            post_constraint: true,
            post_guidance: true,
            post_sampler: true,
        },
        llama_native_types::DistributionValueKindSupport {
            logits: true,
            probabilities: true,
            log_probabilities: true,
        },
        true,
        Some(llama_native_types::MAX_DISTRIBUTION_OBSERVATION_TOP_K),
    )
    .unwrap_or_else(|error| panic!("static observation capabilities are invalid: {error}"));
    let extended_sampling = llama_native_types::ExtendedSamplingCapabilities::new(
        CapabilityDeclarationStatus::Inspected,
        llama_native_types::ExtendedSamplerSupport {
            mirostat_v1: true,
            mirostat_v2: true,
            eta_cutoff: true,
            sparse_logit_bias: true,
            top_n_sigma: true,
        },
        u16::try_from(llama_native_types::MAX_SPARSE_LOGIT_BIAS_ENTRIES).ok(),
    )
    .unwrap_or_else(|error| panic!("static sampler capabilities are invalid: {error}"));
    ExactModelCapabilities {
        declaration: CapabilityDeclarationStatus::Inspected,
        prompts: PromptInputCapabilities {
            chat: chat_template_available,
            completion_text: true,
            completion_token_ids: true,
            fill_in_middle: None,
        },
        outputs: GenerationOutputCapabilities {
            generated_token_ids: true,
            token_observations: false,
            probability_stages: Vec::new(),
            log_probability_stages: Vec::new(),
        },
        batches: GenerationBatchCapabilities {
            max_cases: max_sequences,
            ordered_outputs: true,
            per_case_sampling: true,
            per_case_cancellation: true,
        },
        cache: CacheOperationCapabilities {
            sequence_snapshot: true,
            sequence_restore: true,
            per_case_restore: true,
            token_exact_shared_prefix: true,
        },
        evidence: NativeEvidenceCapabilities {
            embeddings: EmbeddingCapabilities::default(),
            structured_constraints,
            distribution_observations,
            extended_sampling,
        },
        media: media_kinds
            .iter()
            .copied()
            .map(|kind| MediaInputCapability {
                kind,
                projector: ProjectorRequirement::Required,
                accepted_mime_types: None,
                max_objects_per_request: None,
                max_bytes_per_object: None,
                max_total_bytes_per_request: None,
            })
            .collect(),
    }
}

fn context_fingerprints(params: &LlamaContextParams) -> (String, String) {
    let rope = format!(
        "scaling={:?};base={:08x};scale={:08x}",
        params.rope_scaling_type(),
        params.rope_freq_base().to_bits(),
        params.rope_freq_scale().to_bits(),
    );
    let kv = format!(
        "ctx={};batch={};ubatch={};seq={};type_k={:?};type_v={:?};flash={:?};swa_full={};unified={}",
        params.n_ctx().map_or(0, NonZeroU32::get),
        params.n_batch(),
        params.n_ubatch(),
        params.n_seq_max(),
        params.type_k(),
        params.type_v(),
        params.flash_attention_policy(),
        params.swa_full(),
        params.kv_unified(),
    );
    (
        format!("{:x}", Sha256::digest(rope.as_bytes())),
        format!("{:x}", Sha256::digest(kv.as_bytes())),
    )
}

fn emit_failed_case_events(event_tx: &Sender<GenerationEvent>, request: &GenerationBatchRequest) {
    for (index, case) in request.cases.iter().enumerate() {
        try_emit_terminal(
            event_tx,
            GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: case.case_id.clone(),
                sequence_id: index as i32,
                input_index: index,
                event_index: u64::MAX,
                event: GenerationEventKind::State {
                    state: GenerationState::Failed,
                },
            },
        );
    }
}

fn emit_cancelled_case_events(
    event_tx: &Sender<GenerationEvent>,
    request: &GenerationBatchRequest,
) {
    for (index, case) in request.cases.iter().enumerate() {
        try_emit_terminal(
            event_tx,
            GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: case.case_id.clone(),
                sequence_id: index as i32,
                input_index: index,
                event_index: u64::MAX,
                event: GenerationEventKind::State {
                    state: GenerationState::Cancelled,
                },
            },
        );
    }
}

fn emit_failed_branch_events(
    event_tx: &Sender<GenerationEvent>,
    request: &SharedPrefixBatchRequest,
) {
    for (index, branch) in request.branches.iter().enumerate() {
        try_emit_terminal(
            event_tx,
            GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: branch.branch_id.clone(),
                sequence_id: index as i32,
                input_index: index,
                event_index: u64::MAX,
                event: GenerationEventKind::State {
                    state: GenerationState::Failed,
                },
            },
        );
    }
}

fn emit_cancelled_branch_events(
    event_tx: &Sender<GenerationEvent>,
    request: &SharedPrefixBatchRequest,
) {
    for (index, branch) in request.branches.iter().enumerate() {
        try_emit_terminal(
            event_tx,
            GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: branch.branch_id.clone(),
                sequence_id: index as i32,
                input_index: index,
                event_index: u64::MAX,
                event: GenerationEventKind::State {
                    state: GenerationState::Cancelled,
                },
            },
        );
    }
}

const fn is_terminal_state(state: GenerationState) -> bool {
    matches!(
        state,
        GenerationState::Completed | GenerationState::Cancelled | GenerationState::Failed
    )
}

fn try_emit_nonterminal(event_tx: &Sender<GenerationEvent>, event: GenerationEvent) {
    let terminal_reserve = MAX_PARALLEL_SEQUENCES as usize;
    if event_tx.len() < EVENT_CAPACITY.saturating_sub(terminal_reserve) {
        let _ = event_tx.try_send(event);
    }
}

fn try_emit_terminal(event_tx: &Sender<GenerationEvent>, event: GenerationEvent) {
    // Non-terminal producers always preserve one slot for every possible
    // sequence, so one owner-thread producer can publish every case terminal
    // without turning this bounded stream into a generation deadlock.
    let _ = event_tx.try_send(event);
}

// A failed join and failed readiness are separate facts. Keep the panic intact
// for the owner to join, while invalidating stale Ready/active status on unwind.
fn supervise_worker(status: &RwLock<ResidentModelStatus>, run: impl FnOnce()) {
    struct FailureGuard<'a>(&'a RwLock<ResidentModelStatus>);
    impl Drop for FailureGuard<'_> {
        fn drop(&mut self) {
            if std::thread::panicking() {
                let mut status = self
                    .0
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                status.state = ModelRuntimeState::Failed;
                status.active_sequences = 0;
            }
        }
    }
    let _guard = FailureGuard(status);
    run();
}

fn set_status_state(
    status: &Arc<RwLock<ResidentModelStatus>>,
    state: ModelRuntimeState,
    active_sequences: usize,
) {
    if let Ok(mut status) = status.write() {
        status.state = state;
        status.active_sequences = active_sequences;
    }
}

fn native_decode_error(context: &str, error: impl std::fmt::Display) -> NativeError {
    NativeError::new(NativeErrorCode::DecodeFailed, format!("{context}: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generation_admission::{AdmissionClock, SPECULATIVE_PREEMPTION_LIMIT};
    use llama_cpp_2::token::data::LlamaTokenData;
    use llama_cpp_2::token::data_array::LlamaTokenDataArray;
    use llama_native_types::EmbeddingInput;
    use std::sync::{Barrier, Mutex, atomic::AtomicU64};

    #[test]
    fn realtime_compute_lease_yields_generation_without_losing_cancellation() {
        let lease = acquire_realtime_compute();
        let cancellation = Arc::new(AtomicBool::new(false));
        let worker_cancellation = Arc::clone(&cancellation);
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(0);
        let (finished_tx, finished_rx) = std::sync::mpsc::sync_channel(0);
        let worker = thread::spawn(move || {
            entered_tx
                .send(())
                .expect("worker announces token boundary");
            finished_tx
                .send(yield_to_scheduled_compute("", &worker_cancellation))
                .expect("worker reports released boundary");
        });

        entered_rx
            .recv()
            .expect("worker reaches the token boundary");
        assert!(
            finished_rx.recv_timeout(Duration::from_millis(20)).is_err(),
            "generation must not cross a leased compute boundary"
        );
        let metrics = lease.finish();
        assert!(
            finished_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("generation resumes after lease release")
        );
        worker.join().expect("boundary worker exits cleanly");
        assert!(metrics.generation_yields >= 1);
        assert!(metrics.generation_yield_us >= 15_000);

        let fair_lease = acquire_realtime_compute();
        let fair_cancellation = Arc::clone(&cancellation);
        let (fair_tx, fair_rx) = std::sync::mpsc::sync_channel(0);
        let fair_worker = thread::spawn(move || {
            fair_tx
                .send(yield_to_scheduled_compute("", &fair_cancellation))
                .expect("fair worker reports bounded priority expiry");
        });
        assert!(
            fair_rx
                .recv_timeout(Duration::from_millis(500))
                .expect("generation receives a bounded fair decode opportunity")
        );
        fair_worker.join().expect("fair worker exits cleanly");
        let fair_metrics = fair_lease.finish();
        assert!(fair_metrics.generation_yields >= 1);
        assert!(fair_metrics.generation_fair_passes >= 1);

        let cancelled_lease = acquire_realtime_compute();
        cancellation.store(true, Ordering::Release);
        assert!(!yield_to_scheduled_compute("", &cancellation));
        drop(cancelled_lease);

        cancellation.store(false, Ordering::Release);
        let semantic_lease = acquire_generation_backpressure("voice-request-a")
            .expect("bounded request acquires semantic backpressure");
        assert!(
            yield_to_scheduled_compute("voice-request-b", &cancellation),
            "an unrelated request must not inherit semantic backpressure"
        );
        let semantic_cancellation = Arc::clone(&cancellation);
        let (semantic_tx, semantic_rx) = std::sync::mpsc::sync_channel(0);
        let semantic_worker = thread::spawn(move || {
            semantic_tx
                .send(yield_to_scheduled_compute(
                    "voice-request-a",
                    &semantic_cancellation,
                ))
                .expect("semantic worker reports release");
        });
        assert!(semantic_rx.recv_timeout(Duration::from_millis(20)).is_err());
        let semantic_metrics = semantic_lease.finish();
        assert!(
            semantic_rx
                .recv_timeout(Duration::from_secs(1))
                .expect("exact request resumes after semantic lead is consumed")
        );
        semantic_worker
            .join()
            .expect("semantic worker exits cleanly");
        assert!(semantic_metrics.generation_yields >= 1);
        assert!(semantic_metrics.generation_yield_us >= 15_000);
    }

    #[test]
    fn pcm_ring_retains_consumed_audio_in_one_fixed_storage_allocation() {
        let mut ring = PcmRing::new(8);
        let storage = ring.data.as_ptr();
        assert!(ring.push(&[0.0, 1.0, 2.0, 3.0]));
        let mut output = Vec::with_capacity(8);
        ring.pop_into(2, &mut output);
        assert_eq!(output, [0.0, 1.0]);
        assert!(ring.push(&[4.0, 5.0, 6.0, 7.0]));
        assert_eq!(ring.data.as_ptr(), storage);
        ring.pop_into(8, &mut output);
        assert_eq!(output, [2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        assert!(ring.is_empty());
        assert_eq!(ring.retained(), [0.0, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 7.0]);
        assert_eq!(ring.remaining(), 0);
        assert!(!ring.push(&[8.0]));
    }

    #[test]
    fn incremental_audio_ring_preserves_order_and_drains_a_short_tail() {
        let ring = Arc::new(IncrementalAudioBuffer::new());
        let archive = IncrementalAudioMonitor {
            input: Arc::clone(&ring),
        };
        let first = (0..INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES + 320)
            .map(|sample| sample as f32 / 32768.0)
            .collect::<Vec<_>>();
        assert_eq!(ring.push(&first).expect("ring accepts PCM"), first.len());

        let cancelled = AtomicBool::new(false);
        let mut output = Vec::new();
        assert!(
            ring.read_into(&mut output, &cancelled)
                .expect("first read succeeds")
        );
        assert_eq!(output, first[..INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES]);

        assert!(ring.seal().expect("producer closes cleanly"));
        assert!(!ring.seal().expect("repeated seal is idempotent"));
        assert_eq!(
            ring.push(&[0.0])
                .expect_err("sealed producer refuses more PCM")
                .code,
            NativeErrorCode::WorkerStopped
        );
        assert!(
            ring.read_into(&mut output, &cancelled)
                .expect("short terminal tail is drained")
        );
        assert_eq!(output, first[INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES..]);
        assert!(
            !ring
                .read_into(&mut output, &cancelled)
                .expect("finished empty ring reaches EOF")
        );
        let stats = ring.stats();
        assert_eq!(stats.accepted_samples, first.len() as u64);
        assert_eq!(stats.consumed_samples, first.len() as u64);
        assert_eq!(stats.chunks, 2);
        assert_eq!(stats.high_water_samples, first.len());
        assert_eq!(stats.reader_notifications, 1);

        let wav = archive.wav_bytes().expect("deferred archive becomes a WAV");
        assert_eq!(&wav[..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(wav.len(), 44 + first.len() * 2);
        assert_eq!(i16::from_le_bytes([wav[44], wav[45]]), 0);
        assert_eq!(i16::from_le_bytes([wav[46], wav[47]]), 1);
        let decoded = wav[44..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect::<Vec<_>>();
        assert_eq!(decoded, first);
    }

    #[test]
    fn incremental_audio_ring_has_exact_bounded_backpressure() {
        let ring = IncrementalAudioBuffer::new();
        assert_eq!(
            ring.push(&vec![0.0; INCREMENTAL_AUDIO_RING_SAMPLES])
                .expect("exact ring capacity is accepted"),
            INCREMENTAL_AUDIO_RING_SAMPLES
        );
        assert_eq!(
            ring.push(&[0.0])
                .expect_err("one sample beyond capacity is refused")
                .code,
            NativeErrorCode::QueueFull
        );
    }

    #[test]
    fn drained_audio_can_exceed_thirty_seconds_without_losing_archive_or_backpressure() {
        let ring = IncrementalAudioBuffer::with_archive_capacity(16_000 * 45);
        let cancelled = AtomicBool::new(false);
        let mut output = Vec::new();
        for frame in 0..1125 {
            let expected = (frame as i16) as f32 / 32768.0;
            let samples = [expected; INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES];
            ring.push(&samples)
                .expect("consumer keeps up for 45 seconds");
            assert!(ring.read_into(&mut output, &cancelled).expect("frame read"));
            assert_eq!(output, samples);
        }
        assert_eq!(ring.stats().accepted_samples, 16_000 * 45);
        assert_eq!(
            ring.stats().high_water_samples,
            INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES
        );
        assert_eq!(
            ring.push(&[0.0])
                .expect_err("capacity bound must reject the next sample")
                .code,
            NativeErrorCode::PromptTooLarge
        );
        let wav = ring
            .wav_bytes()
            .expect("all consumed audio remains archival");
        assert_eq!(wav.len(), 44 + 16_000 * 45 * 2);
        for (frame, bytes) in wav[44..].chunks_exact(640 * 2).enumerate() {
            assert!(
                bytes
                    .chunks_exact(2)
                    .all(|sample| i16::from_le_bytes([sample[0], sample[1]]) == frame as i16)
            );
        }
        let blocked = IncrementalAudioBuffer::with_archive_capacity(16_000 * 45);
        blocked
            .push(&vec![0.0; INCREMENTAL_AUDIO_RING_SAMPLES])
            .expect("30 second backlog");
        assert_eq!(
            blocked
                .push(&[0.0])
                .expect_err("full backlog must reject the next sample")
                .code,
            NativeErrorCode::QueueFull
        );
        assert_eq!(
            blocked.stats().accepted_samples,
            INCREMENTAL_AUDIO_RING_SAMPLES as u64
        );
    }

    #[test]
    fn incremental_audio_input_accepts_more_than_four_seconds_without_dropping_samples() {
        let ring = Arc::new(IncrementalAudioBuffer::new());
        let samples = vec![0.25; 16_000 * 5];
        assert_eq!(
            ring.push(&samples).expect("five-second input"),
            samples.len()
        );
        assert_eq!(ring.stats().accepted_samples, samples.len() as u64);
        assert_eq!(
            IncrementalAudioMonitor { input: ring }
                .wav_bytes()
                .expect("retained audio")
                .len(),
            44 + samples.len() * 2
        );
    }

    #[test]
    fn incremental_audio_cache_requires_an_exact_nonempty_token_prefix() {
        let exact = SequenceStateBlob {
            storage_proof: None,
            cells: Vec::new(),
            sequence_id: 0,
            token_count: 3,
            token_ids: vec![11, 22, 33],
            bytes: vec![1].into(),
        };
        validate_incremental_audio_prefix_tokens(&exact, &[11, 22, 33, 44])
            .expect("an exact leading token sequence is reusable");

        let mut mismatch = exact.clone();
        mismatch.token_ids[2] = 34;
        assert_eq!(
            validate_incremental_audio_prefix_tokens(&mismatch, &[11, 22, 33, 44])
                .expect_err("a different rendered prefix must be rejected")
                .code,
            NativeErrorCode::CacheIncompatible
        );

        let mut malformed = exact.clone();
        malformed.token_count = 2;
        assert_eq!(
            validate_incremental_audio_prefix_tokens(&malformed, &[11, 22, 33, 44])
                .expect_err("state accounting must remain exact")
                .code,
            NativeErrorCode::CacheIncompatible
        );

        let empty = SequenceStateBlob {
            storage_proof: None,
            cells: Vec::new(),
            sequence_id: 0,
            token_count: 0,
            token_ids: Vec::new(),
            bytes: vec![1].into(),
        };
        assert_eq!(
            validate_incremental_audio_prefix_tokens(&empty, &[11])
                .expect_err("empty sequence state has no reusable KV prefix")
                .code,
            NativeErrorCode::CacheIncompatible
        );
    }

    #[test]
    fn incremental_audio_retry_binding_ignores_only_request_identity() {
        let mut first = admission_generation_request("first-attempt");
        first.cached_prefix = Some(SequenceStateBlob {
            storage_proof: None,
            cells: Vec::new(),
            sequence_id: 0,
            token_count: 2,
            token_ids: vec![11, 22],
            bytes: Arc::new(vec![7; 1024 * 1024]),
        });
        let mut retry = first.clone();
        retry.request_id = "retry-attempt".to_owned();
        assert_eq!(
            incremental_audio_request_identity(&first),
            incremental_audio_request_identity(&retry),
            "a replacement request may change only its cancellation identity"
        );

        let mut detached_prefix = retry.clone();
        let prefix = detached_prefix
            .cached_prefix
            .as_mut()
            .expect("fixture has a prefix");
        prefix.bytes = Arc::new(prefix.bytes.as_ref().clone());
        assert_ne!(
            incremental_audio_request_identity(&first),
            incremental_audio_request_identity(&detached_prefix),
            "byte-identical state without the same resident allocation must fall back"
        );

        retry.sampling.max_tokens = retry.sampling.max_tokens.saturating_add(1);
        assert_ne!(
            incremental_audio_request_identity(&first),
            incremental_audio_request_identity(&retry),
            "changed generation policy must never consume resident audio KV"
        );
    }

    #[test]
    fn incremental_audio_checkpoints_ping_pong_between_resident_sequences() {
        assert_eq!(alternate_checkpoint_sequence(0).expect("sequence zero"), 1);
        assert_eq!(alternate_checkpoint_sequence(1).expect("sequence one"), 0);
        assert_eq!(
            alternate_checkpoint_sequence(-1)
                .expect_err("negative sequence must fail")
                .code,
            NativeErrorCode::Internal
        );
        assert_eq!(
            alternate_checkpoint_sequence(2)
                .expect_err("third sequence must fail")
                .code,
            NativeErrorCode::Internal
        );
    }

    #[test]
    fn incremental_audio_reader_uses_preprocessor_aligned_blocks() {
        let ring = IncrementalAudioBuffer::new();
        ring.push(&vec![
            0.0;
            INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES * 2 + 320
        ])
        .expect("ring accepts a projector backlog");
        let cancelled = AtomicBool::new(false);
        let mut output = Vec::new();

        assert!(
            ring.read_into(&mut output, &cancelled)
                .expect("prompt read")
        );
        assert_eq!(output.len(), INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES);
        assert!(
            ring.read_into(&mut output, &cancelled)
                .expect("catch-up read")
        );
        assert_eq!(output.len(), INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES);
        assert!(ring.seal().expect("producer closes cleanly"));
        assert!(ring.read_into(&mut output, &cancelled).expect("tail read"));
        assert_eq!(output.len(), 320);
    }

    #[test]
    fn incremental_audio_reader_is_not_woken_for_partial_producer_writes() {
        let ring = IncrementalAudioBuffer::new();
        for _ in 0..4 {
            ring.push(&[0.0; 160]).expect("10 ms publication");
        }
        assert_eq!(ring.stats().reader_notifications, 1);
        assert_eq!(ring.stats().accepted_samples, 640);

        let cancelled = AtomicBool::new(false);
        let mut output = Vec::new();
        assert!(
            ring.read_into(&mut output, &cancelled)
                .expect("aligned read")
        );
        assert_eq!(output.len(), INCREMENTAL_AUDIO_PROJECTOR_BLOCK_SAMPLES);

        for _ in 0..3 {
            ring.push(&[0.0; 160]).expect("partial next block");
        }
        assert_eq!(ring.stats().reader_notifications, 1);
        ring.push(&[0.0; 160]).expect("next boundary");
        assert_eq!(ring.stats().reader_notifications, 2);
    }

    #[test]
    fn incremental_audio_abort_wakes_a_waiting_reader() {
        let ring = Arc::new(IncrementalAudioBuffer::new());
        let reader = Arc::clone(&ring);
        let joined = std::thread::spawn(move || {
            let mut output = Vec::new();
            reader.read_into(&mut output, &AtomicBool::new(false))
        });
        let deadline = Instant::now() + Duration::from_secs(1);
        while ring.stats().reader_waits == 0 {
            assert!(
                Instant::now() < deadline,
                "reader never reached its condition wait"
            );
            std::thread::yield_now();
        }
        assert_eq!(ring.stats().reader_wakeups, 0);
        ring.abort();
        assert_eq!(
            joined
                .join()
                .expect("reader does not panic")
                .expect_err("abort cancels the reader")
                .code,
            NativeErrorCode::Cancelled
        );
        let stats = ring.stats();
        assert_eq!(stats.reader_waits, 1);
        assert_eq!(stats.reader_wakeups, 1);
    }

    #[test]
    fn incremental_audio_abort_remains_authoritative_after_seal() {
        let ring = IncrementalAudioBuffer::new();
        ring.push(&[0.25; 160]).expect("short tail is retained");
        assert!(ring.seal().expect("silence seals the producer"));
        ring.abort();
        let mut output = Vec::new();
        assert_eq!(
            ring.read_into(&mut output, &AtomicBool::new(false))
                .expect_err("resumed speech cancels the sealed attempt")
                .code,
            NativeErrorCode::Cancelled
        );
        assert!(output.is_empty());
    }

    #[test]
    fn request_level_cache_is_selected_for_every_shared_prefix_branch() {
        let shared = SequenceStateBlob {
            storage_proof: None,
            cells: Vec::new(),
            sequence_id: 0,
            token_count: 1,
            token_ids: vec![1],
            bytes: vec![1].into(),
        };
        let branch = BranchRequest {
            branch_id: "case".to_string(),
            label: "case".to_string(),
            instruction: String::new(),
            sampling: SamplingConfig::default(),
            messages: Vec::new(),
            cached_prefix: None,
        };
        for _ in 0..3 {
            assert_eq!(
                selected_cached_prefix(Some(&shared), &branch),
                Some(&shared)
            );
        }
        assert!(selected_cached_prefix(None, &branch).is_none());
    }

    #[test]
    fn prefill_observes_cancellation_before_each_decode_chunk() {
        let cancelled = AtomicBool::new(false);
        let mut chunks = Vec::new();
        let result = for_each_prefill_chunk(
            &[1, 2, 3, 4, 5],
            2,
            || cancelled.load(Ordering::Acquire),
            |start, chunk| {
                chunks.push((start, chunk.to_vec()));
                cancelled.store(true, Ordering::Release);
                Ok(())
            },
        );
        assert_eq!(
            result.expect_err("cancel after first chunk").code,
            NativeErrorCode::Cancelled
        );
        assert_eq!(chunks, vec![(0, vec![1, 2])]);
        let result = for_each_prefill_chunk(
            &[1],
            1,
            || true,
            |_, _| panic!("cancelled prefill must not call native decode"),
        );
        assert_eq!(
            result.expect_err("already cancelled").code,
            NativeErrorCode::Cancelled
        );
    }

    #[test]
    fn prefill_errors_are_not_misclassified_as_cancellation() {
        let error = NativeError::new(NativeErrorCode::DecodeFailed, "injected decode failure");
        assert_eq!(
            ignore_prefill_cancellation(Err(error))
                .expect_err("propagate")
                .code,
            NativeErrorCode::DecodeFailed
        );
        assert!(require_batch_capacity(2, 2).is_ok());
        assert_eq!(
            require_batch_capacity(3, 2)
                .expect_err("too many live logits")
                .code,
            NativeErrorCode::InvalidConfig
        );
    }

    #[test]
    fn raw_media_prefix_preserves_text_and_bos_policy_without_chat_roles() {
        let text = "  Sound: café • 界\n";
        let marker = mtmd_default_marker();
        for policy in [
            SpecialTokenPolicy::NoBosParseSpecial,
            SpecialTokenPolicy::AddBosParseSpecial,
        ] {
            let rendered = render_raw_multimodal_prompt(
                &[CompletionPrompt::Text {
                    text: text.to_owned(),
                    special_tokens: policy,
                }],
                2,
            )
            .expect("raw media renders");
            assert_eq!(rendered.text, format!("{marker}\n{marker}\n\n{text}"));
            assert_eq!(
                rendered.add_special,
                policy == SpecialTokenPolicy::AddBosParseSpecial
            );
        }
        let rendered = render_raw_multimodal_prompt(
            &[CompletionPrompt::Text {
                text: String::new(),
                special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
            }],
            1,
        )
        .expect("audio-only input is meaningful");
        assert_eq!(rendered.text, format!("{marker}\n\n"));
    }

    #[test]
    fn raw_media_rejects_ambiguous_markers_and_token_prompts() {
        let error = render_raw_multimodal_prompt(
            &[CompletionPrompt::Text {
                text: format!("literal {} marker", mtmd_default_marker()),
                special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
            }],
            1,
        )
        .expect_err("caller cannot add a second unbound media slot");
        assert_eq!(error.code, NativeErrorCode::InvalidConfig);
        for prompts in [
            vec![],
            vec![CompletionPrompt::Tokens { token_ids: vec![1] }],
        ] {
            let error = render_raw_multimodal_prompt(&prompts, 1)
                .expect_err("mtmd requires one text prompt");
            assert_eq!(error.code, NativeErrorCode::UnsupportedPromptForm);
        }
    }

    #[test]
    fn gemma4_non_thinking_renderer_preserves_native_markers_and_roles() {
        let messages = vec![
            ChatMessage {
                role: ChatRole::User,
                content: format!("{}\nUnicode: café • 界", mtmd_default_marker()),
            },
            ChatMessage {
                role: ChatRole::Assistant,
                content: "previous answer".to_owned(),
            },
        ];
        let turns = format!(
            "<|turn>user\n{}\nUnicode: café • 界<turn|>\n<|turn>model\nprevious answer<turn|>\n",
            mtmd_default_marker()
        );
        assert_eq!(
            render_gemma4_non_thinking(&messages, false).expect("turns"),
            turns
        );
        assert_eq!(
            render_gemma4_non_thinking(&messages, true).expect("generation"),
            format!("{turns}<|turn>model\n<|channel>thought\n<channel|>")
        );
        assert!(
            render_gemma4_non_thinking(
                &[ChatMessage {
                    role: ChatRole::User,
                    content: "bad\0text".to_owned()
                }],
                true
            )
            .is_err()
        );
    }

    #[test]
    fn gemma4_template_dispatch_admits_the_frozen_model_and_rejects_modified_source() {
        let canonical =
            include_str!("../tests/fixtures/gemma4-google-canonical-chat-template.jinja");
        assert!(is_supported_gemma4_template(canonical));
        let changed = canonical.replace(
            "{%- for message in loop_messages -%}",
            "{%- for message in loop_messages | reverse -%}",
        );
        assert_ne!(canonical, changed);
        for marker in ["enable_thinking | default(false)", "<|turn>", "<turn|>"] {
            assert!(canonical.contains(marker) && changed.contains(marker));
        }
        assert!(!is_supported_gemma4_template(&changed));
        assert!(!is_supported_gemma4_template(&format!("{canonical}\n")));
    }

    #[test]
    fn gemma4_template_dispatch_rejects_marker_preserving_behavior_changes() {
        let changed = concat!(
            "{% set enable_thinking = enable_thinking | default(false) %}",
            "<|turn>{{ messages | reverse }}<turn|>"
        );
        assert!(
            !is_supported_gemma4_template(changed),
            "marker substrings are not a template identity"
        );
    }

    #[test]
    fn greedy_selector_runs_after_requested_penalties() {
        let config = SamplingConfig {
            temperature: 0.0,
            repeat_last_n: 16,
            repeat_penalty: 2.0,
            frequency_penalty: 0.0,
            presence_penalty: 0.0,
            ..SamplingConfig::default()
        };
        let mut sampler =
            finish_sampling_chain(vec![LlamaSampler::penalties(16, 2.0, 0.0, 0.0)], &config);
        sampler.accept(LlamaToken::new(1));
        let mut candidates = LlamaTokenDataArray::from_iter(
            [
                LlamaTokenData::new(LlamaToken::new(1), 1.5, 0.0),
                LlamaTokenData::new(LlamaToken::new(2), 1.4, 0.0),
            ],
            false,
        );
        sampler.apply(&mut candidates);
        assert_eq!(
            candidates.selected_token(),
            Some(LlamaToken::new(2)),
            "the penalty must be able to change the greedy winner"
        );
    }

    #[test]
    fn gemma4_canonical_history_joins_assistant_turns_and_omits_prior_thoughts() {
        let messages = [
            ChatMessage {
                role: ChatRole::System,
                content: " Be concise. ".into(),
            },
            ChatMessage {
                role: ChatRole::User,
                content: " Hello. ".into(),
            },
            ChatMessage {
                role: ChatRole::Assistant,
                content: "<|channel>thought\nold reasoning<channel|> Answer".into(),
            },
            ChatMessage {
                role: ChatRole::Assistant,
                content: ". ".into(),
            },
            ChatMessage {
                role: ChatRole::User,
                content: " Again. ".into(),
            },
        ];
        assert_eq!(
            render_gemma4_non_thinking(&messages, true).expect("canonical text history"),
            "<|turn>system\nBe concise.<turn|>\n<|turn>user\nHello.<turn|>\n<|turn>model\nAnswer.<turn|>\n<|turn>user\nAgain.<turn|>\n<|turn>model\n<|channel>thought\n<channel|>"
        );
        let error = render_gemma4_non_thinking(
            &[ChatMessage {
                role: ChatRole::Tool,
                content: "result without tool-call identity".into(),
            }],
            true,
        )
        .expect_err("unstructured tool turns cannot be represented");
        assert_eq!(error.code, NativeErrorCode::UnsupportedPromptForm);
    }

    type TestSealFixture = (
        GenerationBatchRequest,
        ModelFingerprint,
        Vec<GenerationOutput>,
        Vec<Option<i32>>,
        Vec<GenerationEvent>,
        Vec<String>,
    );

    static TEST_ARTIFACT_DIRECTORY_ID: AtomicU64 = AtomicU64::new(0);
    pub(super) static REAL_MODEL_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[derive(Debug, Default)]
    struct TestAdmissionClock {
        millis: AtomicU64,
    }

    impl TestAdmissionClock {
        fn set(&self, millis: u64) {
            self.millis.store(millis, Ordering::Release);
        }
    }

    impl AdmissionClock for TestAdmissionClock {
        fn now(&self) -> Duration {
            Duration::from_millis(self.millis.load(Ordering::Acquire))
        }
    }

    #[test]
    fn inspected_name_replaces_generic_hf_label_with_declared_base_model() {
        assert_eq!(
            inspected_display_name(
                Some("Hf"),
                Some("Gemma 4 12B It"),
                "content-addressed-model"
            ),
            "Gemma 4 12B It"
        );
        assert_eq!(
            inspected_display_name(
                Some("Writer fine-tune"),
                Some("Gemma 4 12B It"),
                "content-addressed-model"
            ),
            "Writer fine-tune"
        );
    }

    fn test_generation_reservation(
        request_id: &str,
        branches: &[&str],
    ) -> (Arc<ActiveRequest>, RequestLease) {
        let registry = Arc::new(RequestRegistry::new());
        let cancellations = branches
            .iter()
            .map(|branch| ((*branch).to_owned(), Arc::new(AtomicBool::new(false))))
            .collect();
        let reasoning_forces = branches
            .iter()
            .map(|branch| ((*branch).to_owned(), Arc::new(AtomicBool::new(false))))
            .collect();
        registry
            .reserve(
                request_id,
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations,
                    reasoning_forces,
                },
            )
            .expect("test request reserves")
    }

    fn test_embedding_reservation(
        request_id: &str,
        cancellation: Arc<AtomicBool>,
    ) -> (Arc<ActiveRequest>, RequestLease) {
        Arc::new(RequestRegistry::new())
            .reserve(
                request_id,
                RequestClass::Embedding,
                RequestControls::Embedding { cancellation },
            )
            .expect("test embedding request reserves")
    }

    fn require_ready<T, Output>(outcome: WaitOutcome<T, Output>) -> NativeResult<Output> {
        match outcome {
            WaitOutcome::Ready(output) => Ok(output),
            WaitOutcome::TimedOut(_) => Err(NativeError::new(
                NativeErrorCode::Internal,
                "test operation exceeded its explicit evidence timeout",
            )),
        }
    }

    pub(super) fn test_admission_handle(
        status: ResidentModelStatus,
        queue_capacity: usize,
    ) -> (
        NativeModelHandle,
        Receiver<WorkerCommand>,
        Receiver<SpeculativeWorkerCommand>,
    ) {
        let (command_tx, command_rx) = bounded(queue_capacity);
        let (speculative_tx, speculative_rx) = bounded(SPECULATIVE_COMMAND_CAPACITY);
        let (shutdown_tx, _shutdown_rx) = bounded(1);
        let speculative_admission = Arc::new(SpeculativeAdmission::new(Arc::new(
            TestAdmissionClock::default(),
        )));
        (
            NativeModelHandle {
                inner: Arc::new(NativeModelInner {
                    worker_identity: Arc::new(WorkerIdentity::default()),
                    worker_id: "admission-test-worker".to_owned(),
                    command_tx,
                    speculative_tx,
                    shutdown_tx,
                    closing: AtomicBool::new(false),
                    admission: Arc::new(Mutex::new(())),
                    speculative_admission,
                    requests: Arc::new(RequestRegistry::new()),
                    status: Arc::new(RwLock::new(status)),
                }),
            },
            command_rx,
            speculative_rx,
        )
    }

    #[test]
    fn supervisory_unwind_invalidates_readiness_and_preserves_failed_join() {
        let status = Arc::new(RwLock::new(admission_test_status()));
        let worker_status = Arc::clone(&status);
        let worker = std::thread::spawn(move || {
            supervise_worker(&worker_status, || {
                let mut current = worker_status.write().expect("status");
                current.state = ModelRuntimeState::Ready;
                current.active_sequences = 3;
                panic!("injected worker failure while status is locked");
            });
        });
        assert!(
            worker.join().is_err(),
            "supervision must not swallow the panic"
        );
        let status = status
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(status.state, ModelRuntimeState::Failed);
        assert_eq!(status.active_sequences, 0);
    }

    pub(super) fn admission_test_status() -> ResidentModelStatus {
        ResidentModelStatus {
            model_id: "model".to_owned(),
            model_path: PathBuf::new(),
            state: ModelRuntimeState::Ready,
            fingerprint: Some(test_model_fingerprint("model")),
            descriptor: None,
            active_sequences: 0,
            max_sequences: 4,
        }
    }

    fn admission_generation_request(request_id: &str) -> GenerationRequest {
        let (batch, _, _, _, _, _) = seal_fixture();
        let case = batch
            .cases
            .into_iter()
            .next()
            .expect("admission fixture has one case");
        GenerationRequest {
            request_id: request_id.to_owned(),
            model_id: batch.model_id,
            input: case.input,
            sampling: case.sampling,
            media: Vec::new(),
            cached_prefix: case.cached_prefix,
        }
    }

    fn complete_test_generation_as_cancelled(
        command: WorkerCommand,
        class: WorkerCommandClass,
        admission: &SpeculativeAdmission,
    ) {
        let WorkerCommand::GenerateBatch {
            result_tx,
            cancellations,
            request_lease,
            ..
        } = command
        else {
            panic!("compatibility generation uses GenerateBatch")
        };
        begin_generation_command(&request_lease, class, admission)
            .expect("test executor publishes Running");
        for cancellation in cancellations {
            cancellation.store(true, Ordering::Release);
        }
        request_lease
            .completed_or_failed(false)
            .expect("test executor publishes cancellation terminal");
        result_tx
            .send(Err(NativeError::new(
                NativeErrorCode::Cancelled,
                "test executor cancelled dequeued generation",
            )))
            .expect("generation ticket receives test terminal");
    }

    fn test_worker_owner(
        model_id: &str,
        stopped: Arc<AtomicBool>,
    ) -> (NativeModelOwner, NativeModelHandle) {
        let (command_tx, command_rx) = bounded(COMMAND_CAPACITY);
        let (speculative_tx, speculative_rx) = bounded(SPECULATIVE_COMMAND_CAPACITY);
        let (shutdown_tx, shutdown_rx) = bounded(1);
        let worker_id = format!("test-worker-{model_id}");
        let join = std::thread::spawn(move || {
            crossbeam_channel::select_biased! {
                recv(shutdown_rx) -> _ => {},
                recv(command_rx) -> _ => {},
                recv(speculative_rx) -> _ => {},
            }
            stopped.store(true, Ordering::Release);
        });
        let inner = Arc::new(NativeModelInner {
            worker_identity: Arc::new(WorkerIdentity::default()),
            worker_id: worker_id.clone(),
            command_tx,
            speculative_tx,
            shutdown_tx,
            closing: AtomicBool::new(false),
            admission: Arc::new(Mutex::new(())),
            speculative_admission: Arc::new(SpeculativeAdmission::new(Arc::new(
                SystemAdmissionClock::default(),
            ))),
            requests: Arc::new(RequestRegistry::with_external_worker(worker_id)),
            status: Arc::new(RwLock::new(ResidentModelStatus {
                model_id: model_id.to_string(),
                model_path: std::path::PathBuf::new(),
                state: ModelRuntimeState::Ready,
                fingerprint: None,
                descriptor: None,
                active_sequences: 0,
                max_sequences: 1,
            })),
        });
        let handle = NativeModelHandle {
            inner: Arc::clone(&inner),
        };
        (
            NativeModelOwner {
                inner,
                join: Some(join),
            },
            handle,
        )
    }

    #[test]
    fn foreground_cancels_queued_speculative_and_is_dequeued_next() {
        let (handle, command_rx, speculative_rx) =
            test_admission_handle(admission_test_status(), COMMAND_CAPACITY);
        let speculative = handle
            .generate_speculative(admission_generation_request("queued-speculative"))
            .expect("one speculative request is admitted");
        assert_eq!(
            handle.speculative_admission_status(),
            SpeculativeAdmissionStatus::Occupied
        );
        assert_eq!(
            handle
                .generate_speculative(admission_generation_request("second-speculative"))
                .expect_err("a resident worker admits at most one speculative request")
                .code,
            NativeErrorCode::QueueFull
        );

        let foreground = handle
            .generate(admission_generation_request("queued-foreground"))
            .expect("foreground request is admitted");
        assert!(
            speculative.control.snapshot().cancellation_requested,
            "foreground admission cancels the exact queued speculative request"
        );

        let start = Arc::new(Barrier::new(2));
        let worker_start = Arc::clone(&start);
        let worker_admission = Arc::clone(&handle.inner.speculative_admission);
        let (_shutdown_tx, shutdown_rx) = bounded(1);
        let worker = std::thread::spawn(move || {
            worker_start.wait();
            let class = match receive_worker_command(&command_rx, &speculative_rx, &shutdown_rx) {
                Some(ReceivedWorkerCommand {
                    command,
                    class,
                    speculative_permit: _,
                }) => {
                    complete_test_generation_as_cancelled(command, class, &worker_admission);
                    class
                }
                None => {
                    panic!("both command lanes remain connected")
                }
            };
            reject_queued_commands(&command_rx, &speculative_rx);
            class
        });
        start.wait();
        assert_eq!(
            worker.join().expect("barrier worker joins"),
            WorkerCommandClass::Foreground
        );
        assert_eq!(
            foreground
                .wait()
                .expect_err("test worker rejects queued foreground")
                .code,
            NativeErrorCode::Cancelled
        );
        assert_eq!(
            speculative
                .wait()
                .expect_err("test worker rejects queued speculative")
                .code,
            NativeErrorCode::Cancelled
        );
        assert_eq!(
            handle.speculative_admission_status(),
            SpeculativeAdmissionStatus::Available
        );
    }

    #[test]
    fn foreground_cancels_running_speculative_across_barrier() {
        let (handle, command_rx, speculative_rx) =
            test_admission_handle(admission_test_status(), COMMAND_CAPACITY);
        let speculative = handle
            .generate_speculative(admission_generation_request("running-speculative"))
            .expect("speculative request is admitted");
        let started = Arc::new(Barrier::new(2));
        let release = Arc::new(Barrier::new(2));
        let worker_started = Arc::clone(&started);
        let worker_release = Arc::clone(&release);
        let worker = std::thread::spawn(move || {
            let SpeculativeWorkerCommand {
                command,
                _permit: _speculative_permit,
            } = speculative_rx.recv().expect("speculative worker command");
            let WorkerCommand::GenerateBatch {
                result_tx,
                cancellations,
                request_lease,
                ..
            } = command
            else {
                panic!("compatibility generation uses GenerateBatch")
            };
            request_lease
                .running()
                .expect("speculative executor publishes Running");
            worker_started.wait();
            worker_release.wait();
            assert!(
                cancellations
                    .iter()
                    .all(|flag| flag.load(Ordering::Acquire)),
                "foreground cancellation reaches the running speculative executor"
            );
            request_lease
                .completed_or_failed(false)
                .expect("cancelled running request reaches terminal");
            result_tx
                .send(Err(NativeError::new(
                    NativeErrorCode::Cancelled,
                    "barrier test observed speculative cancellation",
                )))
                .expect("ticket receives cancellation terminal");
        });

        started.wait();
        let foreground = handle
            .generate(admission_generation_request("running-foreground"))
            .expect("foreground overtakes running speculative work");
        assert!(speculative.control.snapshot().cancellation_requested);
        release.wait();
        worker.join().expect("speculative barrier worker joins");
        complete_test_generation_as_cancelled(
            command_rx.recv().expect("queued foreground command"),
            WorkerCommandClass::Foreground,
            &handle.inner.speculative_admission,
        );
        assert_eq!(
            speculative
                .wait()
                .expect_err("running speculative request is cancelled")
                .code,
            NativeErrorCode::Cancelled
        );
        assert_eq!(
            foreground
                .wait()
                .expect_err("test worker rejects queued foreground")
                .code,
            NativeErrorCode::Cancelled
        );
        assert_eq!(
            handle.speculative_admission_status(),
            SpeculativeAdmissionStatus::Available
        );
    }

    #[test]
    fn slow_cancel_to_foreground_running_disables_resident_fingerprint() {
        let clock = Arc::new(TestAdmissionClock::default());
        let admission = Arc::new(SpeculativeAdmission::new(clock.clone()));
        let registry = Arc::new(RequestRegistry::new());
        let cancellation = Arc::new(AtomicBool::new(false));
        let (control, lease) = registry
            .reserve(
                "timed-speculative",
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations: vec![("assistant".to_owned(), Arc::clone(&cancellation))],
                    reasoning_forces: Vec::new(),
                },
            )
            .expect("timed speculative identity reserves");
        lease.queued().expect("timed speculative queues");
        let permit = Arc::clone(&admission)
            .reserve(control)
            .expect("timed speculative lane reserves");

        let (foreground, foreground_lease) = registry
            .reserve(
                "timed-foreground",
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations: Vec::new(),
                    reasoning_forces: Vec::new(),
                },
            )
            .expect("foreground owner reserves");
        foreground_lease.queued().expect("foreground queues");
        assert_eq!(admission.preempt_for_foreground(foreground), 1);
        assert!(cancellation.load(Ordering::Acquire));
        clock.set(
            u64::try_from(SPECULATIVE_PREEMPTION_LIMIT.as_millis()).expect("200ms fits u64") + 1,
        );
        let observe = Arc::new(Barrier::new(2));
        let observer_barrier = Arc::clone(&observe);
        let observer_admission = Arc::clone(&admission);
        let foreground_sequence = foreground_lease.sequence();
        let observer = std::thread::spawn(move || {
            observer_barrier.wait();
            observer_admission.observe_foreground_running(foreground_sequence);
        });
        foreground_lease.running().expect("foreground runs");
        observe.wait();
        observer.join().expect("clock observer joins");
        assert_eq!(
            admission.status(false),
            SpeculativeAdmissionStatus::DisabledForResidentFingerprint
        );

        drop(permit);
        lease.cancel_queued().expect("timed speculative releases");
        let (next_control, next_lease) = registry
            .reserve(
                "later-speculative",
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations: Vec::new(),
                    reasoning_forces: Vec::new(),
                },
            )
            .expect("later identity may reserve in the request registry");
        next_lease.queued().expect("later identity queues");
        assert_eq!(
            Arc::clone(&admission)
                .reserve(next_control)
                .expect_err("disabled fingerprint rejects later speculative admission")
                .code,
            NativeErrorCode::QueueFull
        );
        drop(next_lease);
    }

    #[test]
    fn joined_shutdown_rejects_and_drains_both_generation_lanes() {
        let (command_tx, command_rx) = bounded(COMMAND_CAPACITY);
        let (speculative_tx, speculative_rx) = bounded(SPECULATIVE_COMMAND_CAPACITY);
        let (shutdown_tx, shutdown_rx) = bounded(1);
        let admission = Arc::new(Mutex::new(()));
        let speculative_admission = Arc::new(SpeculativeAdmission::new(Arc::new(
            SystemAdmissionClock::default(),
        )));
        let worker_id = "two-lane-shutdown-worker".to_owned();
        let requests = Arc::new(RequestRegistry::with_external_worker(worker_id.clone()));
        let release = Arc::new(Barrier::new(2));
        let worker_release = Arc::clone(&release);
        let join = std::thread::spawn(move || {
            worker_release.wait();
            assert!(receive_worker_command(&command_rx, &speculative_rx, &shutdown_rx).is_none());
            reject_queued_commands(&command_rx, &speculative_rx);
        });
        let inner = Arc::new(NativeModelInner {
            worker_identity: Arc::new(WorkerIdentity::default()),
            worker_id,
            command_tx,
            speculative_tx,
            shutdown_tx,
            closing: AtomicBool::new(false),
            admission,
            speculative_admission,
            requests,
            status: Arc::new(RwLock::new(admission_test_status())),
        });
        let owner = NativeModelOwner {
            inner: Arc::clone(&inner),
            join: Some(join),
        };
        let handle = owner.handle();
        let speculative = handle
            .generate_speculative(admission_generation_request("shutdown-speculative"))
            .expect("shutdown fixture admits speculative work");
        let foreground = handle
            .generate(admission_generation_request("shutdown-foreground"))
            .expect("shutdown fixture admits foreground work");

        owner.begin_shutdown();
        assert_eq!(
            handle.speculative_admission_status(),
            SpeculativeAdmissionStatus::Closing
        );
        release.wait();
        let joined = owner
            .shutdown_joined()
            .expect("joined shutdown drains both command lanes");
        assert_eq!(joined.expected_worker_count(), 1);
        assert_eq!(joined.joined_worker_count(), 1);
        assert_eq!(
            foreground
                .wait()
                .expect_err("queued foreground is rejected during shutdown")
                .code,
            NativeErrorCode::Cancelled
        );
        assert_eq!(
            speculative
                .wait()
                .expect_err("queued speculative is rejected during shutdown")
                .code,
            NativeErrorCode::Cancelled
        );
    }

    #[test]
    fn unique_owner_revokes_live_clients_and_joins_without_arc_inference() {
        let stopped = Arc::new(AtomicBool::new(false));
        let (owner, client) = test_worker_owner("owned-shutdown-test", Arc::clone(&stopped));

        let joined = owner
            .shutdown_joined()
            .expect("unique owner joins despite live command client");
        assert!(joined.belongs_to(&client));
        assert_eq!(joined.expected_worker_count(), 1);
        assert_eq!(joined.joined_worker_count(), 1);
        assert_eq!(joined.expected_worker_ids(), joined.joined_worker_ids());
        assert!(stopped.load(Ordering::Acquire));
        assert_eq!(
            client
                .snapshot_sequence(0)
                .expect_err("live client is revoked after owner shutdown")
                .code,
            NativeErrorCode::WorkerStopped
        );
    }

    #[test]
    fn queued_generation_rejection_emits_one_cancelled_terminal_per_case() {
        let (request, _, _, _, _, _) = seal_fixture();
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let (result_tx, result_rx) = bounded(1);
        let cancellations = request
            .cases
            .iter()
            .map(|_| Arc::new(AtomicBool::new(false)))
            .collect::<Vec<_>>();
        let case_ids = request
            .cases
            .iter()
            .map(|case| case.case_id.as_str())
            .collect::<Vec<_>>();
        let (_, request_lease) = test_generation_reservation(&request.request_id, &case_ids);
        reject_queued_command(WorkerCommand::GenerateBatch {
            request: request.clone(),
            exact_cell_budget: None,
            admission: GenerationBatchAdmission::Compatibility,
            event_tx,
            result_tx,
            cancellations: cancellations.clone(),
            reasoning_forces: request
                .cases
                .iter()
                .map(|_| Arc::new(AtomicBool::new(false)))
                .collect(),
            request_lease,
        });

        assert!(
            cancellations
                .iter()
                .all(|flag| flag.load(Ordering::Acquire))
        );
        assert_eq!(
            result_rx
                .recv()
                .expect("queued result is resolved")
                .expect_err("queued generation is cancelled")
                .code,
            NativeErrorCode::Cancelled
        );
        let terminals = event_rx.try_iter().collect::<Vec<_>>();
        assert_eq!(terminals.len(), request.cases.len());
        for (index, event) in terminals.iter().enumerate() {
            assert_eq!(event.input_index, index);
            assert_eq!(event.branch_id, request.cases[index].case_id);
            assert!(matches!(
                event.event,
                GenerationEventKind::State {
                    state: GenerationState::Cancelled
                }
            ));
        }
    }

    #[test]
    fn queued_rejection_publishes_terminal_before_releasing_executor_identity() {
        let (request, _, _, _, _, _) = seal_fixture();
        let registry = Arc::new(RequestRegistry::new());
        let (_, request_lease) = registry
            .reserve(
                request.request_id.clone(),
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations: Vec::new(),
                    reasoning_forces: Vec::new(),
                },
            )
            .expect("request reserves");
        request_lease
            .queued()
            .expect("production commands enter the queued phase");
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let (result_tx, result_rx) = bounded(0);
        let cancellations = request
            .cases
            .iter()
            .map(|_| Arc::new(AtomicBool::new(false)))
            .collect::<Vec<_>>();
        let reasoning_forces = request
            .cases
            .iter()
            .map(|_| Arc::new(AtomicBool::new(false)))
            .collect::<Vec<_>>();
        let rejector = std::thread::spawn(move || {
            reject_queued_command(WorkerCommand::GenerateBatch {
                request,
                exact_cell_budget: None,
                admission: GenerationBatchAdmission::Compatibility,
                event_tx,
                result_tx,
                cancellations,
                reasoning_forces,
                request_lease,
            });
        });

        event_rx
            .recv()
            .expect("queued terminal event precedes final result publication");
        assert_eq!(
            registry.active_count(),
            1,
            "executor identity remains reserved while final publication is blocked"
        );
        assert_eq!(
            result_rx
                .recv()
                .expect("queued final is published")
                .expect_err("queued request is cancelled")
                .code,
            NativeErrorCode::Cancelled
        );
        rejector.join().expect("queued rejector joins");
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn dropped_generation_ticket_keeps_request_id_reserved_until_executor_terminal() {
        let (request, fingerprint, _, _, _, _) = seal_fixture();
        let status = ResidentModelStatus {
            model_id: request.model_id.clone(),
            model_path: PathBuf::new(),
            state: ModelRuntimeState::Ready,
            fingerprint: Some(fingerprint),
            descriptor: None,
            active_sequences: 0,
            max_sequences: 4,
        };
        let (handle, command_rx, _speculative_rx) = test_admission_handle(status, COMMAND_CAPACITY);

        let ticket = handle
            .generate_batch(request.clone())
            .expect("first request is admitted");
        drop(ticket);
        assert_eq!(handle.inner.requests.active_count(), 1);
        assert_eq!(
            handle
                .generate_batch(request.clone())
                .expect_err("ticket drop cannot release executor identity")
                .code,
            NativeErrorCode::DuplicateActiveRequest
        );

        reject_queued_command(command_rx.recv().expect("executor owns queued command"));
        assert_eq!(handle.inner.requests.active_count(), 0);

        let retry = handle
            .generate_batch(request)
            .expect("identity is reusable after executor terminal");
        reject_queued_command(command_rx.recv().expect("retry command"));
        drop(retry);
        assert_eq!(handle.inner.requests.active_count(), 0);
    }

    #[test]
    fn waiter_timeout_returns_live_ticket_without_releasing_executor_identity() {
        let registry = Arc::new(RequestRegistry::new());
        let (control, lease) = registry
            .reserve(
                "timeout-request",
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations: Vec::new(),
                    reasoning_forces: Vec::new(),
                },
            )
            .expect("request reserves");
        let (result_tx, result_rx) = bounded(1);
        let (_event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let ticket = GenerationTicket {
            request_id: "timeout-request".to_owned(),
            events: event_rx,
            result: result_rx,
            control,
        };

        let ticket = match ticket
            .wait_timeout(Duration::ZERO)
            .expect("timeout is an observation, not an error")
        {
            WaitOutcome::TimedOut(ticket) => ticket,
            WaitOutcome::Ready(_) => panic!("no executor result was published"),
        };
        assert_eq!(registry.active_count(), 1);
        result_tx
            .send(Ok(GenerationCompletion::unverified(Vec::new())))
            .expect("executor terminal publication");
        drop(lease);
        assert!(
            ticket
                .wait()
                .expect("later wait receives terminal")
                .is_empty()
        );
        assert_eq!(registry.active_count(), 0);
    }

    #[test]
    fn bootstrap_guard_never_detaches_its_worker() {
        let stopped = Arc::new(AtomicBool::new(false));
        let worker_stopped = Arc::clone(&stopped);
        let (command_tx, command_rx) = bounded(COMMAND_CAPACITY);
        let (speculative_tx, _speculative_rx) = bounded(SPECULATIVE_COMMAND_CAPACITY);
        let (shutdown_tx, shutdown_rx) = bounded(1);
        let join = std::thread::spawn(move || {
            crossbeam_channel::select_biased! {
                recv(shutdown_rx) -> _ => {},
                recv(command_rx) -> _ => {},
            }
            worker_stopped.store(true, Ordering::Release);
        });

        drop(WorkerBootstrapGuard::new(
            command_tx,
            speculative_tx,
            shutdown_tx,
            join,
        ));
        assert!(stopped.load(Ordering::Acquire));
    }

    #[test]
    fn worker_panic_cannot_mint_joined_shutdown_authority() {
        let (command_tx, _command_rx) = bounded(COMMAND_CAPACITY);
        let (speculative_tx, _speculative_rx) = bounded(SPECULATIVE_COMMAND_CAPACITY);
        let (shutdown_tx, shutdown_rx) = bounded(1);
        let join = std::thread::spawn(move || {
            let _ = shutdown_rx.recv();
            panic!("intentional owner-worker panic");
        });
        let inner = Arc::new(NativeModelInner {
            worker_identity: Arc::new(WorkerIdentity::default()),
            worker_id: "panicking-owner-test-worker".to_owned(),
            command_tx,
            speculative_tx,
            shutdown_tx,
            closing: AtomicBool::new(false),
            admission: Arc::new(Mutex::new(())),
            speculative_admission: Arc::new(SpeculativeAdmission::new(Arc::new(
                SystemAdmissionClock::default(),
            ))),
            requests: Arc::new(RequestRegistry::new()),
            status: Arc::new(RwLock::new(ResidentModelStatus {
                model_id: "panicking-worker".to_string(),
                model_path: std::path::PathBuf::new(),
                state: ModelRuntimeState::Ready,
                fingerprint: None,
                descriptor: None,
                active_sequences: 0,
                max_sequences: 1,
            })),
        });
        let owner = NativeModelOwner {
            inner,
            join: Some(join),
        };
        let error = owner
            .shutdown_joined()
            .expect_err("a panicked worker must not yield joined evidence");
        assert_eq!(error.code, NativeErrorCode::WorkerStopped);
    }

    #[test]
    fn poisoned_registry_drains_executor_and_cannot_mint_joined_owner_authority() {
        let worker_id = "poisoned-registry-owner-test-worker".to_owned();
        let requests = Arc::new(RequestRegistry::with_external_worker(worker_id.clone()));
        let cancellation = Arc::new(AtomicBool::new(false));
        let (_, lease) = requests
            .reserve(
                "poisoned-owner-request",
                RequestClass::Embedding,
                RequestControls::Embedding {
                    cancellation: Arc::clone(&cancellation),
                },
            )
            .expect("reserve actual executor lease");
        let completed = Arc::new(AtomicBool::new(false));
        let worker_completed = Arc::clone(&completed);
        let (command_tx, _command_rx) = bounded(COMMAND_CAPACITY);
        let (speculative_tx, _speculative_rx) = bounded(SPECULATIVE_COMMAND_CAPACITY);
        let (shutdown_tx, shutdown_rx) = bounded(1);
        let join = std::thread::spawn(move || {
            shutdown_rx.recv().expect("shutdown signal");
            assert!(cancellation.load(Ordering::Acquire));
            drop(lease);
            worker_completed.store(true, Ordering::Release);
        });
        let inner = Arc::new(NativeModelInner {
            worker_identity: Arc::new(WorkerIdentity::default()),
            worker_id: worker_id.clone(),
            command_tx,
            speculative_tx,
            shutdown_tx,
            closing: AtomicBool::new(false),
            admission: Arc::new(Mutex::new(())),
            speculative_admission: Arc::new(SpeculativeAdmission::new(Arc::new(
                SystemAdmissionClock::default(),
            ))),
            requests: Arc::clone(&requests),
            status: Arc::new(RwLock::new(admission_test_status())),
        });
        requests.poison_state_for_test();
        let owner = NativeModelOwner {
            inner,
            join: Some(join),
        };
        let result = owner.shutdown_joined();
        assert!(
            completed.load(Ordering::Acquire),
            "owner must join its worker even when state is poisoned"
        );
        assert_eq!(requests.active_count(), 0);
        assert_eq!(requests.retained_task_count(), 0);
        let drained = requests.shutdown();
        assert_eq!(drained.joined_worker_ids, vec![worker_id]);
        let error = result.expect_err("poisoned state cannot certify joined authority");
        assert_eq!(error.code, NativeErrorCode::Internal);
        assert!(error.message.contains("poison"));
    }

    struct TestArtifactDirectory {
        path: std::path::PathBuf,
    }

    impl TestArtifactDirectory {
        fn new(label: &str) -> Self {
            loop {
                let sequence = TEST_ARTIFACT_DIRECTORY_ID.fetch_add(1, Ordering::Relaxed);
                let path =
                    std::env::temp_dir().join(format!("llama-native-engine-{label}-{sequence}"));
                match std::fs::create_dir(&path) {
                    Ok(()) => return Self { path },
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("unique artifact test directory is created: {error}"),
                }
            }
        }

        fn join(&self, name: &str) -> std::path::PathBuf {
            self.path.join(name)
        }
    }

    impl Drop for TestArtifactDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    fn test_model_fingerprint(model_id: &str) -> ModelFingerprint {
        ModelFingerprint {
            model_id: model_id.to_string(),
            model_size: 1,
            model_sha256: "a".repeat(64),
            tokenizer_sha256: "b".repeat(64),
            chat_template_sha256: "c".repeat(64),
            multimodal_projector_sha256: None,
            binding_version: LLAMA_CPP_BINDING_VERSION.to_string(),
            build_id: "test-build".to_string(),
            backend: "cpu".to_string(),
            context_tokens: 2_048,
            batch_tokens: 64,
            max_sequences: 4,
            rope_config_sha256: "d".repeat(64),
            kv_layout_sha256: "e".repeat(64),
        }
    }

    fn embedding_request(model_id: &str, token_ids: Vec<i32>) -> EmbeddingBatchRequest {
        EmbeddingBatchRequest::new(
            "embedding-request".to_string(),
            model_id.to_string(),
            vec![EmbeddingInput::new("input-0".to_string(), token_ids).expect("valid input")],
            EmbeddingPooling::None,
            EmbeddingNormalization::None,
        )
        .expect("valid embedding request")
    }

    fn seal_fixture() -> TestSealFixture {
        let cases = [
            ("case-a", vec![1, 2, 3], 17, "alpha"),
            ("case-b", vec![1, 2, 4], 18, "beta"),
        ];
        let request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "verified-request".to_string(),
            model_id: "model".to_string(),
            media: Vec::new(),
            cases: cases
                .iter()
                .map(|(case_id, prompt_tokens, seed, _)| GenerationCase {
                    case_id: (*case_id).to_string(),
                    input: GenerationInput::Completion {
                        prompts: vec![CompletionPrompt::Tokens {
                            token_ids: prompt_tokens.clone(),
                        }],
                    },
                    sampling: SamplingConfig {
                        seed: *seed,
                        max_tokens: 4,
                        ..SamplingConfig::default()
                    },
                    cached_prefix: None,
                })
                .collect(),
        };
        let outputs = cases
            .iter()
            .enumerate()
            .map(
                |(index, (case_id, prompt_tokens, _, text))| GenerationOutput {
                    first_word_choice: None,
                    request_id: request.request_id.clone(),
                    branch_id: (*case_id).to_string(),
                    input_index: index,
                    model_id: request.model_id.clone(),
                    text: (*text).to_string(),
                    generated_token_ids: vec![100 + index as i32],
                    token_observations: None,
                    state: GenerationState::Completed,
                    finish_reason: "end_of_generation".to_string(),
                    metrics: GenerationMetrics {
                        prompt_tokens: prompt_tokens.len(),
                        completion_tokens: 1,
                        shared_prefix_tokens: 2,
                        duration_ms: 1,
                        first_token_ms: Some(1),
                        tokens_per_second: 1_000.0,
                        cache: GenerationCacheMetrics {
                            supplied_prefix_tokens: 0,
                            restored_prefix_tokens: 0,
                            replayed_prefix_tokens: 0,
                            batch_shared_prefix_tokens: 2,
                            resident_prefix_tokens: 0,
                        },
                    },
                    real_engine_invoked: true,
                    fake_fixture: false,
                    transport: NativeTransport::InProcess,
                },
            )
            .collect::<Vec<_>>();
        let mut events = Vec::new();
        for (index, (case_id, ..)) in cases.iter().enumerate() {
            events.push(GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: (*case_id).to_string(),
                sequence_id: index as i32,
                input_index: index,
                event_index: 0,
                event: GenerationEventKind::State {
                    state: GenerationState::Prefilling,
                },
            });
        }
        for (index, (case_id, ..)) in cases.iter().enumerate() {
            events.push(GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: (*case_id).to_string(),
                sequence_id: index as i32,
                input_index: index,
                event_index: 1,
                event: GenerationEventKind::State {
                    state: GenerationState::Generating,
                },
            });
        }
        for (index, (case_id, _, _, text)) in cases.iter().enumerate() {
            events.push(GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: (*case_id).to_string(),
                sequence_id: index as i32,
                input_index: index,
                event_index: 2,
                event: GenerationEventKind::Delta {
                    text: (*text).to_string(),
                },
            });
        }
        for (index, (case_id, ..)) in cases.iter().enumerate() {
            events.push(GenerationEvent {
                request_id: request.request_id.clone(),
                branch_id: (*case_id).to_string(),
                sequence_id: index as i32,
                input_index: index,
                event_index: 3,
                event: GenerationEventKind::State {
                    state: GenerationState::Completed,
                },
            });
        }
        (
            request,
            test_model_fingerprint("model"),
            outputs,
            vec![Some(900), Some(901)],
            events,
            vec!["alpha".to_string(), "beta".to_string()],
        )
    }

    fn is_test_eog_token(token_id: i32) -> bool {
        matches!(token_id, 900 | 901)
    }

    fn test_token_piece_traces(decoded: &[String]) -> Vec<TokenPieceTrace> {
        decoded
            .iter()
            .map(|text| {
                let mut trace = TokenPieceTrace::with_token_capacity(1);
                trace
                    .push_piece(text.as_bytes())
                    .expect("test piece fits the bounded trace");
                trace
            })
            .collect()
    }

    fn test_verified_generation() -> VerifiedGenerationBatch {
        let (request, model_fingerprint, outputs, terminal_sampled_token_ids, events, decoded) =
            seal_fixture();
        validate_verified_generation_batch(
            &request,
            &model_fingerprint,
            &outputs,
            &terminal_sampled_token_ids,
            &events,
            &decoded,
            is_test_eog_token,
        )
        .expect("test authority fixture must satisfy live invariants");
        let token_piece_traces = test_token_piece_traces(&decoded);
        VerifiedGenerationBatch {
            request,
            model_fingerprint,
            outputs,
            terminal_sampled_token_ids,
            events,
            token_piece_traces,
        }
    }

    fn verified_completion(verified: VerifiedGenerationBatch) -> GenerationCompletion {
        let VerifiedGenerationBatch {
            request,
            model_fingerprint,
            outputs,
            terminal_sampled_token_ids,
            events,
            token_piece_traces,
        } = verified;
        GenerationCompletion::verified(
            outputs,
            VerifiedGenerationEvidence {
                request,
                model_fingerprint,
                terminal_sampled_token_ids,
                events,
                token_piece_traces,
            },
        )
    }

    fn completed_generation_ticket(completion: GenerationCompletion) -> GenerationTicket {
        let (result_tx, result_rx) = bounded(1);
        result_tx
            .send(Ok(completion))
            .expect("test result receiver remains live");
        let (_event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let (control, lease) = test_generation_reservation("verified-request", &[]);
        drop(lease);
        GenerationTicket {
            request_id: "verified-request".to_string(),
            events: event_rx,
            result: result_rx,
            control,
        }
    }

    #[test]
    fn consuming_try_wait_pending_returns_ticket() {
        let (result_tx, result_rx) = bounded(1);
        let (_event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let (control, lease) = test_generation_reservation("pending-request", &["case"]);
        let ticket = GenerationTicket {
            request_id: "pending-request".to_string(),
            events: event_rx,
            result: result_rx,
            control,
        };

        let ticket = match ticket.try_wait().expect("pending poll is valid") {
            TryWaitOutcome::Pending(ticket) => ticket,
            TryWaitOutcome::Ready(_) => panic!("empty result channel cannot be ready"),
        };
        result_tx
            .send(Ok(GenerationCompletion::unverified(Vec::new())))
            .expect("pending ticket still owns its receiver");
        drop(lease);
        assert!(
            ticket
                .wait()
                .expect("returned ticket remains usable")
                .is_empty()
        );
    }

    #[test]
    fn consuming_try_wait_ready_returns_output() {
        let ticket = completed_generation_ticket(GenerationCompletion::unverified(Vec::new()));
        match ticket.try_wait().expect("completed poll is valid") {
            TryWaitOutcome::Ready(outputs) => assert!(outputs.is_empty()),
            TryWaitOutcome::Pending(_) => panic!("published result cannot remain pending"),
        }
    }

    #[test]
    fn generic_cancel_cancels_embedding() {
        let (handle, _command_rx, _speculative_rx) = test_admission_handle(
            ResidentModelStatus {
                model_id: "model".to_string(),
                model_path: PathBuf::new(),
                state: ModelRuntimeState::Ready,
                fingerprint: Some(test_model_fingerprint("model")),
                descriptor: None,
                active_sequences: 0,
                max_sequences: 4,
            },
            COMMAND_CAPACITY,
        );
        let cancellation = Arc::new(AtomicBool::new(false));
        let (_control, lease) = handle
            .inner
            .requests
            .reserve(
                "embedding-request",
                RequestClass::Embedding,
                RequestControls::Embedding {
                    cancellation: Arc::clone(&cancellation),
                },
            )
            .expect("embedding request reserves");

        assert_eq!(handle.cancel("embedding-request", None), 1);
        assert!(cancellation.load(Ordering::Acquire));
        assert_eq!(handle.cancel("embedding-request", Some("not-a-branch")), 0);
        drop(lease);
    }

    #[test]
    fn completed_ticket_drop_cannot_cancel_a_reused_request_identity() {
        let request_id = "reused-request".to_owned();
        let branch_id = "branch".to_owned();
        let old_cancel = Arc::new(AtomicBool::new(false));
        let old_reasoning = Arc::new(AtomicBool::new(false));
        let registry = Arc::new(RequestRegistry::new());
        let (old_control, old_lease) = registry
            .reserve(
                request_id.clone(),
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations: vec![(branch_id.clone(), Arc::clone(&old_cancel))],
                    reasoning_forces: vec![(branch_id.clone(), Arc::clone(&old_reasoning))],
                },
            )
            .expect("old request reserves");
        drop(old_lease);
        let (result_tx, result_rx) = bounded(1);
        result_tx
            .send(Ok(GenerationCompletion::unverified(Vec::new())))
            .expect("result receiver remains live");
        let (_event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let old_ticket = GenerationTicket {
            request_id: request_id.clone(),
            events: event_rx,
            result: result_rx,
            control: old_control,
        };

        let new_cancel = Arc::new(AtomicBool::new(false));
        let new_reasoning = Arc::new(AtomicBool::new(false));
        let (_new_control, _new_lease) = registry
            .reserve(
                request_id,
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations: vec![(branch_id.clone(), Arc::clone(&new_cancel))],
                    reasoning_forces: vec![(branch_id, Arc::clone(&new_reasoning))],
                },
            )
            .expect("new request reserves");
        drop(old_ticket);
        assert!(!new_cancel.load(Ordering::Acquire));
        assert!(!new_reasoning.load(Ordering::Acquire));
        assert_eq!(registry.active_count(), 1);
    }

    #[test]
    fn reported_binding_identity_matches_the_private_recipe_and_lock_pin() {
        assert_eq!(
            LLAMA_CPP_BINDING_REV,
            "ce39455a799de9e96e3cbd509dd117b3a6a55e9f"
        );
        assert_eq!(LLAMA_CPP_REV, "5f55650a78f92aff4d48d671423e888fac0469ff");
        let manifest = include_str!("../Cargo.toml");
        assert_eq!(
            manifest
                .lines()
                .filter(|line| line.starts_with("llama-cpp-2 = "))
                .filter(|line| line.contains("path = \"../llama-cpp-2\""))
                .count(),
            2
        );
        let pinned_sys_lines = manifest
            .lines()
            .filter(|line| {
                line.starts_with(&format!(
                    "llama-cpp-sys-2 = {{ version = \"={LLAMA_CPP_BINDING_VERSION}\""
                ))
            })
            .filter(|line| line.contains("git = "))
            .filter(|line| line.contains(&format!("rev = \"{LLAMA_CPP_BINDING_REV}\"")))
            .count();
        assert_eq!(pinned_sys_lines, 1);
        let wrapper_manifest = include_str!("../../llama-cpp-2/Cargo.toml");
        assert!(wrapper_manifest.contains(&format!("version = \"{LLAMA_CPP_BINDING_VERSION}\"")));
        assert_eq!(
            wrapper_manifest
                .lines()
                .filter(|line| line.starts_with("llama-cpp-sys-2 = "))
                .filter(|line| line.contains(&format!("rev = \"{LLAMA_CPP_BINDING_REV}\"")))
                .count(),
            2
        );
        assert_eq!(
            manifest
                .lines()
                .filter(|line| line.starts_with("llama-cpp-2 = "))
                .filter(|line| line.contains("features = [\"common\", \"sampler\", \"mtmd\"]"))
                .count(),
            1
        );
        assert_eq!(
            manifest
                .lines()
                .filter(|line| line.starts_with("llama-cpp-2 = "))
                .filter(|line| {
                    line.contains("features = [\"common\", \"sampler\", \"mtmd\", \"metal\"]")
                })
                .count(),
            1
        );

        let lock = include_str!("../../../../../Cargo.lock");
        let locked_source_suffix =
            format!("?rev={LLAMA_CPP_BINDING_REV}#{LLAMA_CPP_BINDING_REV}\"");
        assert_eq!(lock.matches(&locked_source_suffix).count(), 1);
        for package in ["llama-cpp-2", "llama-cpp-sys-2"] {
            let package_name = format!("name = \"{package}\"");
            let mut matching_blocks = lock
                .split("[[package]]")
                .filter(|block| block.lines().any(|line| line.trim_end() == package_name));
            let block = matching_blocks
                .next()
                .expect("binding package must be locked");
            assert!(matching_blocks.next().is_none());
            if package == "llama-cpp-2" {
                assert!(!block.contains("source = "));
            } else {
                assert!(block.contains("source = \"git+"));
                assert!(block.contains(&locked_source_suffix));
            }
        }

        let private_build_digest = LLAMA_NATIVE_BUILD_MANIFEST_SHA256;
        assert_eq!(private_build_digest.len(), 64);
        assert!(
            private_build_digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
        );

        let cpu_build = native_build_id_from_private_digest(private_build_digest, "cpu");
        assert_eq!(
            cpu_build,
            native_build_id_from_private_digest(private_build_digest, "cpu")
        );
        assert_ne!(
            cpu_build,
            native_build_id_from_private_digest(private_build_digest, "metal")
        );
        assert_ne!(
            cpu_build,
            native_build_id_from_private_digest(&"c".repeat(64), "cpu")
        );
        assert!(cpu_build.starts_with("llama-native-build-v3-"));
        assert_eq!(cpu_build.len(), "llama-native-build-v3-".len() + 64);
        assert_eq!(native_build_id("cpu"), cpu_build);
    }

    fn reviewed_embedding_binding_surface(context: &LlamaContext<'_>) {
        let _ = context.pooling_type();
        let _ = context.embeddings_ith(0);
        let _ = context.embeddings_seq_ith(0);
    }

    #[test]
    fn reviewed_embedding_surface_resolves_through_the_single_pinned_wrapper() {
        let _surface: fn(&LlamaContext<'_>) = reviewed_embedding_binding_surface;
        assert_eq!(
            llama_pooling(EmbeddingPooling::None),
            LlamaPoolingType::None
        );
        assert_eq!(
            llama_pooling(EmbeddingPooling::Mean),
            LlamaPoolingType::Mean
        );
        assert_eq!(llama_pooling(EmbeddingPooling::Cls), LlamaPoolingType::Cls);
        assert_eq!(
            llama_pooling(EmbeddingPooling::Last),
            LlamaPoolingType::Last
        );
        assert_eq!(
            llama_pooling(EmbeddingPooling::Rank),
            LlamaPoolingType::Rank
        );
        assert_eq!(
            resolved_embedding_pooling(LlamaPoolingType::Unspecified)
                .expect_err("unresolved pooling must fail closed")
                .code,
            NativeErrorCode::UnsupportedParameter
        );
    }

    #[test]
    fn verified_batch_invariants_bind_request_model_outputs_tokens_text_and_events() {
        let (request, fingerprint, outputs, terminal_ids, events, decoded) = seal_fixture();
        validate_verified_generation_batch(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
            is_test_eog_token,
        )
        .expect("coherent owner-worker evidence verifies");

        let expected_outputs = outputs.clone();
        let token_piece_traces = test_token_piece_traces(&decoded);
        let verified = VerifiedGenerationBatch {
            request,
            model_fingerprint: fingerprint,
            outputs,
            terminal_sampled_token_ids: terminal_ids,
            events,
            token_piece_traces,
        };
        assert_eq!(verified.request().request_id, "verified-request");
        assert_eq!(verified.model_fingerprint().model_id, "model");
        assert_eq!(verified.outputs(), expected_outputs);
        assert_eq!(
            verified.terminal_sampled_token_ids(),
            [Some(900), Some(901)]
        );
        assert_eq!(verified.events().len(), 8);
        assert_eq!(
            verified_completion(verified).into_outputs(),
            expected_outputs,
            "legacy consumption must preserve the exact baseline outputs"
        );
    }

    #[test]
    fn verified_batch_debug_redacts_prompts_outputs_stops_tokens_and_events() {
        let mut verified = test_verified_generation();
        verified.request.request_id = "safe-request-id".to_string();
        verified.request.cases[0].sampling.stop = vec!["PRIVATE_STOP_SENTINEL".to_string()];
        verified.request.cases[0].input = GenerationInput::Completion {
            prompts: vec![CompletionPrompt::Tokens {
                token_ids: vec![2_147_483_001],
            }],
        };
        verified.outputs[0].text = "PRIVATE_PROSE_SENTINEL".to_string();
        verified.events[2].event = GenerationEventKind::Delta {
            text: "PRIVATE_EVENT_SENTINEL".to_string(),
        };

        let debug = format!("{verified:?}");
        assert!(debug.contains("safe-request-id"));
        assert!(debug.contains("model_sha256"));
        for secret in [
            "PRIVATE_STOP_SENTINEL",
            "2147483001",
            "PRIVATE_PROSE_SENTINEL",
            "PRIVATE_EVENT_SENTINEL",
            "alpha",
            "beta",
        ] {
            assert!(!debug.contains(secret), "Debug leaked {secret}");
        }
    }

    #[test]
    fn verified_batch_rejects_every_tampered_trust_dimension() {
        let assert_rejected = |request: &GenerationBatchRequest,
                               fingerprint: &ModelFingerprint,
                               outputs: &[GenerationOutput],
                               terminal_ids: &[Option<i32>],
                               events: &[GenerationEvent],
                               decoded: &[String]| {
            let error = validate_verified_generation_batch(
                request,
                fingerprint,
                outputs,
                terminal_ids,
                events,
                decoded,
                is_test_eog_token,
            )
            .expect_err("tampered evidence must not mint authority");
            assert_eq!(error.code, NativeErrorCode::Internal);
        };

        let (request, mut fingerprint, outputs, terminal_ids, events, decoded) = seal_fixture();
        fingerprint.model_id = "other-model".to_string();
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (mut request, fingerprint, outputs, terminal_ids, events, decoded) = seal_fixture();
        request.cases[0].input = GenerationInput::Completion {
            prompts: vec![CompletionPrompt::Text {
                text: "caller text".to_string(),
                special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
            }],
        };
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs.swap(0, 1);
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].real_engine_invoked = false;
        outputs[0].fake_fixture = true;
        outputs[0].transport = NativeTransport::FakeFixture;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].generated_token_ids.push(999);
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, terminal_ids, events, mut decoded) = seal_fixture();
        decoded[0] = "tampered-token-decoding".to_string();
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].text = "different prose".to_string();
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, terminal_ids, mut events, decoded) = seal_fixture();
        events[4].request_id = "wrong-request".to_string();
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, terminal_ids, mut events, decoded) = seal_fixture();
        events[4].branch_id = "wrong-case".to_string();
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, terminal_ids, mut events, decoded) = seal_fixture();
        events[4].sequence_id = 1;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, terminal_ids, mut events, decoded) = seal_fixture();
        events[4].input_index = 99;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, terminal_ids, mut events, decoded) = seal_fixture();
        events[4].event_index = 9;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, terminal_ids, mut events, decoded) = seal_fixture();
        events.pop();
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, terminal_ids, mut events, decoded) = seal_fixture();
        events.push(events[6].clone());
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, mut events, decoded) = seal_fixture();
        outputs[0].state = GenerationState::Failed;
        events[6].event = GenerationEventKind::State {
            state: GenerationState::Failed,
        };
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, mut terminal_ids, events, decoded) = seal_fixture();
        terminal_ids[0] = None;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, mut terminal_ids, events, decoded) = seal_fixture();
        terminal_ids[0] = Some(123);
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, outputs, mut terminal_ids, events, decoded) = seal_fixture();
        terminal_ids.pop();
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].generated_token_ids[0] = 900;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].metrics.prompt_tokens += 1;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].metrics.shared_prefix_tokens += 1;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].metrics.cache.restored_prefix_tokens = 1;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].metrics.cache.supplied_prefix_tokens = 1;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (request, fingerprint, mut outputs, terminal_ids, events, decoded) = seal_fixture();
        outputs[0].metrics.cache.batch_shared_prefix_tokens += 1;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (mut request, fingerprint, outputs, terminal_ids, events, decoded) = seal_fixture();
        request.cases[0].sampling.max_tokens = 0;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (mut request, fingerprint, outputs, terminal_ids, events, decoded) = seal_fixture();
        request.cases[0].sampling.seed = u32::MAX;
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );

        let (mut request, fingerprint, outputs, terminal_ids, events, decoded) = seal_fixture();
        request.cases[0].cached_prefix = Some(SequenceStateBlob {
            storage_proof: None,
            cells: Vec::new(),
            sequence_id: 0,
            token_count: 1,
            bytes: (vec![1, 2, 3]).into(),
            token_ids: vec![1],
        });
        assert_rejected(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
        );
    }

    #[test]
    fn stop_sequences_span_pieces_and_choose_earliest_utf8_boundary() {
        let stops = vec!["\nAssistant:".into(), "\nUser:".into(), String::new()];
        let mut text = "éclat\nUs".to_owned();
        assert!(!apply_stop_sequences(&mut text, &stops));
        text.push_str("er: invented turn\nAssistant: more");
        assert!(apply_stop_sequences(&mut text, &stops));
        assert_eq!(text, "éclat");
        let mut overlapping = "α界abc remainder".to_owned();
        assert!(apply_stop_sequences(
            &mut overlapping,
            &["abc".into(), "界ab".into(), "界".into()]
        ));
        assert_eq!(overlapping, "α");
        assert_eq!(stop_sequence_start("ordinary", &[String::new()]), None);
    }

    #[test]
    fn stop_sequence_final_flush_preserves_evidence_without_reopening_output() {
        let mut decoder = UTF_8.new_decoder();
        let mut text = decode_generated_utf8_piece(&mut decoder, b"answer<stop>\xe2", false)
            .expect("partial scalar is buffered");
        assert!(apply_stop_sequences(&mut text, &["<stop>".into()]));
        let residue = finalize_generated_text(&mut decoder, &mut text, true).expect("flush");
        assert_eq!(
            residue, "\u{fffd}",
            "raw decoder evidence remains observable"
        );
        assert_eq!(
            text, "answer",
            "no bytes after the stop enter authoritative output"
        );
    }

    #[test]
    fn verified_batch_requires_earliest_stop_prefix_and_published_projection() {
        let (mut request, fingerprint, mut outputs, mut terminal_ids, mut events, mut decoded) =
            seal_fixture();
        request.cases[0].sampling.stop = vec!["<stop>".to_string()];
        outputs[0].finish_reason = "stop_sequence".to_string();
        terminal_ids[0] = None;
        decoded[0] = "alpha<stop>trailing token content".to_string();
        events[4].event = GenerationEventKind::Delta {
            text: decoded[0].clone(),
        };
        validate_verified_generation_batch(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
            is_test_eog_token,
        )
        .expect("a delimiter and trailing bytes in one token have an exact output projection");

        request.cases[0].sampling.stop = vec!["<stop>".to_string(), "alpha".to_string()];
        assert!(
            validate_verified_generation_batch(
                &request,
                &fingerprint,
                &outputs,
                &terminal_ids,
                &events,
                &decoded,
                is_test_eog_token,
            )
            .is_err(),
            "a later configured delimiter cannot justify skipping an earlier boundary"
        );

        request.cases[0].sampling.stop = vec!["different".to_string()];
        let error = validate_verified_generation_batch(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
            is_test_eog_token,
        )
        .expect_err("a claimed stop projection without its configured delimiter must fail");
        assert_eq!(error.code, NativeErrorCode::Internal);
    }

    #[test]
    fn verified_terminal_sample_evidence_matches_each_non_eog_terminal() {
        let (mut request, fingerprint, mut outputs, mut terminal_ids, events, decoded) =
            seal_fixture();
        request.cases[0].sampling.max_tokens = 1;
        outputs[0].finish_reason = "max_tokens".to_string();
        terminal_ids[0] = None;
        validate_verified_generation_batch(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
            is_test_eog_token,
        )
        .expect("max-token termination has no separately sampled EOG token");

        let (request, fingerprint, mut outputs, mut terminal_ids, mut events, decoded) =
            seal_fixture();
        outputs[0].state = GenerationState::Cancelled;
        outputs[0].finish_reason = "cancelled".to_string();
        terminal_ids[0] = None;
        events[6].event = GenerationEventKind::State {
            state: GenerationState::Cancelled,
        };
        validate_verified_generation_batch(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
            is_test_eog_token,
        )
        .expect("cancelled termination has no separately sampled EOG token");
    }

    #[test]
    fn strict_seal_utf8_accepts_split_codepoints_and_rejects_incomplete_or_malformed_bytes() {
        let split_euro = vec![vec![0xe2], vec![0x82], vec![0xac]];
        assert_eq!(
            strict_verified_utf8(&split_euro).expect("split token pieces form canonical UTF-8"),
            "€"
        );

        let incomplete = vec![vec![0xe2], vec![0x82]];
        assert_eq!(
            strict_verified_utf8(&incomplete)
                .expect_err("an incomplete final codepoint cannot receive authority")
                .code,
            NativeErrorCode::Internal
        );

        let malformed = vec![vec![b'a'], vec![0xff], vec![b'b']];
        assert_eq!(
            strict_verified_utf8(&malformed)
                .expect_err("malformed token bytes cannot receive authority")
                .code,
            NativeErrorCode::Internal
        );
    }

    #[test]
    fn token_piece_boundaries_match_token_count() {
        let mut trace = TokenPieceTrace::with_token_capacity(3);
        trace.push_piece(b"ab").expect("first piece");
        trace.push_piece(b"").expect("zero-byte piece");
        trace.push_piece(b"c").expect("third piece");

        trace
            .validate(3)
            .expect("three tokens have four boundaries");
        assert_eq!(trace.raw_piece_bytes(), b"abc");
        assert_eq!(trace.cumulative_boundaries(), [0, 2, 2, 3]);
        assert_eq!(
            trace.cumulative_boundaries().len(),
            4,
            "one terminal boundary follows every generated token"
        );
    }

    #[test]
    fn zero_byte_piece_is_representable() {
        let mut trace = TokenPieceTrace::with_token_capacity(1);
        trace.push_piece(&[]).expect("zero-byte piece is valid");

        trace
            .validate(1)
            .expect("equal adjacent boundaries are valid");
        assert!(trace.raw_piece_bytes().is_empty());
        assert_eq!(trace.cumulative_boundaries(), [0, 0]);
    }

    #[test]
    fn invalid_utf8_piece_is_preserved() {
        let mut trace = TokenPieceTrace::with_token_capacity(2);
        trace
            .push_piece(&[0xe2])
            .expect("incomplete leading byte is retained exactly");
        trace
            .push_piece(&[0x82, 0xac])
            .expect("continuation bytes are retained exactly");

        trace
            .validate(2)
            .expect("raw piece boundaries remain coherent");
        assert_eq!(trace.raw_piece_bytes(), [0xe2, 0x82, 0xac]);
        assert_eq!(trace.cumulative_boundaries(), [0, 1, 3]);
        assert_eq!(
            strict_verified_utf8_bytes(trace.raw_piece_bytes())
                .expect("the complete projection is canonical UTF-8"),
            "€"
        );
    }

    #[test]
    fn split_utf8_projection_reaches_verified_seal_validation() {
        let mut decoder = UTF_8.new_decoder();
        let first = decode_generated_utf8_piece(&mut decoder, &[0xe2], false)
            .expect("leading byte is buffered");
        let second = decode_generated_utf8_piece(&mut decoder, &[0x82, 0xac], false)
            .expect("continuation bytes complete the scalar");
        let final_piece = decode_generated_utf8_piece(&mut decoder, &[], true)
            .expect("complete decoder state finalizes cleanly");
        assert!(first.is_empty());
        assert_eq!(second, "€");
        assert!(final_piece.is_empty());

        let (request, fingerprint, mut outputs, terminal_ids, mut events, mut decoded) =
            seal_fixture();
        outputs[0].text = second.clone();
        outputs[0].generated_token_ids = vec![100, 101];
        outputs[0].metrics.completion_tokens = 2;
        events[4].event = GenerationEventKind::Delta {
            text: second.clone(),
        };
        decoded[0] = second;

        let mut trace = TokenPieceTrace::with_token_capacity(2);
        trace.push_piece(&[0xe2]).expect("first exact piece");
        trace.push_piece(&[0x82, 0xac]).expect("second exact piece");
        trace
            .validate(outputs[0].generated_token_ids.len())
            .expect("trace cardinality matches the sampled tokens");
        assert_eq!(
            strict_verified_utf8_bytes(trace.raw_piece_bytes()).expect("complete exact UTF-8"),
            decoded[0]
        );
        validate_verified_generation_batch(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &events,
            &decoded,
            is_test_eog_token,
        )
        .expect("live projection and exact trace agree at the seal validator");

        let mut traces = test_token_piece_traces(&decoded);
        traces[0] = trace;
        let verified = VerifiedGenerationBatch {
            request,
            model_fingerprint: fingerprint,
            outputs,
            terminal_sampled_token_ids: terminal_ids,
            events,
            token_piece_traces: traces,
        };
        assert_eq!(verified_completion(verified).into_outputs()[0].text, "€");
    }

    #[test]
    fn tampered_trace_cannot_verify() {
        let mut trace = TokenPieceTrace::with_token_capacity(2);
        trace.push_piece(b"a").expect("first piece");
        trace.push_piece(b"b").expect("second piece");
        trace.cumulative_boundaries[1] = 3;

        assert_eq!(
            trace
                .validate(2)
                .expect_err("an out-of-range, nonmonotonic boundary must fail")
                .code,
            NativeErrorCode::Internal
        );
    }

    #[test]
    fn generated_output_byte_accounting_accepts_the_ceiling_and_rejects_overflow() {
        assert_eq!(
            checked_generated_output_len(MAX_GENERATED_OUTPUT_BYTES - 3, 3)
                .expect("exact byte ceiling is admissible"),
            MAX_GENERATED_OUTPUT_BYTES
        );
        assert_eq!(
            checked_generated_output_len(MAX_GENERATED_OUTPUT_BYTES, 1)
                .expect_err("one byte over the ceiling must fail")
                .code,
            NativeErrorCode::MemoryBudgetExceeded
        );
        assert_eq!(
            checked_generated_output_len(usize::MAX, 1)
                .expect_err("host integer overflow must fail")
                .code,
            NativeErrorCode::MemoryBudgetExceeded
        );
    }

    #[test]
    fn only_exact_token_generate_batch_results_can_yield_a_seal() {
        let (request, _, outputs, _, _, _) = seal_fixture();
        assert!(is_exact_token_generation_batch(&request));
        assert!(is_sealable_generation_batch(
            &request,
            GenerationBatchAdmission::ExactBatch,
            false
        ));
        assert!(
            !is_sealable_generation_batch(&request, GenerationBatchAdmission::ExactBatch, true),
            "out-of-band reasoning intervention is not bound by the request and must remove authority"
        );
        assert!(
            !is_sealable_generation_batch(&request, GenerationBatchAdmission::Compatibility, false),
            "the compatibility wrapper must not mint exact batch authority"
        );

        let non_exact_inputs = [
            GenerationInput::Chat {
                messages: vec![ChatMessage {
                    role: ChatRole::User,
                    content: "not exact tokens".to_string(),
                }],
                template: ChatTemplateChoice::ModelDefault,
            },
            GenerationInput::Completion {
                prompts: vec![CompletionPrompt::Text {
                    text: "not exact tokens".to_string(),
                    special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
                }],
            },
            GenerationInput::FillInMiddle {
                prefix: "prefix".to_string(),
                suffix: "suffix".to_string(),
            },
        ];
        for input in non_exact_inputs {
            let mut non_exact = request.clone();
            non_exact.cases[0].input = input;
            assert!(!is_exact_token_generation_batch(&non_exact));
        }

        let mut cached = request.clone();
        cached.cases[0].cached_prefix = Some(SequenceStateBlob {
            storage_proof: None,
            cells: Vec::new(),
            sequence_id: 77,
            token_count: 1,
            bytes: (vec![0xde, 0xad, 0xbe, 0xef]).into(),
            token_ids: vec![1],
        });
        assert!(is_exact_token_generation_batch(&cached));
        assert!(
            !is_statically_sealable_generation_batch(&cached, GenerationBatchAdmission::ExactBatch),
            "publicly relabelable KV bytes must never enter strict authority"
        );

        let mut default_seed = request.clone();
        default_seed.cases[0].sampling.seed = u32::MAX;
        assert!(
            !is_statically_sealable_generation_batch(
                &default_seed,
                GenerationBatchAdmission::ExactBatch
            ),
            "llama.cpp's randomized default-seed sentinel is not an exact treatment"
        );

        let error = GenerationCompletion::unverified(outputs.clone())
            .into_verified()
            .expect_err("compatibility, shared-prefix, and multimodal results stay unverified");
        assert_eq!(error.code, NativeErrorCode::UnsupportedParameter);
        assert_eq!(
            GenerationCompletion::unverified(outputs.clone()).into_outputs(),
            outputs,
            "strict seal rejection must not change legacy cached-result delivery"
        );
    }

    #[test]
    fn statically_ineligible_legacy_batches_stream_without_internal_ledger_retention() {
        let (request, _, _, _, events, _) = seal_fixture();
        let statically_sealable = is_statically_sealable_generation_batch(
            &request,
            GenerationBatchAdmission::Compatibility,
        );
        assert!(!statically_sealable);
        let mut retained_events = statically_sealable.then(Vec::new);
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        let cancellations = [Arc::new(AtomicBool::new(false))];
        let reasoning_forces = [Arc::new(AtomicBool::new(false))];
        let mut unrecorded_control_used = false;
        let expected = events[0].clone();
        BatchSupervision {
            event_tx: &event_tx,
            retained_events: retained_events.as_mut(),
            retain_token_piece_traces: false,
            unrecorded_control_used: statically_sealable.then_some(&mut unrecorded_control_used),
            runtime_sample_trace: None,
            cancellations: &cancellations,
            reasoning_forces: &reasoning_forces,
        }
        .emit(expected.clone());

        assert!(retained_events.is_none());
        assert!(!unrecorded_control_used);
        assert_eq!(
            event_rx.try_recv().expect("legacy event remains visible"),
            expected
        );
    }

    #[test]
    fn failed_strict_precheck_does_not_allocate_an_authority_ledger() {
        let failure: NativeResult<()> = Err(NativeError::new(
            NativeErrorCode::ModelInvalid,
            "strict artifact binding unavailable",
        ));
        assert!(should_retain_authority_evidence(true, &Ok(())));
        assert!(!should_retain_authority_evidence(true, &failure));
        assert!(!should_retain_authority_evidence(false, &Ok(())));
        let retained_events =
            should_retain_authority_evidence(true, &failure).then(Vec::<GenerationEvent>::new);
        assert!(retained_events.is_none());
    }

    #[test]
    fn verified_wait_variants_return_authority_while_legacy_wait_discards_it() {
        let ticket = completed_generation_ticket(verified_completion(test_verified_generation()));
        let verified = ticket
            .wait_verified()
            .expect("blocking verified wait returns the opaque seal");
        assert_eq!(verified.request().request_id, "verified-request");

        let ticket = completed_generation_ticket(verified_completion(test_verified_generation()));
        let verified = require_ready(
            ticket
                .wait_verified_timeout(Duration::from_millis(1))
                .expect("timed verified wait returns the opaque seal"),
        )
        .expect("completed fixture cannot time out");
        assert_eq!(verified.outputs().len(), 2);

        let ticket = completed_generation_ticket(verified_completion(test_verified_generation()));
        let verified = match ticket
            .try_wait_verified()
            .expect("nonblocking verified wait is typed")
        {
            TryWaitOutcome::Ready(verified) => verified,
            TryWaitOutcome::Pending(_) => panic!("completed result cannot remain pending"),
        };
        assert_eq!(verified.events().len(), 8);

        let ticket = completed_generation_ticket(verified_completion(test_verified_generation()));
        let outputs = ticket
            .wait()
            .expect("legacy wait preserves outputs while consuming authority");
        assert_eq!(outputs.len(), 2);

        let (_, _, outputs, _, _, _) = seal_fixture();
        let ticket = completed_generation_ticket(GenerationCompletion::unverified(outputs));
        let error = ticket
            .wait_verified()
            .expect_err("unverified paths cannot satisfy a verified wait");
        assert_eq!(error.code, NativeErrorCode::UnsupportedParameter);
    }

    #[test]
    fn strict_authority_failures_never_poison_legacy_output_delivery() {
        let failures = [
            (
                NativeErrorCode::ModelInvalid,
                "strict artifact precheck failed",
            ),
            (NativeErrorCode::Internal, "strict UTF-8 validation failed"),
            (
                NativeErrorCode::ModelInvalid,
                "strict artifact postcheck failed",
            ),
            (
                NativeErrorCode::Internal,
                "strict authority mint validation failed",
            ),
        ];

        for (code, message) in failures {
            let (_, _, outputs, _, _, _) = seal_fixture();
            let expected = outputs.clone();
            let legacy = completed_generation_ticket(GenerationCompletion::authority_rejected(
                outputs,
                NativeError::new(code, message),
            ));
            assert_eq!(
                legacy
                    .wait()
                    .expect("authority rejection must not poison legacy output"),
                expected
            );

            let (_, _, outputs, _, _, _) = seal_fixture();
            let strict = completed_generation_ticket(GenerationCompletion::authority_rejected(
                outputs,
                NativeError::new(code, message),
            ));
            let error = strict
                .wait_verified()
                .expect_err("verified wait must preserve the exact authority failure");
            assert_eq!(error.code, code);
            assert_eq!(error.message, message);
        }
    }

    #[test]
    fn dropped_external_nonterminals_do_not_change_the_retained_seal_ledger() {
        let (request, fingerprint, outputs, terminal_ids, expected_events, decoded) =
            seal_fixture();
        let (event_tx, event_rx) = bounded(1);
        let cancellations = (0..request.cases.len())
            .map(|_| Arc::new(AtomicBool::new(false)))
            .collect::<Vec<_>>();
        let reasoning_forces = (0..request.cases.len())
            .map(|_| Arc::new(AtomicBool::new(false)))
            .collect::<Vec<_>>();
        let mut retained_events = Vec::new();
        {
            let mut supervision = BatchSupervision {
                event_tx: &event_tx,
                retained_events: Some(&mut retained_events),
                retain_token_piece_traces: true,
                unrecorded_control_used: None,
                runtime_sample_trace: None,
                cancellations: &cancellations,
                reasoning_forces: &reasoning_forces,
            };
            for event in expected_events.iter().cloned() {
                supervision.emit(event);
            }
        }
        assert_eq!(event_rx.try_iter().count(), 1);
        assert_eq!(retained_events, expected_events);
        validate_verified_generation_batch(
            &request,
            &fingerprint,
            &outputs,
            &terminal_ids,
            &retained_events,
            &decoded,
            is_test_eog_token,
        )
        .expect("external backpressure cannot weaken retained authority");
    }

    #[test]
    fn embedding_context_is_temporary_and_has_its_own_exact_fingerprint() {
        let mut config = NativeModelConfig::local(PathBuf::from("model.gguf"));
        config.batch_tokens = 64;
        config.max_sequences = 4;
        let generation_before = generation_context_params(&config, 2_048);
        let generation_before_fingerprints = context_fingerprints(&generation_before);
        assert!(!generation_before.embeddings());
        assert_eq!(
            generation_before.pooling_type(),
            LlamaPoolingType::Unspecified
        );

        let embedding = embedding_context_params(&config, 2_048, 7, EmbeddingPooling::Mean);
        assert!(embedding.embeddings());
        assert_eq!(embedding.pooling_type(), LlamaPoolingType::Mean);
        assert_eq!(embedding.n_batch(), 7);
        assert_eq!(embedding.n_seq_max(), 1);
        let execution =
            embedding_execution_fingerprint(&test_model_fingerprint("model"), &embedding);
        assert_eq!(execution.context_tokens, 2_048);
        assert_eq!(execution.batch_tokens, 7);
        assert_eq!(execution.max_sequences, 1);
        assert_ne!(execution.kv_layout_sha256, "e".repeat(64));

        let generation_after = generation_context_params(&config, 2_048);
        assert!(!generation_after.embeddings());
        assert_eq!(
            generation_after.pooling_type(),
            LlamaPoolingType::Unspecified
        );
        assert_eq!(
            context_fingerprints(&generation_after),
            generation_before_fingerprints
        );
    }

    #[test]
    fn embedding_normalization_is_row_local_and_fail_closed() {
        let mut values = vec![3.0, 4.0, 0.0, 0.0, 5.0, 12.0];
        apply_embedding_normalization(&mut values, 2, 3, EmbeddingNormalization::L2)
            .expect("nonzero finite rows normalize");
        assert!((values[0] - 0.6).abs() < 1.0e-6);
        assert!((values[1] - 0.8).abs() < 1.0e-6);
        assert!((values[4] - (5.0 / 13.0)).abs() < 1.0e-6);
        assert!((values[5] - (12.0 / 13.0)).abs() < 1.0e-6);
        for row in values.chunks_exact(3) {
            let norm = row.iter().map(|value| value * value).sum::<f32>().sqrt();
            assert!((norm - 1.0).abs() < 1.0e-6);
        }

        let mut unchanged = vec![1.0, 2.0];
        apply_embedding_normalization(&mut unchanged, 1, 2, EmbeddingNormalization::None)
            .expect("finite unnormalized rows remain valid");
        assert_eq!(unchanged, vec![1.0, 2.0]);

        let mut zero = vec![0.0, 0.0];
        let zero_error = apply_embedding_normalization(&mut zero, 1, 2, EmbeddingNormalization::L2)
            .expect_err("zero-norm rows must fail");
        assert_eq!(zero_error.code, NativeErrorCode::ModelInvalid);

        let mut non_finite = vec![f32::NAN];
        let finite_error =
            apply_embedding_normalization(&mut non_finite, 1, 1, EmbeddingNormalization::None)
                .expect_err("non-finite model outputs must fail");
        assert_eq!(finite_error.code, NativeErrorCode::ModelInvalid);
    }

    #[test]
    fn embedding_cancellation_is_typed_and_ticket_scoped() {
        let cancellation = Arc::new(AtomicBool::new(false));
        check_embedding_cancellation(&cancellation).expect("unset cancellation permits work");
        let (_result_tx, result_rx) = bounded::<embedding_runtime::EmbeddingCompletion>(1);
        let (control, lease) =
            test_embedding_reservation("embedding-request", Arc::clone(&cancellation));
        drop(lease);
        let ticket = EmbeddingTicket {
            request_id: "embedding-request".to_string(),
            result: result_rx,
            control,
        };
        ticket.cancel();
        assert!(cancellation.load(Ordering::Acquire));
        assert_eq!(
            check_embedding_cancellation(&cancellation)
                .expect_err("set cancellation must stop work")
                .code,
            NativeErrorCode::Cancelled
        );
    }

    #[test]
    fn queued_embedding_shutdown_has_one_cancelled_completion() {
        let request = embedding_request("model", vec![1, 2]);
        let admitted_request_sha256 = embedding_runtime::embedding_request_sha256(&request);
        let (result_tx, result_rx) = bounded(1);
        let cancellation = Arc::new(AtomicBool::new(false));
        let (_, request_lease) =
            test_embedding_reservation("embedding-request", Arc::clone(&cancellation));
        reject_queued_command(WorkerCommand::EmbedBatch {
            request,
            admitted_request_sha256,
            result: result_tx,
            cancellation: Arc::clone(&cancellation),
            request_lease,
        });
        assert!(cancellation.load(Ordering::Acquire));
        let completion = result_rx.recv().expect("one shutdown completion");
        assert_eq!(
            completion.terminal(),
            embedding_runtime::EmbeddingCompletionTerminal::Cancelled
        );
        assert_eq!(
            completion
                .into_output()
                .expect_err("queued shutdown cannot publish values")
                .code,
            NativeErrorCode::Cancelled
        );
        assert!(result_rx.try_recv().is_err());
    }

    #[test]
    fn duplicate_embedding_request_id_fails_before_queue_admission() {
        let (command_tx, command_rx) = bounded(COMMAND_CAPACITY);
        let (shutdown_tx, _shutdown_rx) = bounded(1);
        let requests = Arc::new(RequestRegistry::new());
        let (_control, _lease) = requests
            .reserve(
                "embedding-request",
                RequestClass::Embedding,
                RequestControls::Embedding {
                    cancellation: Arc::new(AtomicBool::new(false)),
                },
            )
            .expect("existing embedding request reserves");
        let handle = NativeModelHandle {
            inner: Arc::new(NativeModelInner {
                worker_identity: Arc::new(WorkerIdentity::default()),
                worker_id: "embedding-duplicate-test-worker".to_owned(),
                command_tx,
                speculative_tx: bounded(SPECULATIVE_COMMAND_CAPACITY).0,
                shutdown_tx,
                closing: AtomicBool::new(false),
                admission: Arc::new(Mutex::new(())),
                speculative_admission: Arc::new(SpeculativeAdmission::new(Arc::new(
                    SystemAdmissionClock::default(),
                ))),
                requests,
                status: Arc::new(RwLock::new(ResidentModelStatus {
                    model_id: "model".to_string(),
                    model_path: PathBuf::new(),
                    state: ModelRuntimeState::Ready,
                    fingerprint: Some(test_model_fingerprint("model")),
                    descriptor: None,
                    active_sequences: 0,
                    max_sequences: 4,
                })),
            }),
        };
        let error = handle
            .embed_batch(embedding_request("model", vec![1]))
            .expect_err("duplicate embedding IDs fail before queueing");
        assert_eq!(error.code, NativeErrorCode::DuplicateActiveRequest);
        assert!(command_rx.try_recv().is_err());
    }

    #[test]
    fn dropped_embedding_ticket_keeps_request_id_reserved_until_executor_terminal() {
        let fingerprint = test_model_fingerprint("model");
        let status = ResidentModelStatus {
            model_id: "model".to_owned(),
            model_path: PathBuf::new(),
            state: ModelRuntimeState::Ready,
            fingerprint: Some(fingerprint),
            descriptor: None,
            active_sequences: 0,
            max_sequences: 4,
        };
        let (handle, command_rx, _speculative_rx) = test_admission_handle(status, COMMAND_CAPACITY);
        let request = embedding_request("model", vec![1]);

        let ticket = handle
            .embed_batch(request.clone())
            .expect("first embedding request is admitted");
        drop(ticket);
        assert_eq!(handle.inner.requests.active_count(), 1);
        assert_eq!(
            handle
                .embed_batch(request.clone())
                .expect_err("ticket drop cannot release executor identity")
                .code,
            NativeErrorCode::DuplicateActiveRequest
        );

        reject_queued_command(command_rx.recv().expect("executor owns queued embedding"));
        assert_eq!(handle.inner.requests.active_count(), 0);

        let retry = handle
            .embed_batch(request)
            .expect("embedding identity is reusable after terminal");
        reject_queued_command(command_rx.recv().expect("retry embedding command"));
        drop(retry);
        assert_eq!(handle.inner.requests.active_count(), 0);
    }

    #[test]
    fn queue_full_releases_unstarted_request_reservation() {
        let status = ResidentModelStatus {
            model_id: "model".to_owned(),
            model_path: PathBuf::new(),
            state: ModelRuntimeState::Ready,
            fingerprint: Some(test_model_fingerprint("model")),
            descriptor: None,
            active_sequences: 0,
            max_sequences: 4,
        };
        let (handle, _command_rx, _speculative_rx) = test_admission_handle(status, 0);
        let error = handle
            .embed_batch(embedding_request("model", vec![1]))
            .expect_err("zero-capacity queue rejects without a waiting worker");
        assert_eq!(error.code, NativeErrorCode::QueueFull);
        assert_eq!(handle.inner.requests.active_count(), 0);
    }

    #[test]
    fn stale_embedding_ticket_cannot_remove_or_cancel_reused_identity() {
        let old = Arc::new(AtomicBool::new(false));
        let (old_control, old_lease) =
            test_embedding_reservation("embedding-request", Arc::clone(&old));
        drop(old_lease);
        let (_result_tx, result_rx) = bounded::<embedding_runtime::EmbeddingCompletion>(1);
        let ticket = EmbeddingTicket {
            request_id: "embedding-request".to_string(),
            result: result_rx,
            control: old_control,
        };
        let replacement = Arc::new(AtomicBool::new(false));
        let replacement_registry = Arc::new(RequestRegistry::new());
        let (_replacement_control, _replacement_lease) = replacement_registry
            .reserve(
                "embedding-request",
                RequestClass::Embedding,
                RequestControls::Embedding {
                    cancellation: Arc::clone(&replacement),
                },
            )
            .expect("replacement request reserves");
        drop(ticket);
        assert!(!replacement.load(Ordering::Acquire));
        assert_eq!(replacement_registry.active_count(), 1);
    }

    #[test]
    fn embedding_request_requires_the_ready_matching_resident_model() {
        let request = embedding_request("other-model", vec![1]);
        let ready = ResidentModelStatus {
            model_id: "model".to_string(),
            model_path: PathBuf::from("model.gguf"),
            state: ModelRuntimeState::Ready,
            fingerprint: Some(test_model_fingerprint("model")),
            descriptor: None,
            active_sequences: 0,
            max_sequences: 1,
        };
        let mismatch = validate_embedding_batch_request(&request, &ready)
            .expect_err("a different model ID must fail admission");
        assert_eq!(mismatch.code, NativeErrorCode::ModelNotLoaded);

        let mut not_ready = ready;
        not_ready.state = ModelRuntimeState::Stopped;
        let request = embedding_request("model", vec![1]);
        let state_error = validate_embedding_batch_request(&request, &not_ready)
            .expect_err("a stopped model must fail admission");
        assert_eq!(state_error.code, NativeErrorCode::ModelNotLoaded);
    }

    #[test]
    fn embedding_token_ids_must_fit_the_live_vocabulary() {
        let request = embedding_request("model", vec![0, 9]);
        validate_embedding_token_ids_in_vocab(10, &request)
            .expect("upper-exclusive vocabulary range accepts its last token");

        let request = embedding_request("model", vec![10]);
        let range_error = validate_embedding_token_ids_in_vocab(10, &request)
            .expect_err("a token equal to vocabulary size must fail");
        assert_eq!(range_error.code, NativeErrorCode::InvalidConfig);
        assert!(range_error.message.contains("token ID 10"));

        let empty_vocab_error = validate_embedding_token_ids_in_vocab(0, &request)
            .expect_err("an empty reported vocabulary must fail");
        assert_eq!(empty_vocab_error.code, NativeErrorCode::ModelInvalid);
    }

    #[test]
    fn embedding_value_budget_fails_before_context_creation_or_decode() {
        validate_embedding_output_budget([2, 3], EmbeddingPooling::None, 8)
            .expect("small unpooled outputs fit");
        validate_embedding_output_budget([usize::MAX], EmbeddingPooling::Mean, 8)
            .expect("pooled output size does not scale with token count");

        let oversized_rows = MAX_EMBEDDING_VALUES_PER_OUTPUT / 8 + 1;
        let output_error =
            validate_embedding_output_budget([oversized_rows], EmbeddingPooling::None, 8)
                .expect_err("an oversized per-token output must fail preflight");
        assert_eq!(output_error.code, NativeErrorCode::InvalidConfig);

        let rows_per_input = MAX_EMBEDDING_VALUES_PER_OUTPUT / 8;
        let batch_error =
            validate_embedding_output_budget([rows_per_input; 5], EmbeddingPooling::None, 8)
                .expect_err("an oversized aggregate batch must fail preflight");
        assert_eq!(batch_error.code, NativeErrorCode::InvalidConfig);

        let width_error = validate_embedding_output_budget(
            [1],
            EmbeddingPooling::Mean,
            MAX_EMBEDDING_DIMENSIONS as usize + 1,
        )
        .expect_err("an impossible model width must fail preflight");
        assert_eq!(width_error.code, NativeErrorCode::ModelInvalid);
    }

    #[test]
    fn reported_media_kinds_match_exact_mtmd_support() {
        assert_eq!(
            media_kinds_from_support(false, false),
            Vec::<MediaKind>::new()
        );
        assert_eq!(
            media_kinds_from_support(true, false),
            vec![MediaKind::Image]
        );
        assert_eq!(
            media_kinds_from_support(false, true),
            vec![MediaKind::Audio]
        );
        assert_eq!(
            media_kinds_from_support(true, true),
            vec![MediaKind::Image, MediaKind::Audio]
        );
    }

    #[test]
    fn declared_media_kind_must_be_supported() {
        assert!(
            validate_declared_media_kind("image-1", MediaKind::Image, &[MediaKind::Image]).is_ok()
        );
        let error = validate_declared_media_kind("audio-1", MediaKind::Audio, &[MediaKind::Image])
            .expect_err("unsupported declared media must fail before decoding");
        assert_eq!(error.code, NativeErrorCode::UnsupportedMedia);
        assert!(error.message.contains("audio-1"));
    }

    #[test]
    fn decoded_media_kind_must_match_the_declaration() {
        assert!(validate_decoded_media_kind("image-1", MediaKind::Image, false).is_ok());
        assert!(validate_decoded_media_kind("audio-1", MediaKind::Audio, true).is_ok());

        let image_error = validate_decoded_media_kind("image-2", MediaKind::Image, true)
            .expect_err("audio decoded from declared image must fail");
        assert_eq!(image_error.code, NativeErrorCode::UnsupportedMedia);

        let audio_error = validate_decoded_media_kind("audio-2", MediaKind::Audio, false)
            .expect_err("image decoded from declared audio must fail");
        assert_eq!(audio_error.code, NativeErrorCode::UnsupportedMedia);
    }

    use std::path::PathBuf;

    #[test]
    fn missing_model_is_typed_before_binding_initialization() {
        let error = NativeModelOwner::load(NativeModelConfig::local(PathBuf::from(
            "/missing/model.gguf",
        )))
        .expect_err("missing models must fail");
        assert_eq!(error.code, NativeErrorCode::ModelMissing);
    }

    #[cfg(windows)]
    #[test]
    fn windows_preserves_legacy_load_but_refuses_strict_artifact_authority() {
        let directory = TestArtifactDirectory::new("windows-legacy-only");
        let configured_path = directory.join("model.gguf");
        std::fs::write(&configured_path, b"model").expect("write model artifact");
        let guard = ModelArtifactGuard::open(&configured_path, "model", None, None)
            .expect("Windows deny-sharing still supports legacy model loading");
        assert_eq!(guard.load_path, configured_path);
        let error = guard
            .verify_strict_unchanged()
            .expect_err("Windows lacks a reviewed handle-derived reopen identity");
        assert_eq!(error.code, NativeErrorCode::ModelInvalid);
        assert!(
            error
                .message
                .contains("cannot support strict generation authority")
        );
    }

    #[cfg(unix)]
    #[test]
    fn pinned_artifact_handle_defeats_path_rename_swap_and_invalidates_strict_authority() {
        let directory = TestArtifactDirectory::new("path-swap");
        let configured_path = directory.join("model.gguf");
        let displaced_path = directory.join("original.gguf");
        let replacement_path = directory.join("replacement.gguf");
        std::fs::write(&configured_path, b"model-a").expect("write original artifact");
        std::fs::write(&replacement_path, b"model-b").expect("write replacement artifact");

        let guard = ModelArtifactGuard::open(&configured_path, "model", None, None)
            .expect("regular local files support a pinned guarded open");
        guard
            .verify_strict_unchanged()
            .expect("unchanged held artifact verifies");
        assert_ne!(guard.load_path, configured_path);

        std::fs::rename(&configured_path, &displaced_path).expect("rename held inode away");
        std::fs::rename(&replacement_path, &configured_path).expect("replace configured path");

        assert_eq!(
            std::fs::read(&guard.load_path).expect("pinned descriptor path remains readable"),
            b"model-a",
            "llama.cpp's pinned reopen path must still name the originally opened inode"
        );
        let error = guard
            .verify_strict_unchanged()
            .expect_err("a configured-path identity swap must revoke strict authority");
        assert_eq!(error.code, NativeErrorCode::ModelInvalid);
    }

    #[cfg(unix)]
    #[test]
    fn held_artifact_metadata_detects_same_inode_in_place_mutation() {
        use std::io::{Seek as _, SeekFrom, Write as _};

        let directory = TestArtifactDirectory::new("in-place-change");
        let configured_path = directory.join("model.gguf");
        std::fs::write(&configured_path, b"alpha").expect("write original artifact");
        let guard = ModelArtifactGuard::open(&configured_path, "model", None, None)
            .expect("regular local files support a pinned guarded open");
        let payload_bytes_read = guard.payload_bytes_read();

        // Unix flock is intentionally advisory. This writer does not cooperate,
        // demonstrating that immutable identity/mutation metadata, not the lock
        // alone, closes the ordinary same-user mutation path.
        let mut writer = std::fs::OpenOptions::new()
            .write(true)
            .open(&configured_path)
            .expect("an uncooperative same-user writer can ignore advisory flock");
        writer
            .seek(SeekFrom::Start(0))
            .expect("seek mutable test file");
        writer
            .write_all(b"omega")
            .expect("mutate bytes without changing file length");
        writer.sync_all().expect("flush mutation");

        let error = guard
            .verify_strict_unchanged()
            .expect_err("same-inode content mutation must revoke strict authority");
        assert_eq!(error.code, NativeErrorCode::ModelInvalid);
        assert_eq!(guard.payload_bytes_read(), payload_bytes_read);
    }

    #[cfg(unix)]
    #[test]
    fn strict_pre_post_artifact_checks_read_no_payload_after_initial_hash() {
        let directory = TestArtifactDirectory::new("metadata-only-verification");
        let configured_path = directory.join("model.gguf");
        std::fs::write(&configured_path, b"immutable model bytes").expect("write artifact");
        let guard = ModelArtifactGuard::open(&configured_path, "model", None, None)
            .expect("regular local files support guarded verification");
        let after_initial_hash = guard.payload_bytes_read();
        assert_eq!(after_initial_hash, 21);

        guard
            .verify_strict_unchanged()
            .expect("strict precheck accepts unchanged metadata");
        guard
            .verify_strict_unchanged()
            .expect("strict postcheck accepts unchanged metadata");
        assert_eq!(
            guard.payload_bytes_read(),
            after_initial_hash,
            "strict generation-bound checks must not reread model payload bytes"
        );
    }

    #[test]
    fn caller_expected_artifact_hash_fails_before_model_load() {
        let directory = TestArtifactDirectory::new("expected-hash");
        let configured_path = directory.join("model.gguf");
        std::fs::write(&configured_path, b"artifact").expect("write artifact");
        let wrong_sha256 = "0".repeat(64);
        let error = ModelArtifactGuard::open(&configured_path, "model", Some(&wrong_sha256), None)
            .expect_err("trusted expected digest must reject different bytes");
        assert_eq!(error.code, NativeErrorCode::ModelInvalid);
        assert!(error.message.contains("expected"));
    }

    #[cfg(unix)]
    #[test]
    fn verified_file_identity_reuses_digest_without_rereading_payload() {
        let directory = TestArtifactDirectory::new("verified-identity-cache");
        let configured_path = directory.join("model.gguf");
        std::fs::write(&configured_path, b"artifact bytes").expect("write artifact");
        let first = ModelArtifactGuard::open(&configured_path, "model", None, None)
            .expect("initial verification");
        let digest = first.expected_sha256.clone();
        let identity = artifact_file_identity(&first.initial_state);
        drop(first);

        let reused =
            ModelArtifactGuard::open(&configured_path, "model", Some(&digest), Some(&identity))
                .expect("unchanged verified identity");
        assert_eq!(reused.expected_sha256, digest);
        assert_eq!(reused.payload_bytes_read(), 0);
    }

    #[cfg(unix)]
    #[test]
    fn acquisition_file_identity_skips_the_native_payload_scan() {
        let directory = TestArtifactDirectory::new("acquisition-identity");
        let path = directory.join("model.gguf");
        let bytes = b"acquired artifact bytes";
        std::fs::write(&path, bytes).expect("write acquired artifact");
        let acquired = File::open(&path).expect("open acquired artifact");
        let identity = model_artifact_file_identity(
            &acquired
                .metadata()
                .expect("read acquired artifact metadata"),
        );
        let digest = format!("{:x}", Sha256::digest(bytes));
        let loaded = ModelArtifactGuard::open(&path, "model", Some(&digest), Some(&identity))
            .expect("verify acquired artifact identity");
        assert_eq!(loaded.expected_sha256, digest);
        assert_eq!(
            loaded.payload_bytes_read(),
            0,
            "verified acquisition must not rescan model weights"
        );
    }

    #[cfg(unix)]
    #[test]
    fn changed_file_identity_forces_payload_reverification() {
        let directory = TestArtifactDirectory::new("stale-identity-cache");
        let configured_path = directory.join("model.gguf");
        std::fs::write(&configured_path, b"artifact-a").expect("write artifact");
        let first = ModelArtifactGuard::open(&configured_path, "model", None, None)
            .expect("initial verification");
        let digest = first.expected_sha256.clone();
        let identity = artifact_file_identity(&first.initial_state);
        drop(first);
        std::fs::write(&configured_path, b"artifact-bb").expect("replace artifact bytes");

        let error =
            ModelArtifactGuard::open(&configured_path, "model", Some(&digest), Some(&identity))
                .expect_err("stale identity must rehash and reject an expected-digest mismatch");
        assert_eq!(error.code, NativeErrorCode::ModelInvalid);
        assert!(error.message.contains("expected"));
    }

    #[cfg(unix)]
    #[test]
    fn changed_file_identity_rehashes_same_content_and_accepts_expected_digest() {
        let directory = TestArtifactDirectory::new("same-content-new-identity");
        let configured_path = directory.join("model.gguf");
        let replacement_path = directory.join("replacement.gguf");
        let bytes = b"same verified artifact";
        std::fs::write(&configured_path, bytes).expect("write artifact");
        let first = ModelArtifactGuard::open(&configured_path, "model", None, None)
            .expect("initial verification");
        let digest = first.expected_sha256.clone();
        let identity = artifact_file_identity(&first.initial_state);
        drop(first);
        std::fs::write(&replacement_path, bytes).expect("write replacement");
        std::fs::rename(&replacement_path, &configured_path).expect("replace inode");
        let replacement = File::open(&configured_path).expect("open replacement");
        let replacement_state = artifact_file_state(&replacement.metadata().expect("metadata"));
        assert_ne!(artifact_file_identity(&replacement_state), identity);

        let refreshed =
            ModelArtifactGuard::open(&configured_path, "model", Some(&digest), Some(&identity))
                .expect("same content remains valid after identity-triggered rehash");
        assert_eq!(refreshed.expected_sha256, digest);
        assert_eq!(refreshed.payload_bytes_read(), bytes.len() as u64);
    }

    #[test]
    fn expected_artifact_hash_configuration_is_canonical_and_projector_scoped() {
        let directory = TestArtifactDirectory::new("hash-config");
        let configured_path = directory.join("model.gguf");
        std::fs::write(&configured_path, b"artifact").expect("write artifact");
        let mut config = NativeModelConfig::local(configured_path);
        config.expected_model_sha256 = Some("A".repeat(64));
        let error = validate_config(&config).expect_err("uppercase digest is noncanonical");
        assert_eq!(error.code, NativeErrorCode::InvalidConfig);

        config.expected_model_sha256 = Some("a".repeat(64));
        config.expected_mmproj_sha256 = Some("b".repeat(64));
        let error = validate_config(&config)
            .expect_err("a projector digest without a projector path is ambiguous");
        assert_eq!(error.code, NativeErrorCode::InvalidConfig);
    }

    #[test]
    fn native_config_recognizes_gguf_content_instead_of_trusting_the_file_name() {
        let directory = TestArtifactDirectory::new("gguf-content-validation");
        let extensionless = directory.join("content-addressed-model");
        std::fs::write(&extensionless, b"GGUF").expect("write extensionless GGUF fixture");
        validate_config(&NativeModelConfig::local(extensionless))
            .expect("extensionless GGUF content is valid");

        let uppercase = directory.join("model.GGUF");
        std::fs::write(&uppercase, b"GGUF").expect("write uppercase GGUF fixture");
        validate_config(&NativeModelConfig::local(uppercase))
            .expect("uppercase extension does not hide valid GGUF content");

        let false_name = directory.join("not-a-model.gguf");
        std::fs::write(&false_name, b"nope").expect("write false GGUF fixture");
        let error = validate_config(&NativeModelConfig::local(false_name))
            .expect_err("a .gguf suffix cannot replace the GGUF header");
        assert_eq!(error.code, NativeErrorCode::ModelInvalid);
    }

    #[test]
    fn reasoning_force_only_targets_an_unclosed_reasoning_block() {
        assert_eq!(active_reasoning_end_marker("plain answer"), None);
        assert_eq!(
            active_reasoning_end_marker("<think>working"),
            Some("</think>")
        );
        assert_eq!(
            active_reasoning_end_marker("<think>done</think>answer"),
            None
        );
        assert_eq!(
            active_reasoning_end_marker(
                "<<<reasoning_content_start>>>working<<<reasoning_content_end>>>answer \
                 <<<reasoning_content_start>>>more"
            ),
            Some("<<<reasoning_content_end>>>")
        );
    }

    #[test]
    fn reasoning_force_registry_is_separate_and_branch_scoped() {
        let first = Arc::new(AtomicBool::new(false));
        let second = Arc::new(AtomicBool::new(false));
        let registry = Arc::new(RequestRegistry::new());
        let (control, _lease) = registry
            .reserve(
                "request",
                RequestClass::Generation,
                RequestControls::Generation {
                    cancellations: Vec::new(),
                    reasoning_forces: vec![
                        ("first".to_owned(), Arc::clone(&first)),
                        ("second".to_owned(), Arc::clone(&second)),
                    ],
                },
            )
            .expect("request reserves");
        assert!(control.force_reasoning_exit("first"));
        assert!(first.load(Ordering::Acquire));
        assert!(!second.load(Ordering::Acquire));
    }

    #[test]
    fn native_parallelism_is_bounded() {
        let mut config = NativeModelConfig::local(PathBuf::from("model.gguf"));
        config.max_sequences = MAX_PARALLEL_SEQUENCES + 1;
        let error = validate_config(&config).expect_err("excess sequences must fail");
        assert_eq!(error.code, NativeErrorCode::InvalidConfig);
    }

    fn test_status(max_sequences: u32) -> ResidentModelStatus {
        ResidentModelStatus {
            model_id: "model".to_string(),
            model_path: PathBuf::from("model.gguf"),
            state: ModelRuntimeState::Ready,
            fingerprint: None,
            descriptor: None,
            active_sequences: 0,
            max_sequences,
        }
    }

    fn completion_case(case_id: &str, seed: u32) -> GenerationCase {
        GenerationCase {
            case_id: case_id.to_string(),
            input: GenerationInput::Completion {
                prompts: vec![CompletionPrompt::Tokens {
                    token_ids: vec![1, 2, 3],
                }],
            },
            sampling: SamplingConfig {
                seed,
                ..SamplingConfig::default()
            },
            cached_prefix: None,
        }
    }

    #[test]
    fn generation_cases_validate_independent_sampling_and_identity() {
        let request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "request".to_string(),
            model_id: "model".to_string(),
            media: Vec::new(),
            cases: vec![completion_case("first", 1), completion_case("second", 2)],
        };
        validate_generation_batch_request(&request, &test_status(2)).expect("valid ordered cases");
        assert_eq!(request.cases[0].sampling.seed, 1);
        assert_eq!(request.cases[1].sampling.seed, 2);

        let mut duplicate = request;
        duplicate.cases[1].case_id = "first".to_string();
        let error = validate_generation_batch_request(&duplicate, &test_status(2))
            .expect_err("duplicate case identities must fail");
        assert_eq!(error.code, NativeErrorCode::InvalidConfig);
    }

    #[test]
    fn first_word_policy_requires_explicit_seeds_and_cannot_claim_legacy_authority() {
        let mut request = GenerationBatchRequest {
            first_word_choices: Some(FirstWordChoicePolicy::DistinctV2),
            request_id: "word-choices".to_string(),
            model_id: "model".to_string(),
            media: Vec::new(),
            cases: vec![completion_case("first", 41), completion_case("second", 42)],
        };
        assert!(validate_generation_batch_request(&request, &test_status(4)).is_ok());
        assert!(!is_statically_sealable_generation_batch(
            &request,
            GenerationBatchAdmission::ExactBatch
        ));
        request.cases[0].sampling.seed = u32::MAX;
        assert_eq!(
            validate_generation_batch_request(&request, &test_status(4))
                .expect_err("random sentinel must fail")
                .code,
            NativeErrorCode::InvalidConfig
        );
        request.first_word_choices = None;
        assert!(
            validate_generation_batch_request(&request, &test_status(4)).is_ok(),
            "ordinary independent behavior is unchanged"
        );
    }

    #[test]
    fn exact_token_preflight_accounts_for_the_whole_batch_at_the_context_boundary() {
        let mut first = completion_case("first", 1);
        first.sampling.max_tokens = 6;
        let mut second = completion_case("second", 2);
        second.sampling.max_tokens = 6;
        let request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "request".to_string(),
            model_id: "model".to_string(),
            media: Vec::new(),
            cases: vec![first, second],
        };
        let budget = exact_token_batch_cell_budget(&request).expect("exact-token budget");
        assert_eq!(budget.required_cells(), 14);
        for case in &request.cases {
            let one_case = GenerationBatchRequest {
                first_word_choices: None,
                request_id: "single".to_string(),
                model_id: request.model_id.clone(),
                media: Vec::new(),
                cases: vec![case.clone()],
            };
            assert_eq!(
                exact_token_batch_cell_budget(&one_case)
                    .expect("one-case budget")
                    .required_cells(),
                8
            );
        }

        let mut fingerprint = test_model_fingerprint("model");
        fingerprint.context_tokens = 13;
        let mut status = test_status(2);
        status.fingerprint = Some(fingerprint.clone());
        let error = exact_token_budget_for_submission(&request, &status)
            .expect_err("aggregate batch must not pass on per-case admission");
        assert_eq!(error.code, NativeErrorCode::PromptTooLarge);
        assert!(error.message.contains("requires 14 KV cells"));

        fingerprint.context_tokens = 14;
        status.fingerprint = Some(fingerprint);
        assert_eq!(
            exact_token_budget_for_submission(&request, &status)
                .expect("exact boundary fits")
                .expect("exact-token request")
                .required_cells(),
            14
        );
    }

    #[test]
    fn public_exact_token_budget_matches_execution_prefix_and_cell_values() {
        let mut first = completion_case("first", 1);
        first.sampling.max_tokens = 1;
        let mut second = completion_case("second", 2);
        second.input = GenerationInput::Completion {
            prompts: vec![CompletionPrompt::Tokens {
                token_ids: vec![1, 2, 4, 5],
            }],
        };
        second.sampling.max_tokens = 3;
        let request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "request".to_string(),
            model_id: "model".to_string(),
            media: Vec::new(),
            cases: vec![first, second],
        };
        let budget = exact_token_batch_cell_budget(&request).expect("exact-token budget");
        let normalized = SharedPrefixBatchRequest {
            request_id: request.request_id.clone(),
            model_id: request.model_id.clone(),
            common_messages: Vec::new(),
            chat_template: ChatTemplateChoice::ModelDefault,
            branches: request
                .cases
                .iter()
                .map(|case| BranchRequest {
                    branch_id: case.case_id.clone(),
                    label: case.case_id.clone(),
                    instruction: String::new(),
                    sampling: case.sampling.clone(),
                    messages: Vec::new(),
                    cached_prefix: None,
                })
                .collect(),
            cached_prefix: None,
        };
        let token_sets = request
            .cases
            .iter()
            .map(|case| {
                exact_generation_case_token_ids(case)
                    .expect("exact prompt")
                    .iter()
                    .copied()
                    .map(LlamaToken::new)
                    .collect::<Vec<_>>()
            })
            .collect::<Vec<_>>();
        let cached_states = vec![None, None];
        let mut prefix_lengths = vec![0, 0];
        let (shared_prefix, execution_cells) = exact_budget_execution_values(
            &budget,
            &normalized,
            &token_sets,
            &cached_states,
            &mut prefix_lengths,
        )
        .expect("execution accepts the public preflight budget");

        assert_eq!(shared_prefix, 2);
        assert_eq!(prefix_lengths, vec![2, 2]);
        assert_eq!(execution_cells as u64, budget.required_cells());
        assert_eq!(execution_cells, 7);
    }

    #[test]
    fn one_case_cannot_hide_multiple_completion_occurrences() {
        let mut case = completion_case("ambiguous", 1);
        case.input = GenerationInput::Completion {
            prompts: vec![
                CompletionPrompt::Tokens { token_ids: vec![1] },
                CompletionPrompt::Tokens { token_ids: vec![2] },
            ],
        };
        let request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "request".to_string(),
            model_id: "model".to_string(),
            media: Vec::new(),
            cases: vec![case],
        };
        let error = validate_generation_batch_request(&request, &test_status(1))
            .expect_err("one case must map to one output");
        assert_eq!(error.code, NativeErrorCode::InvalidConfig);
        assert!(error.message.contains("exactly one completion prompt"));
    }

    #[test]
    fn bounded_event_stream_reserves_one_terminal_for_every_case() {
        let request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "request".to_string(),
            model_id: "model".to_string(),
            media: Vec::new(),
            cases: (0..MAX_PARALLEL_SEQUENCES)
                .map(|index| completion_case(&format!("case-{index}"), index))
                .collect(),
        };
        let (event_tx, event_rx) = bounded(EVENT_CAPACITY);
        for index in 0..EVENT_CAPACITY * 2 {
            try_emit_nonterminal(
                &event_tx,
                GenerationEvent {
                    request_id: request.request_id.clone(),
                    branch_id: "case-0".to_string(),
                    sequence_id: 0,
                    input_index: 0,
                    event_index: index as u64,
                    event: GenerationEventKind::Delta {
                        text: "x".to_string(),
                    },
                },
            );
        }
        emit_failed_case_events(&event_tx, &request);

        let events = event_rx.try_iter().collect::<Vec<_>>();
        assert_eq!(events.len(), EVENT_CAPACITY);
        for case in &request.cases {
            let terminals = events
                .iter()
                .filter(|event| {
                    event.branch_id == case.case_id
                        && matches!(
                            event.event,
                            GenerationEventKind::State {
                                state: GenerationState::Failed
                            }
                        )
                })
                .count();
            assert_eq!(terminals, 1, "{} must have one terminal", case.case_id);
        }
    }

    #[test]
    fn inspected_capabilities_do_not_invent_probabilities_or_media_limits() {
        let capabilities = inspected_capabilities(true, 4, &[MediaKind::Image]);
        assert_eq!(
            capabilities.declaration,
            CapabilityDeclarationStatus::Inspected
        );
        assert!(capabilities.prompts.chat);
        assert!(capabilities.prompts.completion_token_ids);
        assert!(capabilities.prompts.fill_in_middle.is_none());
        assert!(capabilities.outputs.generated_token_ids);
        assert!(!capabilities.outputs.token_observations);
        assert!(capabilities.outputs.probability_stages.is_empty());
        assert!(capabilities.outputs.log_probability_stages.is_empty());
        assert!(capabilities.batches.per_case_sampling);
        assert!(capabilities.batches.per_case_cancellation);
        assert_eq!(capabilities.media.len(), 1);
        assert!(capabilities.media[0].accepted_mime_types.is_none());
        assert!(capabilities.media[0].max_bytes_per_object.is_none());
    }

    #[test]
    fn longest_prefix_is_token_exact() {
        let first = vec![LlamaToken::new(1), LlamaToken::new(2), LlamaToken::new(3)];
        let second = vec![LlamaToken::new(1), LlamaToken::new(2), LlamaToken::new(4)];
        assert_eq!(longest_common_prefix(&[first, second]), 2);
    }

    #[test]
    fn resident_prefix_reuse_is_token_exact_and_keeps_one_prompt_token_live() {
        let worker = Arc::new(WorkerIdentity::default());
        let fingerprint = test_model_fingerprint("resident-model");
        let binding = ResidentTextPrefixBinding::new(&fingerprint, &worker);
        let mut cache = ResidentTextPrefixCache::new(binding.clone());
        cache.commit(&binding, Some(5), Some(&vec![1, 2, 3, 4, 90]));
        let token_sets = vec![
            vec![1, 2, 3, 4, 5]
                .into_iter()
                .map(LlamaToken::new)
                .collect(),
            vec![1, 2, 3, 4, 6]
                .into_iter()
                .map(LlamaToken::new)
                .collect(),
        ];

        assert_eq!(cache.reusable_tokens(&binding, &token_sets), 4);

        let one_short_prompt = vec![vec![1, 2, 3].into_iter().map(LlamaToken::new).collect()];
        assert_eq!(cache.reusable_tokens(&binding, &one_short_prompt), 2);
    }

    #[test]
    fn resident_audio_prefix_reuse_is_token_exact_and_keeps_one_token_live() {
        let prefix = ResidentAudioTextPrefix {
            source_request_id: None,
            source_cell_count: 0,
            sequence_id: RESIDENT_AUDIO_TEXT_PREFIX_SEQUENCE,
            token_ids: vec![1, 2, 3, 4, 90],
            cells: vec![1, 2, 3, 4, 90]
                .into_iter()
                .map(MultimodalPrefixCell::Text)
                .collect(),
        };

        assert_eq!(prefix.reusable_tokens(&[1, 2, 3, 4, 5]), 4);
        assert_eq!(prefix.reusable_tokens(&[1, 2, 8, 4, 5]), 2);
        assert_eq!(prefix.reusable_tokens(&[1, 2, 3]), 2);
        assert_eq!(prefix.reusable_tokens(&[]), 0);
    }

    #[test]
    fn resident_prefix_binding_and_invalidation_fail_closed() {
        let worker = Arc::new(WorkerIdentity::default());
        let fingerprint = test_model_fingerprint("resident-model");
        let binding = ResidentTextPrefixBinding::new(&fingerprint, &worker);
        let mut cache = ResidentTextPrefixCache::new(binding.clone());
        cache.commit(&binding, Some(3), Some(&vec![1, 2, 3]));
        let tokens = vec![vec![1, 2, 4, 5].into_iter().map(LlamaToken::new).collect()];

        let mut other_fingerprint = fingerprint;
        other_fingerprint.kv_layout_sha256 = "f".repeat(64);
        let wrong_fingerprint = ResidentTextPrefixBinding::new(&other_fingerprint, &worker);
        assert_eq!(cache.reusable_tokens(&wrong_fingerprint, &tokens), 0);

        let other_worker = Arc::new(WorkerIdentity::default());
        let wrong_worker = ResidentTextPrefixBinding::new(&binding.fingerprint, &other_worker);
        assert_eq!(cache.reusable_tokens(&wrong_worker, &tokens), 0);

        cache.invalidate();
        assert_eq!(cache.reusable_tokens(&binding, &tokens), 0);
        cache.commit(&binding, Some(2), Some(&vec![1, 2, 3]));
        assert_eq!(cache.reusable_tokens(&binding, &tokens), 0);
    }

    #[test]
    fn resident_prefix_metrics_separate_prior_family_from_new_batch_work() {
        let first = implicit_text_cache_metrics(96, 0);
        assert_eq!(first.batch_shared_prefix_tokens, 96);
        assert_eq!(first.resident_prefix_tokens, 0);

        let second = implicit_text_cache_metrics(112, 80);
        assert_eq!(second.batch_shared_prefix_tokens, 32);
        assert_eq!(second.resident_prefix_tokens, 80);
        assert_eq!(second.supplied_prefix_tokens, 0);
        assert_eq!(second.restored_prefix_tokens, 0);
    }

    #[test]
    fn resident_prefix_preflight_excludes_exact_budget_and_multi_branch_saved_cache() {
        assert!(permits_resident_text_reuse(false, false));
        assert!(!permits_resident_text_reuse(true, false));
        assert!(!permits_resident_text_reuse(false, true));
        assert!(!permits_resident_text_reuse(true, true));
    }

    #[test]
    fn restored_resident_authority_requires_an_owned_native_import_to_sequence_zero() {
        let worker = Arc::new(WorkerIdentity::default());
        let binding = ResidentTextPrefixBinding::new(&test_model_fingerprint("restored"), &worker);
        let mut cache = ResidentTextPrefixCache::new(binding.clone());
        let saved = vec![1, 2, 3];
        let prompt = vec![vec![1, 2, 3, 4].into_iter().map(LlamaToken::new).collect()];
        for (sequence, kind) in [
            (0, SequenceRestoreKind::TokenReplay),
            (1, SequenceRestoreKind::NativeState),
        ] {
            cache.commit_restore(&binding, sequence, Some(&kind), Some(3), Some(&saved));
            assert_eq!(cache.reusable_tokens(&binding, &prompt), 0);
        }
        cache.commit_restore(
            &binding,
            0,
            Some(&SequenceRestoreKind::NativeState),
            Some(3),
            Some(&saved),
        );
        assert_eq!(cache.reusable_tokens(&binding, &prompt), 3);
        cache.invalidate();
        cache.commit_restore(&binding, 0, None, Some(3), Some(&saved));
        assert_eq!(cache.reusable_tokens(&binding, &prompt), 0);
    }

    #[test]
    fn gemma_family_uses_the_supported_named_template_when_embedded_jinja_is_too_new() {
        assert_eq!(fallback_chat_template_name("gemma4", ""), None);
        assert_eq!(fallback_chat_template_name("gemma3", ""), Some("gemma"));
        assert_eq!(
            fallback_chat_template_name("unknown", "{{ '<start_of_turn>' }}"),
            Some("gemma")
        );
        assert_eq!(fallback_chat_template_name("qwen2", "chatml"), None);
    }

    #[test]
    fn rejected_sequence_removal_never_decodes_replay_tokens() {
        let mut decoded = false;
        let error = replay_after_sequence_clear(false, || {
            decoded = true;
            Ok(())
        })
        .expect_err("native removal rejection");
        assert_eq!(error.code, NativeErrorCode::CacheIncompatible);
        assert!(!decoded);
        replay_after_sequence_clear(true, || {
            decoded = true;
            Ok(())
        })
        .expect("cleared sequence");
        assert!(decoded);
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH pointing to a real Gemma 4 GGUF; loads vocabulary only"]
    fn real_gemma4_control_token_retains_spelling_and_verifiable_output()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model lock");
        let path = std::env::var("MOM_LLAMA_MODEL_PATH")?;
        let params = LlamaModelParams::default()
            .with_vocab_only(true)
            .with_n_gpu_layers(0);
        let model = LlamaModel::load_from_file(backend()?, path, &params)?;
        use llama_cpp_2::token_type::LlamaTokenAttr;
        for (marker, attribute) in [
            ("<|turn>", LlamaTokenAttr::Control),
            ("<|channel>", LlamaTokenAttr::UserDefined),
        ] {
            let tokens = model.str_to_token(marker, AddBos::Never)?;
            assert_eq!(tokens.len(), 1, "Gemma marker must be one token: {marker}");
            let token = tokens[0];
            assert!(!model.is_eog_token(token));
            assert!(
                model.token_attr(token).contains(attribute),
                "token class for {marker}"
            );
            if attribute != LlamaTokenAttr::UserDefined {
                assert!(matches!(
                    model.token_to_piece_bytes(token, 512, false, None),
                    Err(llama_cpp_2::TokenToStringError::UnknownTokenType)
                ));
            }
            let bytes = generated_token_piece(&model, token)?;
            assert_eq!(bytes, marker.as_bytes());
            let mut decoder = UTF_8.new_decoder();
            let piece = decode_generated_utf8_piece(&mut decoder, &bytes, false)?;
            assert_eq!(piece, marker);
            assert_eq!(decode_verified_token_text(&model, &[token.0])?, marker);
        }
        let normal_tokens = model.str_to_token("Ordinary words.", AddBos::Never)?;
        let ids = normal_tokens
            .iter()
            .map(|token| token.0)
            .collect::<Vec<_>>();
        assert_eq!(decode_verified_token_text(&model, &ids)?, "Ordinary words.");
        Ok(())
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH and a real local GGUF"]
    fn real_saved_prefix_restores_live_replays_durable_and_rejects_context_change()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model lock");
        let mut config = NativeModelConfig::local(std::env::var("MOM_LLAMA_MODEL_PATH")?.into());
        config.device = NativeDevice::Cpu;
        config.context_tokens = 512;
        config.batch_tokens = 128;
        config.max_sequences = 2;
        let owner = NativeModelOwner::load(config.clone())?;
        let handle = owner.handle();
        let preparation = SharedPrefixBatchRequest {
            request_id: "saved-prefix-source".into(),
            model_id: config.model_id.clone(),
            common_messages: vec![ChatMessage {
                role: ChatRole::User,
                content: "Count one two three.".into(),
            }],
            branches: (0..2)
                .map(|i| BranchRequest {
                    branch_id: format!("branch-{i}"),
                    label: "Branch".into(),
                    instruction: "Continue.".into(),
                    sampling: SamplingConfig {
                        max_tokens: 1,
                        ..SamplingConfig::default()
                    },
                    messages: Vec::new(),
                    cached_prefix: None,
                })
                .collect(),
            chat_template: ChatTemplateChoice::ModelDefault,
            cached_prefix: None,
        };
        let initial_revision = handle.inspect_resident_conversation(None)?.revision;
        let resident_tokens = handle
            .prefill_resident_prefix_if_revision(preparation.clone(), initial_revision)?
            .expect("first resident prefix preparation is current");
        assert!(resident_tokens > 0);
        let after_first = handle.inspect_resident_conversation(None)?;
        assert!(after_first.revision > initial_revision);
        let reused_tokens = handle
            .prefill_resident_prefix_if_revision(preparation.clone(), after_first.revision)?
            .expect("resident prefix reuse is current");
        assert_eq!(reused_tokens, resident_tokens);
        assert_eq!(
            PREFIX_PREFILL_REUSED_TOKENS.load(Ordering::SeqCst),
            resident_tokens,
            "preparing an already resident prefix must not evaluate it again"
        );
        let after_reuse = handle.inspect_resident_conversation(None)?;
        let prefix = handle
            .prefill_shared_prefix_if_revision(preparation.clone(), after_reuse.revision)?
            .expect("explicit snapshot export is current");
        assert_eq!(prefix.token_count, resident_tokens);
        let before_stale = handle.inspect_resident_conversation(None)?;
        let before_stale_sequence = handle.snapshot_sequence(0)?;
        assert!(
            handle
                .prefill_resident_prefix_if_revision(preparation, initial_revision)?
                .is_none()
        );
        let after_stale = handle.inspect_resident_conversation(None)?;
        assert_eq!(after_stale.revision, before_stale.revision);
        assert_eq!(
            after_stale.committed_prefix_tokens,
            before_stale.committed_prefix_tokens
        );
        assert_eq!(
            handle.snapshot_sequence(0)?.token_ids,
            before_stale_sequence.token_ids,
            "stale prefill must not replace the currently resident sequence"
        );
        eprintln!(
            "resident preparation reused {resident_tokens} tokens without a supplied snapshot; explicit export followed at revision {}",
            before_stale.revision,
        );
        assert_eq!(
            handle.restore_sequence(prefix.clone(), 0)?,
            SequenceRestoreKind::NativeState
        );
        assert!(handle.has_reusable_sequence(&prefix));
        let compact = prefix
            .reconstruction()
            .sequence(prefix.token_ids.clone())
            .expect("reconstruction");
        assert_eq!(
            compact.bytes.len(),
            llama_native_types::SEQUENCE_STATE_HEADER_BYTES
        );
        assert!(Arc::ptr_eq(&prefix.bytes, &prefix.clone().bytes));
        assert_eq!(
            handle.restore_sequence(compact.clone(), 0)?,
            SequenceRestoreKind::TokenReplay
        );
        let serialized_live = serde_json::to_vec(&prefix)?;
        let spilled: SequenceStateBlob = serde_json::from_slice(&serialized_live)?;
        assert_eq!(
            handle.restore_sequence(spilled, 0)?,
            SequenceRestoreKind::NativeState
        );
        let mut altered = prefix.clone();
        Arc::make_mut(&mut altered.bytes).push(0xff);
        assert_eq!(
            handle.restore_sequence(altered, 0)?,
            SequenceRestoreKind::TokenReplay
        );
        let mut invalid = prefix.clone();
        invalid.token_ids[0] = i32::MAX;
        assert_eq!(
            handle
                .restore_sequence(invalid, 0)
                .expect_err("invalid token")
                .code,
            NativeErrorCode::CacheIncompatible
        );
        let family = |id: &str, state: &SequenceStateBlob| {
            let mut tokens = state.token_ids.clone();
            tokens.push(42);
            GenerationBatchRequest {
                first_word_choices: None,
                request_id: id.into(),
                model_id: config.model_id.clone(),
                media: Vec::new(),
                cases: vec![GenerationCase {
                    case_id: "case".into(),
                    input: GenerationInput::Completion {
                        prompts: vec![CompletionPrompt::Tokens { token_ids: tokens }],
                    },
                    sampling: SamplingConfig {
                        seed: 11,
                        temperature: 0.0,
                        max_tokens: 1,
                        ..SamplingConfig::default()
                    },
                    cached_prefix: Some(state.clone()),
                }],
            }
        };
        let mut late_invalid = family("late-invalid-prefix", &prefix);
        Arc::make_mut(
            &mut late_invalid.cases[0]
                .cached_prefix
                .as_mut()
                .expect("prefix")
                .bytes,
        )
        .push(0xff);
        let mut second = late_invalid.cases[0].clone();
        second.case_id = "late-invalid-case".into();
        // Change only the fingerprint envelope: token preflight remains valid.
        Arc::make_mut(&mut second.cached_prefix.as_mut().expect("prefix").bytes)[16] ^= 1;
        late_invalid.cases.push(second);
        let before_decodes = SAVED_PREFIX_REPLAY_DECODES.load(Ordering::SeqCst);
        let error = handle
            .generate_batch(late_invalid)?
            .wait()
            .expect_err("late incompatible prefix");
        assert_eq!(error.code, NativeErrorCode::CacheIncompatible);
        assert_eq!(
            SAVED_PREFIX_REPLAY_DECODES.load(Ordering::SeqCst),
            before_decodes,
            "an invalid later prefix must not cause an earlier prefix decode"
        );
        let live_output = handle
            .generate_batch(family("live-state", &prefix))?
            .wait()?;
        assert_eq!(
            live_output[0].metrics.cache.restored_prefix_tokens,
            prefix.token_count
        );
        assert_eq!(live_output[0].metrics.cache.replayed_prefix_tokens, 0);
        handle.restore_sequence(prefix.clone(), 0)?;
        handle.restore_sequence(prefix.clone(), 1)?;
        let mut preflight_invalid = prefix.clone();
        preflight_invalid.token_ids[0] = i32::MAX;
        handle
            .restore_sequence(preflight_invalid, 0)
            .expect_err("preflight invalid");
        assert_eq!(handle.snapshot_sequence(0)?.token_ids, prefix.token_ids);
        assert_eq!(handle.snapshot_sequence(1)?.token_ids, prefix.token_ids);
        let mut decode_failure = prefix.clone();
        *decode_failure.token_ids.last_mut().expect("tokens") = 42;
        FAIL_NEXT_REPLAY_AFTER_DECODE.store(true, Ordering::SeqCst);
        assert_eq!(
            handle
                .restore_sequence(decode_failure, 0)
                .expect_err("decode failure")
                .code,
            NativeErrorCode::DecodeFailed
        );
        assert!(
            handle.snapshot_sequence(0).is_err(),
            "failed restore cannot mint stale sequence metadata"
        );
        assert!(
            handle.snapshot_sequence(1).is_err(),
            "uncertain native mutation invalidates the whole context"
        );
        let mut persisted_prefix = prefix.clone();
        persisted_prefix.mark_authenticated_storage();
        assert_eq!(
            handle.restore_sequence(persisted_prefix, 0)?,
            SequenceRestoreKind::NativeState,
            "explicitly authenticated persisted state survives worker receipt invalidation"
        );
        assert_eq!(handle.snapshot_sequence(0)?.token_ids, prefix.token_ids);
        let serialized = serde_json::to_vec(&compact)?;
        let serialized_native = serde_json::to_vec(&prefix)?;
        owner.shutdown_joined()?;
        assert!(!handle.has_reusable_sequence(&prefix));
        drop(handle);
        let owner = NativeModelOwner::load(config.clone())?;
        let handle = owner.handle();
        let mut signed: SequenceStateBlob = serde_json::from_slice(&serialized_native)?;
        assert!(!signed.has_authenticated_storage_proof());
        signed.mark_authenticated_storage();
        assert_eq!(
            handle.restore_sequence(signed, 0)?,
            SequenceRestoreKind::NativeState,
            "authenticated native state must restore in a new model worker"
        );
        assert!(!handle.has_reusable_sequence(&prefix));
        let durable: SequenceStateBlob = serde_json::from_slice(&serialized)?;
        assert_eq!(
            handle.restore_sequence(durable.clone(), 0)?,
            SequenceRestoreKind::TokenReplay
        );
        let durable_output = handle
            .generate_batch(family("durable-state", &durable))?
            .wait()?;
        assert_eq!(durable_output[0].metrics.cache.restored_prefix_tokens, 0);
        assert_eq!(
            durable_output[0].metrics.cache.replayed_prefix_tokens,
            durable.token_count
        );
        assert_eq!(durable_output[0].metrics.shared_prefix_tokens, 0);
        assert_eq!(
            durable_output[0].generated_token_ids,
            live_output[0].generated_token_ids
        );
        handle.restore_sequence(durable.clone(), 0)?;
        let replayed = handle.snapshot_sequence(0)?;
        assert_eq!(replayed.token_ids, durable.token_ids);
        assert_eq!(
            handle.restore_sequence(replayed, 0)?,
            SequenceRestoreKind::NativeState
        );
        owner.shutdown_joined()?;
        drop(handle);
        config.context_tokens = 1024;
        let owner = NativeModelOwner::load(config)?;
        assert_eq!(
            owner
                .handle()
                .restore_sequence(durable, 0)
                .expect_err("changed context")
                .code,
            NativeErrorCode::CacheIncompatible
        );
        owner.shutdown_joined()?;
        Ok(())
    }

    #[test]
    #[cfg(target_os = "macos")]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH and a real local Gemma 4 GGUF; measures an approximately 11k-token resident voice prefix"]
    fn real_long_resident_prefix_separates_prefill_from_snapshot_export()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model lock");
        let mut config = NativeModelConfig::local(std::env::var("MOM_LLAMA_MODEL_PATH")?.into());
        config.device = NativeDevice::Metal;
        // This matches the app's resolved long-persona context under its
        // 21,845 MiB budget. NativeModelConfig does not enforce that budget.
        config.context_tokens = 18_944;
        config.batch_tokens = 512;
        config.max_sequences = 4;
        let owner = NativeModelOwner::load(config.clone())?;
        let handle = owner.handle();
        let stable_persona_sentence = "This profile is a careful conversational partner. It distinguishes observed facts from interpretations, preserves uncertainty, and answers in plain language. When evidence is incomplete, it says what is unknown instead of filling gaps. It asks one concise clarifying question when that will materially improve the answer.";
        let persona = std::iter::repeat_n(stable_persona_sentence, 210)
            .collect::<Vec<_>>()
            .join(" ");
        let common_messages = vec![ChatMessage {
            role: ChatRole::System,
            content: persona,
        }];
        let tokenized = handle.tokenize_messages_with_template(
            common_messages.clone(),
            ChatTemplateChoice::PreferNonThinking,
        )?;
        let prompt_tokens = tokenized.token_ids.len();
        assert!(
            (10_000..=12_000).contains(&prompt_tokens),
            "fixture should approximate the app-scale persona prefix, got {prompt_tokens} tokens"
        );
        let request = SharedPrefixBatchRequest {
            request_id: "long-resident-persona-prefix".into(),
            model_id: config.model_id.clone(),
            common_messages,
            branches: (0..4)
                .map(|index| BranchRequest {
                    branch_id: format!("branch-{index}"),
                    label: "Voice persona".into(),
                    instruction: "Continue briefly.".into(),
                    sampling: SamplingConfig {
                        max_tokens: 1,
                        ..SamplingConfig::default()
                    },
                    messages: Vec::new(),
                    cached_prefix: None,
                })
                .collect(),
            chat_template: ChatTemplateChoice::PreferNonThinking,
            cached_prefix: None,
        };

        let initial_revision = handle.inspect_resident_conversation(None)?.revision;
        assert_eq!(initial_revision, 0, "fresh worker starts at revision zero");
        let resident_started = std::time::Instant::now();
        let resident_tokens = handle
            .prefill_resident_prefix_if_revision(request.clone(), initial_revision)?
            .expect("fresh resident preparation must be current");
        let resident_prefill_ms = resident_started.elapsed().as_millis();
        assert!(
            (10_000..=12_000).contains(&resident_tokens),
            "the evaluated prefix should remain at app scale, got {resident_tokens} tokens"
        );

        let after_prefill = handle.inspect_resident_conversation(None)?;
        let reuse_started = std::time::Instant::now();
        let reused_tokens = handle
            .prefill_resident_prefix_if_revision(request.clone(), after_prefill.revision)?
            .expect("resident reuse must use the inspected revision");
        let resident_reuse_ms = reuse_started.elapsed().as_millis();
        assert_eq!(reused_tokens, resident_tokens);
        assert_eq!(
            PREFIX_PREFILL_REUSED_TOKENS.load(Ordering::SeqCst),
            resident_tokens,
            "the repeated long prefix must reuse all evaluated positions"
        );

        let before_export = handle.inspect_resident_conversation(None)?;
        let export_started = std::time::Instant::now();
        let snapshot = handle
            .prefill_shared_prefix_if_revision(request, before_export.revision)?
            .expect("explicit state export must use the latest revision");
        let snapshot_export_ms = export_started.elapsed().as_millis();
        assert_eq!(snapshot.token_count, resident_tokens);
        eprintln!(
            "LONG_RESIDENT_PREFIX {{\"context_tokens\":{},\"max_sequences\":{},\"prompt_tokens\":{},\"resident_prefill_ms\":{},\"resident_reuse_ms\":{},\"snapshot_export_ms\":{},\"snapshot_bytes\":{}}}",
            config.context_tokens,
            config.max_sequences,
            prompt_tokens,
            resident_prefill_ms,
            resident_reuse_ms,
            snapshot_export_ms,
            snapshot.bytes.len(),
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH and a real local GGUF"]
    fn real_in_process_prompt_smoke() -> Result<(), Box<dyn std::error::Error>> {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MODEL_PATH")?;
        let mut config = NativeModelConfig::local(PathBuf::from(model_path));
        // CI and sandboxed smoke tests cannot assume access to a Metal command queue.
        config.device = NativeDevice::Cpu;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let model_id = handle.status().model_id;
        let ticket = handle.generate(GenerationRequest {
            request_id: "native-real-smoke".to_string(),
            model_id,
            input: GenerationInput::Chat {
                messages: vec![ChatMessage {
                    role: ChatRole::User,
                    content: "Reply with the single word ready.".to_string(),
                }],
                template: ChatTemplateChoice::ModelDefault,
            },
            sampling: SamplingConfig {
                seed: 1,
                temperature: 0.0,
                max_tokens: 16,
                ..SamplingConfig::default()
            },
            media: Vec::new(),
            cached_prefix: None,
        })?;
        let output = ticket.wait()?;
        assert_eq!(output.len(), 1);
        assert!(output[0].real_engine_invoked);
        assert!(!output[0].fake_fixture);
        assert_eq!(output[0].transport, NativeTransport::InProcess);
        assert!(!output[0].text.trim().is_empty());
        Ok(())
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH and a real local GGUF"]
    fn real_consecutive_text_families_reuse_worker_resident_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MODEL_PATH")?;
        let mut config = NativeModelConfig::local(PathBuf::from(model_path));
        config.device = NativeDevice::Cpu;
        config.max_sequences = 2;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let model_id = handle.status().model_id;
        let family = |request_id: &str, prompt: &str| GenerationBatchRequest {
            first_word_choices: None,
            request_id: request_id.to_owned(),
            model_id: model_id.clone(),
            media: Vec::new(),
            cases: (0..2)
                .map(|index| GenerationCase {
                    case_id: format!("branch-{index}"),
                    input: GenerationInput::Completion {
                        prompts: vec![CompletionPrompt::Text {
                            text: prompt.to_owned(),
                            special_tokens: SpecialTokenPolicy::AddBosParseSpecial,
                        }],
                    },
                    sampling: SamplingConfig {
                        seed: 700 + index,
                        temperature: 0.0,
                        max_tokens: 1,
                        ..SamplingConfig::default()
                    },
                    cached_prefix: None,
                })
                .collect(),
        };
        let stable = "Continue this exact manuscript after the cursor. The old observatory stood above the winter harbor, and every night its brass dome";
        let first = require_ready(
            handle
                .generate_batch(family("resident-prefix-first", stable))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert!(
            first
                .iter()
                .all(|output| output.metrics.cache.resident_prefix_tokens == 0)
        );

        let grown = format!("{stable} gathered a new skin of salt");
        let second = require_ready(
            handle
                .generate_batch(family("resident-prefix-second", &grown))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert!(second.iter().all(|output| {
            output.metrics.cache.resident_prefix_tokens > 0
                && output.metrics.cache.supplied_prefix_tokens == 0
                && output.metrics.cache.restored_prefix_tokens == 0
                && output.metrics.cache.resident_prefix_tokens
                    + output.metrics.cache.batch_shared_prefix_tokens
                    == output.metrics.shared_prefix_tokens
        }));
        Ok(())
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH and a real local GGUF"]
    fn real_edited_prompt_restores_the_longest_shared_native_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MODEL_PATH")?;
        let mut warm_config = NativeModelConfig::local(PathBuf::from(&model_path));
        warm_config.device = NativeDevice::Auto;
        warm_config.context_tokens = 8192;
        warm_config.batch_tokens = 512;
        warm_config.max_sequences = 1;
        let owner = NativeModelOwner::load(warm_config.clone())?;
        let handle = owner.handle();
        let model_id = handle.status().model_id;
        let stable_persona = "You are a concise assistant. Preserve names and chronology, answer in one short sentence, ask one gentle question only when a key detail is missing, and do not invent memories. ".repeat(150);
        let original = format!(
            "{stable_persona} The brass observatory overlooks the winter harbor. Describe the old dome:"
        );
        let edited = format!(
            "{stable_persona} The brass observatory overlooks the winter harbor. Describe the copper dome:"
        );
        let request = |request_id: &str, prompt: &str, cached_prefix: Option<SequenceStateBlob>| {
            GenerationRequest {
                request_id: request_id.to_owned(),
                model_id: model_id.clone(),
                input: GenerationInput::Completion {
                    prompts: vec![CompletionPrompt::Text {
                        text: prompt.to_owned(),
                        special_tokens: SpecialTokenPolicy::AddBosParseSpecial,
                    }],
                },
                sampling: SamplingConfig {
                    seed: 321,
                    temperature: 0.0,
                    max_tokens: 6,
                    ..SamplingConfig::default()
                },
                media: Vec::new(),
                cached_prefix,
            }
        };
        let warm_started = Instant::now();
        let warm = require_ready(
            handle
                .generate(request("edited-prompt-warm", &original, None))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(warm.len(), 1);
        let mut prefix = handle.snapshot_sequence(0)?;
        assert!(
            prefix.token_count > 3_000,
            "warm persona prompt should retain a multi-thousand-token prefix, got {}",
            prefix.token_count
        );
        let warm_elapsed = warm_started.elapsed();

        let resident_started = Instant::now();
        let resident = require_ready(
            handle
                .generate(request("edited-prompt-resident", &edited, None))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        let resident_elapsed = resident_started.elapsed();

        let compact = prefix
            .reconstruction()
            .sequence(prefix.token_ids.clone())
            .expect("compact replay prefix reconstruction");

        owner.shutdown_joined()?;
        drop(handle);

        // This engine test simulates the trusted storage adapter. Product
        // tests separately exercise AEAD authentication and corrupt chunks.
        prefix.mark_authenticated_storage();
        let imported_owner = NativeModelOwner::load(warm_config.clone())?;
        let imported_handle = imported_owner.handle();
        let imported_started = Instant::now();
        let imported = require_ready(
            imported_handle
                .generate(request(
                    "edited-prompt-imported",
                    &edited,
                    Some(prefix.clone()),
                ))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        let imported_elapsed = imported_started.elapsed();
        let cache_metrics = &imported[0].metrics.cache;
        assert!(
            cache_metrics.restored_prefix_tokens > 3_000
                && cache_metrics.replayed_prefix_tokens == 0,
            "changed prompt should import and reuse its longest shared native prefix: {cache_metrics:?}"
        );
        imported_owner.shutdown_joined()?;
        drop(imported_handle);

        let replay_owner = NativeModelOwner::load(warm_config.clone())?;
        let replay_handle = replay_owner.handle();
        let replay_started = Instant::now();
        let replay = require_ready(
            replay_handle
                .generate(request(
                    "edited-prompt-compact-replay",
                    &edited,
                    Some(compact),
                ))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        let replay_elapsed = replay_started.elapsed();
        replay_owner.shutdown_joined()?;
        drop(replay_handle);

        let mut cold_config = NativeModelConfig::local(PathBuf::from(model_path));
        cold_config.device = NativeDevice::Auto;
        cold_config.context_tokens = 8192;
        cold_config.batch_tokens = 512;
        cold_config.max_sequences = 1;
        let cold_owner = NativeModelOwner::load(cold_config)?;
        let cold_handle = cold_owner.handle();
        let cold_started = Instant::now();
        let cold = require_ready(
            cold_handle
                .generate(request("edited-prompt-cold", &edited, None))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        let cold_elapsed = cold_started.elapsed();
        println!(
            "real edited prompt four-path diagnostic: prefix_tokens={} shared_tokens={} snapshot_bytes={} warm_ms={} resident_ms={} imported_ms={} replay_ms={} cold_ms={} resident_cache={:?} imported_cache={:?} replay_cache={:?} cold_cache={:?}",
            prefix.token_count,
            imported[0].metrics.shared_prefix_tokens,
            prefix.bytes.len(),
            warm_elapsed.as_millis(),
            resident_elapsed.as_millis(),
            imported_elapsed.as_millis(),
            replay_elapsed.as_millis(),
            cold_elapsed.as_millis(),
            resident[0].metrics.cache,
            imported[0].metrics.cache,
            replay[0].metrics.cache,
            cold[0].metrics.cache,
        );
        for (label, output) in [
            ("resident", &resident[0]),
            ("imported", &imported[0]),
            ("compact_replay", &replay[0]),
            ("cold", &cold[0]),
        ] {
            println!(
                "real edited prompt {label}: tokens={:?} text={:?}",
                output.generated_token_ids, output.text
            );
        }
        assert_eq!(
            resident[0].generated_token_ids, imported[0].generated_token_ids,
            "resident and authenticated imported KV outputs differ"
        );
        assert_eq!(
            imported[0].generated_token_ids, replay[0].generated_token_ids,
            "authenticated imported KV and compact token replay outputs differ"
        );
        assert_eq!(
            replay[0].generated_token_ids, cold[0].generated_token_ids,
            "replay and cold prompt outputs differ"
        );
        assert_eq!(resident[0].text, imported[0].text);
        assert_eq!(imported[0].text, replay[0].text);
        assert_eq!(replay[0].text, cold[0].text);
        cold_owner.shutdown_joined()?;
        Ok(())
    }

    struct RealTestDirectory(PathBuf);

    impl RealTestDirectory {
        fn new() -> Self {
            use std::time::{SystemTime, UNIX_EPOCH};
            let nonce = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("clock after epoch")
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "llama-native-real-test-{}-{nonce}",
                std::process::id()
            ));
            std::fs::create_dir(&path).expect("create test state directory");
            Self(path)
        }
    }

    impl Drop for RealTestDirectory {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH pointing to a hybrid GGUF that rejects recurrent-state rollback"]
    fn real_hybrid_text_reuse_rejection_prefills_without_stale_positions()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model lock");
        first_word_runtime::HYBRID_REPLAYS.store(0, Ordering::Relaxed);
        let mut config = NativeModelConfig::local(std::env::var("MOM_LLAMA_MODEL_PATH")?.into());
        config.device = NativeDevice::Auto;
        config.context_tokens = 4096;
        config.batch_tokens = 512;
        config.max_sequences = 4;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let stable =
            "The old observatory stood above the winter harbor, and every night its brass dome";
        let grown = format!("{stable} gathered a new skin of salt");
        let shortened = "The old observatory stood above the winter harbor";
        for count in [4, 1] {
            let family = |step: usize, prompt: &str| GenerationBatchRequest {
                first_word_choices: (count == 4).then_some(FirstWordChoicePolicy::DistinctV2),
                request_id: format!("hybrid-reuse-{count}-{step}"),
                model_id: handle.status().model_id,
                media: Vec::new(),
                cases: (0..count)
                    .map(|index| GenerationCase {
                        case_id: format!("case-{index}"),
                        input: GenerationInput::Completion {
                            prompts: vec![CompletionPrompt::Text {
                                text: prompt.to_owned(),
                                special_tokens: SpecialTokenPolicy::AddBosParseSpecial,
                            }],
                        },
                        sampling: SamplingConfig {
                            seed: 41 + index,
                            temperature: 0.0,
                            max_tokens: 8,
                            // Reject after an indented prefix has actually been
                            // decoded, exercising recurrent suffix refusal.
                            stop: if prompt.starts_with("```python") {
                                ('a'..='z')
                                    .chain('A'..='Z')
                                    .map(|c| c.to_string())
                                    .collect()
                            } else {
                                Vec::new()
                            },
                            ..SamplingConfig::default()
                        },
                        cached_prefix: None,
                    })
                    .collect(),
            };
            let mut baseline = None;
            for (step, prompt) in [
                stable,
                stable,
                grown.as_str(),
                shortened,
                stable,
                "```python\ndef greet(name):\n",
            ]
            .into_iter()
            .enumerate()
            {
                let outputs = require_ready(
                    handle
                        .generate_batch(family(step, prompt))?
                        .wait_timeout(Duration::from_mins(5))?,
                )?;
                assert_eq!(outputs.len(), count as usize);
                assert!(
                    outputs.iter().all(|output| {
                        output.state == GenerationState::Completed
                            && output.real_engine_invoked
                            && !output.fake_fixture
                            && output.metrics.cache.resident_prefix_tokens == 0
                    }),
                    "rejected hybrid rollback must re-prefill, without reporting resident reuse"
                );
                if count == 1 {
                    assert!(
                        outputs
                            .iter()
                            .all(|output| output.metrics.shared_prefix_tokens == 0)
                    );
                }
                let actual = outputs
                    .iter()
                    .map(|output| (output.text.clone(), output.generated_token_ids.clone()))
                    .collect::<Vec<_>>();
                if step == 0 {
                    baseline = Some(actual);
                } else if prompt == stable {
                    assert_eq!(
                        Some(actual),
                        baseline,
                        "re-prefill must preserve deterministic output"
                    );
                }
            }
        }
        let replays = first_word_runtime::HYBRID_REPLAYS.load(Ordering::Relaxed);
        eprintln!("word-choice full lane replays: {replays}");
        assert!(
            replays > 0,
            "hybrid regression must exercise rejected word-proposal rewind"
        );
        owner.shutdown_joined()?;
        Ok(())
    }

    fn one_second_tone_wav() -> Vec<u8> {
        const SAMPLE_RATE: u32 = 16_000;
        const SAMPLE_COUNT: u32 = SAMPLE_RATE;
        const BITS_PER_SAMPLE: u16 = 16;
        let data_bytes = SAMPLE_COUNT * u32::from(BITS_PER_SAMPLE / 8);
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16_u32.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&1_u16.to_le_bytes());
        wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
        wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
        wav.extend_from_slice(&2_u16.to_le_bytes());
        wav.extend_from_slice(&BITS_PER_SAMPLE.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for sample in 0..SAMPLE_COUNT {
            let phase = sample as f32 * 440.0 * std::f32::consts::TAU / SAMPLE_RATE as f32;
            wav.extend_from_slice(&((phase.sin() * 8_000.0) as i16).to_le_bytes());
        }
        wav
    }

    #[test]
    fn audio_frame_keys_reuse_only_the_longest_exact_sample_prefix() {
        let first = audio_frame_cell(&[0.25; 640]);
        let second = audio_frame_cell(&[-0.5; 640]);
        let tail = audio_frame_cell(&[0.25; 13]);
        let mut padded = vec![0.0; 640];
        padded[..13].fill(0.25);
        assert_eq!(tail, audio_frame_cell(&padded));
        let cached = vec![
            MultimodalPrefixCell::Text(1),
            first.clone(),
            second.clone(),
            tail.clone(),
        ];
        let changed = vec![MultimodalPrefixCell::Text(1), first, tail, second];
        assert_eq!(common_multimodal_prefix(&cached, &changed, false), 2);
        assert_eq!(common_multimodal_prefix(&cached, &cached, true), 3);
        let mut altered = padded;
        altered[12] = f32::from_bits(altered[12].to_bits() + 1);
        assert_ne!(audio_frame_cell(&altered), audio_frame_cell(&[0.25; 13]));
    }

    #[test]
    #[ignore = "requires real Gemma 4 and its matching audio projector"]
    fn real_completed_audio_survives_next_turn_and_authenticated_restart()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model lock");
        let directory = RealTestDirectory::new();
        let mut config =
            NativeModelConfig::local(std::env::var("MOM_LLAMA_MULTIMODAL_MODEL_PATH")?.into());
        config.mmproj_path = Some(std::env::var("MOM_LLAMA_MM_PROJ_PATH")?.into());
        config.device = NativeDevice::Auto;
        config.context_tokens = 1024;
        config.batch_tokens = 128;
        config.max_sequences = 4;
        let owner = NativeModelOwner::load(config.clone())?;
        let handle = owner.handle();
        let wav = one_second_tone_wav();
        let pcm = wav[44..]
            .chunks_exact(2)
            .map(|b| i16::from_le_bytes([b[0], b[1]]) as f32 / 32768.0)
            .collect::<Vec<_>>();
        let prior = ChatMessage {
            role: ChatRole::System,
            content: "Listen carefully and answer briefly. ".repeat(30),
        };
        let mut request = GenerationRequest {
            request_id: "audio-retention-first".into(),
            model_id: handle.status().model_id,
            input: GenerationInput::Chat {
                messages: vec![
                    prior.clone(),
                    ChatMessage {
                        role: ChatRole::User,
                        content: "Listen.\n\n[[native-media:live-microphone]]".into(),
                    },
                ],
                template: ChatTemplateChoice::PreferNonThinking,
            },
            sampling: SamplingConfig {
                temperature: 0.0,
                max_tokens: 8,
                seed: 17,
                ..SamplingConfig::default()
            },
            media: vec![],
            cached_prefix: None,
        };
        let audio = handle.generate_incremental_audio(request.clone())?;
        audio.wait_for_resume()?;
        let monitor = audio.monitor();
        // Prove projection begins before the producer seals the utterance.
        for frame in pcm[..6400].chunks(640) {
            audio.push_pcm(frame)?;
        }
        let deadline = Instant::now() + Duration::from_secs(10);
        while monitor.stats().projected_samples < 6400 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(monitor.stats().projected_samples, 6400);
        for frame in pcm[6400..].chunks(640) {
            audio.push_pcm(frame)?;
        }
        let first = require_ready(audio.finish()?.wait_timeout(Duration::from_mins(2))?)?;
        assert!(
            handle
                .snapshot_conversation_for_request_if_fits("not-committed", 2 * 1024 * 1024 * 1024)?
                .is_none()
        );
        let state = handle
            .snapshot_conversation_for_request_if_fits(
                "audio-retention-first",
                2 * 1024 * 1024 * 1024,
            )?
            .ok_or("snapshot exceeds test budget")?;
        let before_projector_warm =
            handle.inspect_resident_conversation(Some("audio-retention-first"))?;
        assert!(handle.warm_audio_projector()?);
        let after_projector_warm =
            handle.inspect_resident_conversation(Some("audio-retention-first"))?;
        assert_eq!(
            after_projector_warm.revision,
            before_projector_warm.revision
        );
        assert_eq!(
            after_projector_warm.committed_prefix_tokens,
            before_projector_warm.committed_prefix_tokens
        );
        assert!(
            handle.resident_conversation_covers_cells(state.cells.clone())?,
            "projector warmup must preserve the committed audio checkpoint"
        );
        let audio_end = state
            .cells
            .iter()
            .rposition(|c| matches!(c, MultimodalPrefixCell::AudioFrame { .. }))
            .ok_or("no audio cells retained")?
            + 1;
        assert_eq!(
            state
                .cells
                .iter()
                .filter(|c| matches!(c, MultimodalPrefixCell::AudioFrame { .. }))
                .count(),
            25
        );
        assert!(state.token_count >= first[0].metrics.prompt_tokens);
        let mut altered = state.clone();
        if let MultimodalPrefixCell::AudioFrame { digest } = &mut altered.cells[audio_end - 1] {
            digest[0] ^= 1;
        }
        assert_eq!(
            handle
                .restore_sequence(altered, 0)
                .expect_err("tampered checkpoint must not restore")
                .code,
            NativeErrorCode::CacheIncompatible
        );
        assert!(
            handle.resident_conversation_covers_cells(state.cells.clone())?,
            "rejected restore evicted valid RAM state"
        );
        let metadata = serde_json::to_vec(&(
            state.sequence_id,
            state.token_count,
            &state.token_ids,
            &state.cells,
        ))?;
        std::fs::write(directory.0.join("conversation.kv"), state.bytes.as_slice())?;
        std::fs::write(directory.0.join("conversation.json"), metadata)?;
        request.request_id = "audio-retention-next".into();
        request.input = GenerationInput::Chat {
            messages: vec![
                prior.clone(),
                ChatMessage {
                    role: ChatRole::User,
                    content: "Listen.\n\n[[native-media:recorded]]".into(),
                },
                ChatMessage {
                    role: ChatRole::Assistant,
                    content: first[0].text.clone(),
                },
                ChatMessage {
                    role: ChatRole::User,
                    content: "Again.\n\n[[native-media:live-microphone]]".into(),
                },
            ],
            template: ChatTemplateChoice::PreferNonThinking,
        };
        request.media = vec![MediaInput {
            id: "recorded".into(),
            kind: MediaKind::Audio,
            mime: "audio/wav".into(),
            sha256: format!("{:x}", Sha256::digest(&wav)),
            bytes: wav,
        }];
        let inspected = handle.inspect_resident_conversation(Some("audio-retention-first"))?;
        assert_eq!(inspected.committed_prefix_tokens, Some(state.token_count));
        let probe = handle.generate_incremental_audio(request.clone())?;
        probe.wait_for_resume()?;
        probe.cancel();
        let idle = handle
            .snapshot_conversation_for_request_if_fits(
                "audio-retention-first",
                2 * 1024 * 1024 * 1024,
            )?
            .ok_or("next capture lost committed checkpoint authority")?;
        let before_cancelled_warm =
            handle.inspect_resident_conversation(Some("audio-retention-first"))?;
        assert!(handle.warm_audio_projector()?);
        let after_cancelled_warm =
            handle.inspect_resident_conversation(Some("audio-retention-first"))?;
        assert_eq!(
            after_cancelled_warm.revision,
            before_cancelled_warm.revision
        );
        assert_eq!(
            after_cancelled_warm.committed_prefix_tokens,
            before_cancelled_warm.committed_prefix_tokens
        );
        assert!(idle.token_count >= audio_end && idle.token_count <= state.token_count);
        assert!(state.cells.starts_with(&idle.cells));
        assert!(handle.resident_conversation_covers_cells(idle.cells.clone())?);
        assert!(
            handle
                .restore_sequence_if_revision(state.clone(), 0, inspected.revision)?
                .is_none(),
            "a delayed disk import must not overwrite newer worker activity"
        );
        assert!(
            handle.resident_conversation_covers_cells(idle.cells.clone())?,
            "conditional restore rejection must preserve the retained prefix"
        );
        let before_stale_prefill =
            handle.inspect_resident_conversation(Some("audio-retention-first"))?;
        let stale_prefill = handle.prefill_shared_prefix_if_revision(
            SharedPrefixBatchRequest {
                request_id: "stale-audio-retention-prefill".into(),
                model_id: request.model_id.clone(),
                common_messages: vec![prior.clone()],
                branches: vec![BranchRequest {
                    branch_id: "stale-prefill".into(),
                    label: "Stale prefill".into(),
                    instruction: String::new(),
                    sampling: request.sampling.clone(),
                    messages: Vec::new(),
                    cached_prefix: None,
                }],
                chat_template: ChatTemplateChoice::PreferNonThinking,
                cached_prefix: None,
            },
            inspected.revision,
        )?;
        assert!(
            stale_prefill.is_none(),
            "a stale conditional prefill must not run after newer worker activity"
        );
        let after_stale_prefill =
            handle.inspect_resident_conversation(Some("audio-retention-first"))?;
        assert_eq!(after_stale_prefill.revision, before_stale_prefill.revision);
        assert_eq!(
            after_stale_prefill.committed_prefix_tokens,
            before_stale_prefill.committed_prefix_tokens,
            "stale prefill must preserve the latest committed conversation"
        );
        assert!(
            handle.resident_conversation_covers_cells(idle.cells.clone())?,
            "stale prefill must preserve the retained audio checkpoint"
        );
        drop(idle);
        let next = handle.generate_incremental_audio(request.clone())?;
        next.wait_for_resume()?;
        let live_stats = next.monitor().stats();
        assert!(
            live_stats.restored_prefix_tokens >= audio_end,
            "old audio was recomputed: {live_stats:?}, audio_end={audio_end}"
        );
        next.push_pcm(&pcm)?;
        let live = require_ready(next.finish()?.wait_timeout(Duration::from_mins(2))?)?;
        drop(state);
        drop(handle);
        drop(owner);
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let (sequence_id, token_count, token_ids, cells) =
            serde_json::from_slice(&std::fs::read(directory.0.join("conversation.json"))?)?;
        request.cached_prefix = Some(SequenceStateBlob {
            storage_proof: None,
            sequence_id,
            token_count,
            token_ids,
            cells,
            bytes: std::fs::read(directory.0.join("conversation.kv"))?.into(),
        });
        request
            .cached_prefix
            .as_mut()
            .expect("restored fixture")
            .mark_authenticated_storage();
        request.request_id = "audio-retention-restarted".into();
        let restored = handle.generate_incremental_audio(request)?;
        restored.wait_for_resume()?;
        restored.push_pcm(&pcm)?;
        let resumed = require_ready(restored.finish()?.wait_timeout(Duration::from_mins(2))?)?;
        assert!(
            resumed[0].metrics.cache.restored_prefix_tokens >= audio_end,
            "restart lost old audio: {:?}",
            resumed[0].metrics
        );
        assert_eq!(resumed[0].metrics.cache.replayed_prefix_tokens, 0);
        assert_eq!(live[0].generated_token_ids, resumed[0].generated_token_ids);
        eprintln!(
            "live_audio_cache retained_audio_end={audio_end} live_reused={} restart_reused={} projected_while_producer_open=6400",
            live_stats.restored_prefix_tokens, resumed[0].metrics.cache.restored_prefix_tokens
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires the real Gemma 4 12B GGUF and matching audio projector"]
    fn real_audio_edit_reuses_exact_frame_prefix_with_cold_parity()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model lock");
        let mut config =
            NativeModelConfig::local(std::env::var("MOM_LLAMA_MULTIMODAL_MODEL_PATH")?.into());
        config.mmproj_path = Some(std::env::var("MOM_LLAMA_MM_PROJ_PATH")?.into());
        config.device = NativeDevice::Auto;
        config.context_tokens = 1024;
        config.batch_tokens = 128;
        config.max_sequences = 4;
        let owner = NativeModelOwner::load(config.clone())?;
        let handle = owner.handle();
        let wav = one_second_tone_wav();
        let mut request = GenerationRequest {
            request_id: "audio-edit-original".into(),
            model_id: handle.status().model_id,
            input: GenerationInput::Chat {
                messages: vec![ChatMessage {
                    role: ChatRole::User,
                    content: "Describe this sound briefly. [[native-media:recording]]".into(),
                }],
                template: ChatTemplateChoice::PreferNonThinking,
            },
            sampling: SamplingConfig {
                temperature: 0.0,
                max_tokens: 12,
                seed: 17,
                ..SamplingConfig::default()
            },
            media: vec![MediaInput {
                id: "recording".into(),
                kind: MediaKind::Audio,
                mime: "audio/wav".into(),
                sha256: format!("{:x}", Sha256::digest(&wav)),
                bytes: wav,
            }],
            cached_prefix: None,
        };
        require_ready(
            handle
                .generate(request.clone())?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        let state = handle
            .snapshot_conversation_if_fits(2 * 1024 * 1024 * 1024)?
            .ok_or("snapshot budget")?;
        let audio_start = state
            .cells
            .iter()
            .position(|cell| matches!(cell, MultimodalPrefixCell::AudioFrame { .. }))
            .ok_or("missing audio frames")?;
        drop(state);
        // Keep twelve complete frames unchanged; replace every later sample.
        for bytes in request.media[0].bytes[44 + 12 * 640 * 2..].chunks_exact_mut(2) {
            bytes.copy_from_slice(&1200_i16.to_le_bytes());
        }
        request.media[0].sha256 = format!("{:x}", Sha256::digest(&request.media[0].bytes));
        request.request_id = "audio-edit-cached".into();
        let cached = require_ready(
            handle
                .generate(request.clone())?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(
            cached[0].metrics.cache.resident_prefix_tokens,
            audio_start + 12
        );
        drop(handle);
        drop(owner);
        let owner = NativeModelOwner::load(config)?;
        request.request_id = "audio-edit-cold".into();
        let cold = require_ready(
            owner
                .handle()
                .generate(request)?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(cached[0].generated_token_ids, cold[0].generated_token_ids);
        eprintln!(
            "partial_audio_cache unchanged_frames=12 reused_tokens={} cold_parity=true",
            cached[0].metrics.cache.resident_prefix_tokens
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires the real Gemma 4 12B GGUF and matching audio projector"]
    fn real_text_greeting_seeds_next_incremental_audio_prefix()
    -> Result<(), Box<dyn std::error::Error>> {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MULTIMODAL_MODEL_PATH")?;
        let mmproj_path = std::env::var("MOM_LLAMA_MM_PROJ_PATH")?;
        let mut config = NativeModelConfig::local(PathBuf::from(model_path));
        config.mmproj_path = Some(PathBuf::from(mmproj_path));
        config.device = NativeDevice::Auto;
        config.context_tokens = 4096;
        config.batch_tokens = 512;
        config.max_sequences = 4;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let model_id = handle.status().model_id;
        let prior_user = ChatMessage {
            role: ChatRole::User,
            content: "You are answering a short phone call. Keep the greeting warm and concise. The caller may talk about their family, plans, or memories. Listen to the next turn before offering advice. Say hello now.".repeat(5),
        };
        let sampling = SamplingConfig {
            seed: 17,
            temperature: 0.0,
            max_tokens: 12,
            ..SamplingConfig::default()
        };
        // Cache-only preparation must seed the microphone route even when
        // the serialized snapshot is not retained by the runtime's RAM LRU.
        let prepare_revision = handle.inspect_resident_conversation(None)?.revision;
        let prepared = handle
            .prefill_shared_prefix_if_revision(
                SharedPrefixBatchRequest {
                    request_id: "native-prepare-to-audio".into(),
                    model_id: model_id.clone(),
                    common_messages: vec![prior_user.clone()],
                    branches: vec![BranchRequest {
                        branch_id: "prepare".into(),
                        label: "Prepare".into(),
                        instruction: String::new(),
                        sampling: sampling.clone(),
                        messages: Vec::new(),
                        cached_prefix: None,
                    }],
                    chat_template: ChatTemplateChoice::PreferNonThinking,
                    cached_prefix: None,
                },
                prepare_revision,
            )?
            .ok_or("uncontended conditional prefix prefill was skipped")?;
        let prepared_audio = handle.generate_incremental_audio(GenerationRequest {
            request_id: "native-prepared-first-audio".into(),
            model_id: model_id.clone(),
            input: GenerationInput::Chat {
                messages: vec![
                    prior_user.clone(),
                    ChatMessage {
                        role: ChatRole::User,
                        content: "Listen to the caller.".into(),
                    },
                ],
                template: ChatTemplateChoice::PreferNonThinking,
            },
            sampling: sampling.clone(),
            media: Vec::new(),
            cached_prefix: None,
        })?;
        prepared_audio.wait_for_resume()?;
        let monitor = prepared_audio.monitor();
        let deadline = Instant::now() + Duration::from_secs(5);
        while monitor.stats().prefix_finish_ms.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let prepared_stats = monitor.stats();
        prepared_audio.cancel();
        assert!(
            prepared_stats.restored_prefix_tokens > 100,
            "worker-only preparation must reach the microphone: {prepared_stats:?}"
        );
        eprintln!(
            "prepared-to-audio reused {}/{} tokens without a supplied snapshot",
            prepared_stats.restored_prefix_tokens, prepared.token_count
        );
        let greeting = require_ready(
            handle
                .generate(GenerationRequest {
                    request_id: "native-audio-prefix-greeting".to_string(),
                    model_id: model_id.clone(),
                    input: GenerationInput::Chat {
                        messages: vec![prior_user.clone()],
                        template: ChatTemplateChoice::PreferNonThinking,
                    },
                    sampling: sampling.clone(),
                    media: Vec::new(),
                    cached_prefix: None,
                })?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(greeting.len(), 1);
        assert!(!greeting[0].text.trim().is_empty());
        let audio = handle.generate_incremental_audio(GenerationRequest {
            request_id: "native-audio-prefix-next-turn".to_string(),
            model_id,
            input: GenerationInput::Chat {
                messages: vec![
                    prior_user,
                    ChatMessage {
                        role: ChatRole::Assistant,
                        content: greeting[0].text.clone(),
                    },
                    ChatMessage {
                        role: ChatRole::User,
                        content: "Respond to what the caller says next.".to_string(),
                    },
                ],
                template: ChatTemplateChoice::PreferNonThinking,
            },
            sampling,
            media: Vec::new(),
            cached_prefix: None,
        })?;
        audio.wait_for_resume()?;
        let monitor = audio.monitor();
        let deadline = Instant::now() + Duration::from_secs(5);
        while monitor.stats().prefix_finish_ms.is_none() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        let stats = monitor.stats();
        audio.cancel();
        assert!(
            stats.restored_prefix_tokens > 100,
            "greeting KV should cover the shared chat prefix: {stats:?}"
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires the real Gemma 4 12B GGUF and matching audio projector"]
    fn real_incremental_audio_accepts_earlier_recording() -> Result<(), Box<dyn std::error::Error>>
    {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MULTIMODAL_MODEL_PATH")?;
        let mmproj_path = std::env::var("MOM_LLAMA_MM_PROJ_PATH")?;
        let mut config = NativeModelConfig::local(PathBuf::from(model_path));
        config.mmproj_path = Some(PathBuf::from(mmproj_path));
        config.device = NativeDevice::Auto;
        config.context_tokens = 4096;
        config.batch_tokens = 512;
        config.max_sequences = 4;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let wav = one_second_tone_wav();
        let prior_user = ChatMessage {
            role: ChatRole::User,
            content: "The caller needs calm, practical advice about organizing a small garden. "
                .repeat(140),
        };
        let greeting = require_ready(
            handle
                .generate(GenerationRequest {
                    request_id: "native-audio-history-greeting".to_string(),
                    model_id: handle.status().model_id,
                    input: GenerationInput::Chat {
                        messages: vec![prior_user.clone()],
                        template: ChatTemplateChoice::PreferNonThinking,
                    },
                    sampling: SamplingConfig {
                        seed: 17,
                        temperature: 0.0,
                        max_tokens: 12,
                        ..SamplingConfig::default()
                    },
                    media: Vec::new(),
                    cached_prefix: None,
                })?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        let mut messages = vec![
            prior_user,
            ChatMessage {
                role: ChatRole::Assistant,
                content: greeting[0].text.clone(),
            },
        ];
        let mut media = Vec::new();
        for index in 0..24 {
            let id = format!("earlier-recording-{index}");
            messages.push(ChatMessage {
                role: ChatRole::User,
                content: format!("Caller turn {index}: [[native-media:{id}]]"),
            });
            messages.push(ChatMessage {
                role: ChatRole::Assistant,
                content: format!("I heard what you said in turn {index}."),
            });
            media.push(MediaInput {
                id,
                kind: MediaKind::Audio,
                mime: "audio/wav".to_string(),
                sha256: format!("{:x}", Sha256::digest(&wav)),
                bytes: wav.clone(),
            });
        }
        messages.push(ChatMessage {
            role: ChatRole::User,
            content: "[Phone call] Please explain how I can organize a small garden. Give a thoughtful answer in several full sentences.".to_string(),
        });
        let request = GenerationRequest {
            request_id: "native-audio-with-history-baseline".to_string(),
            model_id: handle.status().model_id,
            input: GenerationInput::Chat {
                messages,
                template: ChatTemplateChoice::PreferNonThinking,
            },
            sampling: SamplingConfig {
                seed: 17,
                temperature: 0.0,
                max_tokens: 96,
                ..SamplingConfig::default()
            },
            media,
            cached_prefix: None,
        };
        let samples = vec![0.0_f32; 16_000 * 5];
        let mut baseline_request = request.clone();
        baseline_request.request_id = "native-audio-with-history-cold".to_string();
        let baseline_audio = handle.generate_incremental_audio(baseline_request)?;
        let baseline_monitor = baseline_audio.monitor();
        baseline_audio.wait_for_resume()?;
        assert!(
            baseline_monitor.stats().restored_prefix_tokens > 0,
            "the 24-turn history must preserve the shared greeting prefix"
        );
        for chunk in samples.chunks(160) {
            baseline_audio.push_pcm(chunk)?;
        }
        let baseline = require_ready(
            baseline_audio
                .finish()?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(baseline.len(), 1);
        assert!(
            baseline[0].metrics.prompt_tokens > 4096 / 2,
            "initial audio prompt must exceed half the context: {:?}",
            baseline[0].metrics
        );
        assert!(
            baseline[0].metrics.prompt_tokens + request.sampling.max_tokens as usize <= 4096,
            "initial audio prompt and completion must fit context: {:?}",
            baseline[0].metrics
        );

        let mut cancel_to_terminal_ms = Vec::with_capacity(20);
        let mut resumed_prefix_count = 0usize;
        for attempt in 0..20 {
            let mut retry_request = request.clone();
            retry_request.request_id = format!("native-audio-with-history-cancel-{attempt}");
            let retry_request_id = retry_request.request_id.clone();
            let audio = handle.generate_incremental_audio_resumable(
                retry_request,
                Some("sustained-24-audio-turn-call".to_string()),
            )?;
            let resumed = audio.wait_for_resume()?;
            assert_eq!(resumed.reused, attempt > 0);
            if attempt > 0 {
                resumed_prefix_count += usize::from(resumed.sample_offset > 0);
                assert!(
                    resumed.sample_offset > 0,
                    "resume must not replay projected PCM"
                );
            }
            let monitor = audio.monitor();
            let start = resumed.sample_offset.min(samples.len());
            let end = (start + 3_200).min(samples.len());
            for chunk in samples[start..end].chunks(160) {
                audio.push_pcm(chunk)?;
            }
            let deadline = Instant::now() + Duration::from_secs(10);
            while monitor.stats().projected_samples == 0 && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                monitor.stats().projected_samples > 0,
                "audio block must reach projector"
            );
            let ticket = audio.finish()?;
            let events = ticket.events.clone();
            let first_token_deadline = Instant::now() + Duration::from_secs(60);
            loop {
                let Some(event) = events.recv_timeout(Duration::from_millis(100)).ok() else {
                    if Instant::now() >= first_token_deadline {
                        return Err(std::io::Error::other(
                            "speculative decoding did not emit a token in time",
                        )
                        .into());
                    }
                    continue;
                };
                if event.request_id != retry_request_id {
                    continue;
                }
                match event.event {
                    GenerationEventKind::Delta { text } if !text.is_empty() => break,
                    GenerationEventKind::State {
                        state: GenerationState::Completed,
                    } => {
                        return Err(std::io::Error::other(
                            "speculative generation completed before it could be cancelled",
                        )
                        .into());
                    }
                    _ => {}
                }
            }
            let cancel_started = Instant::now();
            assert_eq!(ticket.cancel_all(), 1, "one speculative branch is active");
            let terminal_deadline = Instant::now() + Duration::from_secs(10);
            loop {
                let Some(event) = events.recv_timeout(Duration::from_millis(100)).ok() else {
                    if Instant::now() >= terminal_deadline {
                        return Err(std::io::Error::other(
                            "speculative cancellation did not reach a terminal event",
                        )
                        .into());
                    }
                    continue;
                };
                if event.request_id != retry_request_id {
                    continue;
                }
                match event.event {
                    GenerationEventKind::State {
                        state: GenerationState::Cancelled,
                    } => break,
                    GenerationEventKind::State {
                        state: GenerationState::Completed,
                    } => {
                        return Err(std::io::Error::other(
                            "speculative generation completed instead of cancelling",
                        )
                        .into());
                    }
                    _ => {}
                }
            }
            let cancel_elapsed = cancel_started.elapsed();
            assert!(
                cancel_elapsed < Duration::from_secs(1),
                "cancel-to-terminal should stay below one second without contention: {cancel_elapsed:?}"
            );
            cancel_to_terminal_ms.push(cancel_elapsed.as_secs_f64() * 1_000.0);

            if attempt == 0 {
                // The context planner may measure this exact historical
                // multimodal prompt between a cancelled speculative decode
                // and its resume. Measurement must not mutate the resident
                // audio checkpoint or consume its projected PCM offset.
                let static_prompt_tokens =
                    handle.measure_prompt_tokens(request.input.clone(), request.media.clone())?;
                assert!(static_prompt_tokens > 4096 / 2);
                assert!(static_prompt_tokens + request.sampling.max_tokens as usize <= 4096);
                println!(
                    "real audio preflight: static_multimodal_prompt_tokens={static_prompt_tokens} context_tokens=4096 measurement_after_cancel=true"
                );
            }
        }
        cancel_to_terminal_ms.sort_by(f64::total_cmp);
        let p50 = cancel_to_terminal_ms[(cancel_to_terminal_ms.len() - 1) * 50 / 100];
        let p95 = cancel_to_terminal_ms[(cancel_to_terminal_ms.len() - 1) * 95 / 100];
        let max = *cancel_to_terminal_ms
            .last()
            .expect("20 cancellation cycles");
        println!(
            "real audio qualification: history_items=24 cancel_cycles={} resumed_prefixes={}/{} cancel_to_terminal_ms_p50={p50:.3} p95={p95:.3} max={max:.3}",
            cancel_to_terminal_ms.len(),
            resumed_prefix_count,
            19
        );

        let mut final_request = request.clone();
        final_request.request_id = "native-audio-with-history-resumed-final".to_string();
        let audio = handle.generate_incremental_audio_resumable(
            final_request,
            Some("sustained-24-audio-turn-call".to_string()),
        )?;
        let resumed = audio.wait_for_resume()?;
        assert!(resumed.reused);
        assert!(resumed.sample_offset > 0);
        for chunk in samples[resumed.sample_offset.min(samples.len())..].chunks(160) {
            audio.push_pcm(chunk)?;
        }
        let output = require_ready(audio.finish()?.wait_timeout(Duration::from_mins(2))?)?;
        assert_eq!(
            output[0].generated_token_ids,
            baseline[0].generated_token_ids
        );
        assert_eq!(output[0].text, baseline[0].text);

        let mut switched_request = request;
        switched_request.request_id = "native-audio-with-history-long-prompt-switch".to_string();
        if let GenerationInput::Chat { messages, .. } = &mut switched_request.input {
            messages[0].content =
                "The caller needs calm, practical advice about planning a quiet weekend. "
                    .repeat(140);
        } else {
            unreachable!("the sustained audio history request uses chat input");
        }
        let switched_audio = handle.generate_incremental_audio(switched_request)?;
        let switched_resume = switched_audio.wait_for_resume()?;
        assert_eq!(switched_resume.sample_offset, 0);
        for chunk in samples.chunks(160) {
            switched_audio.push_pcm(chunk)?;
        }
        let switched = require_ready(
            switched_audio
                .finish()?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(switched.len(), 1);
        assert!(!switched[0].text.trim().is_empty());
        assert!(
            switched[0].metrics.prompt_tokens > 4096 / 2,
            "switched audio prompt must exceed half the context: {:?}",
            switched[0].metrics
        );
        assert!(
            switched[0].metrics.prompt_tokens + 96 <= 4096,
            "switched audio prompt and completion must fit context: {:?}",
            switched[0].metrics
        );
        println!(
            "real audio capacity switch: initial_prompt_tokens={} switched_prompt_tokens={} context_tokens=4096 switched_shared_prefix_tokens={}",
            baseline[0].metrics.prompt_tokens,
            switched[0].metrics.prompt_tokens,
            switched[0].metrics.shared_prefix_tokens
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires a real Gemma 4 GGUF, matching mmproj, and local image"]
    fn real_multimodal_batch_shares_image_and_audio_across_four_streams()
    -> Result<(), Box<dyn std::error::Error>> {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MULTIMODAL_MODEL_PATH")?;
        let mmproj_path = std::env::var("MOM_LLAMA_MM_PROJ_PATH")?;
        let image_path = std::env::var("MOM_LLAMA_TEST_IMAGE_PATH")?;
        let image = std::fs::read(image_path)?;
        let audio = one_second_tone_wav();
        let mut config = NativeModelConfig::local(PathBuf::from(model_path));
        config.mmproj_path = Some(PathBuf::from(mmproj_path));
        config.device = NativeDevice::Auto;
        config.context_tokens = 4096;
        config.batch_tokens = 512;
        config.max_sequences = 4;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let status = handle.status();
        let descriptor = status
            .descriptor
            .as_ref()
            .expect("real multimodal model exposes an inspected descriptor");
        assert!(
            descriptor
                .capabilities
                .media_kinds
                .contains(&MediaKind::Image)
        );
        assert!(
            descriptor
                .capabilities
                .media_kinds
                .contains(&MediaKind::Audio)
        );

        let messages = vec![ChatMessage {
            role: ChatRole::User,
            content:
                "Continue the manuscript with one short phrase informed by the image and audio."
                    .to_string(),
        }];
        let cases = (0..4)
            .map(|index| GenerationCase {
                case_id: format!("alternative-{index}"),
                input: GenerationInput::Chat {
                    messages: messages.clone(),
                    template: ChatTemplateChoice::ModelDefault,
                },
                sampling: SamplingConfig {
                    seed: 41 + index,
                    temperature: 0.7,
                    max_tokens: 4,
                    ..SamplingConfig::default()
                },
                cached_prefix: None,
            })
            .collect::<Vec<_>>();
        let request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "native-real-multimodal-family".to_string(),
            model_id: status.model_id,
            media: vec![
                MediaInput {
                    id: "reference-image".to_string(),
                    kind: MediaKind::Image,
                    mime: "image/png".to_string(),
                    sha256: format!("{:x}", Sha256::digest(&image)),
                    bytes: image,
                },
                MediaInput {
                    id: "reference-audio".to_string(),
                    kind: MediaKind::Audio,
                    mime: "audio/wav".to_string(),
                    sha256: format!("{:x}", Sha256::digest(&audio)),
                    bytes: audio,
                },
            ],
            cases,
        };
        let ticket = handle.generate_batch(request)?;
        let events = ticket.events.clone();
        let outputs = require_ready(ticket.wait_timeout(Duration::from_mins(10))?)?;
        assert_eq!(outputs.len(), 4);
        assert!(outputs.iter().all(|output| {
            output.real_engine_invoked
                && !output.fake_fixture
                && output.metrics.shared_prefix_tokens > 0
                && output.metrics.cache.batch_shared_prefix_tokens
                    == output.metrics.shared_prefix_tokens
        }));
        let events = events.try_iter().collect::<Vec<_>>();
        for index in 0..4 {
            assert!(events.iter().any(|event| {
                event.input_index == index
                    && matches!(
                        event.event,
                        GenerationEventKind::State {
                            state: GenerationState::Completed | GenerationState::Cancelled
                        }
                    )
            }));
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH and a real local GGUF"]
    fn real_completion_text_tokens_batch_and_capabilities() -> Result<(), Box<dyn std::error::Error>>
    {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MODEL_PATH")?;
        let mut config = NativeModelConfig::local(PathBuf::from(model_path));
        config.device = NativeDevice::Cpu;
        config.max_sequences = 2;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let status = handle.status();
        let descriptor = status
            .descriptor
            .as_ref()
            .expect("loaded models expose an inspected descriptor");
        assert!(descriptor.stable_model_id.starts_with("sha256:"));
        assert!(
            descriptor
                .capabilities
                .prompt_forms
                .contains(&PromptForm::Completion)
        );
        assert!(
            !descriptor
                .capabilities
                .prompt_forms
                .contains(&PromptForm::FillInMiddle)
        );
        assert_eq!(
            descriptor.capabilities.exact.declaration,
            CapabilityDeclarationStatus::Inspected
        );
        assert!(descriptor.capabilities.exact.outputs.generated_token_ids);
        assert!(
            descriptor
                .capabilities
                .exact
                .outputs
                .probability_stages
                .is_empty()
        );

        let exact_text = "  Once upon a time\n".to_string();
        let prepared_text = handle.prepare_input(GenerationInput::Completion {
            prompts: vec![CompletionPrompt::Text {
                text: exact_text.clone(),
                special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
            }],
        })?;
        assert_eq!(
            prepared_text[0].source_sha256,
            format!("{:x}", Sha256::digest(exact_text.as_bytes()))
        );
        let exact_tokens = prepared_text[0].token_ids.clone();
        let prepared_tokens = handle.prepare_input(GenerationInput::Completion {
            prompts: vec![CompletionPrompt::Tokens {
                token_ids: exact_tokens.clone(),
            }],
        })?;
        assert_eq!(prepared_tokens[0].token_ids, exact_tokens);
        assert_eq!(
            prepared_tokens[0].token_policy,
            PromptTokenPolicy::ExactTokenIds
        );

        let ticket = handle.generate(GenerationRequest {
            request_id: "native-completion-batch".to_string(),
            model_id: status.model_id,
            input: GenerationInput::Completion {
                prompts: vec![
                    CompletionPrompt::Text {
                        text: exact_text,
                        special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
                    },
                    CompletionPrompt::Tokens {
                        token_ids: exact_tokens.clone(),
                    },
                ],
            },
            sampling: SamplingConfig {
                seed: 7,
                temperature: 0.0,
                max_tokens: 4,
                ..SamplingConfig::default()
            },
            media: Vec::new(),
            cached_prefix: None,
        })?;
        let event_rx = ticket.events.clone();
        let outputs = require_ready(ticket.wait_timeout(Duration::from_mins(2))?)?;
        let events = event_rx.try_iter().collect::<Vec<_>>();
        assert_eq!(outputs.len(), 2);
        assert_eq!(outputs[0].input_index, 0);
        assert_eq!(outputs[0].branch_id, "completion-0");
        assert_eq!(outputs[1].input_index, 1);
        assert_eq!(outputs[1].branch_id, "completion-1");
        assert!(outputs.iter().all(|output| output.real_engine_invoked));
        assert!(outputs.iter().all(|output| {
            output.generated_token_ids.len() == output.metrics.completion_tokens
                && output.token_observations.is_none()
        }));
        for input_index in 0..2 {
            let indexes = events
                .iter()
                .filter(|event| event.input_index == input_index)
                .map(|event| event.event_index)
                .collect::<Vec<_>>();
            assert!(!indexes.is_empty());
            assert!(indexes.windows(2).all(|pair| pair[0] < pair[1]));
        }

        let family_request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "native-raw-family".to_string(),
            model_id: descriptor.model_id.clone(),
            media: Vec::new(),
            cases: vec![
                GenerationCase {
                    case_id: "seed-41".to_string(),
                    input: GenerationInput::Completion {
                        prompts: vec![CompletionPrompt::Tokens {
                            token_ids: exact_tokens.clone(),
                        }],
                    },
                    sampling: SamplingConfig {
                        seed: 41,
                        max_tokens: 4,
                        ..SamplingConfig::default()
                    },
                    cached_prefix: None,
                },
                GenerationCase {
                    case_id: "seed-42".to_string(),
                    input: GenerationInput::Completion {
                        prompts: vec![CompletionPrompt::Tokens {
                            token_ids: exact_tokens.clone(),
                        }],
                    },
                    sampling: SamplingConfig {
                        seed: 42,
                        max_tokens: 4,
                        ..SamplingConfig::default()
                    },
                    cached_prefix: None,
                },
            ],
        };
        let family_ticket = handle.generate_batch(family_request.clone())?;
        let family_event_rx = family_ticket.events.clone();
        let verified = require_ready(family_ticket.wait_verified_timeout(Duration::from_mins(2))?)?;
        let family_events = family_event_rx.try_iter().collect::<Vec<_>>();
        let family_outputs = verified.outputs();
        assert_eq!(verified.request(), &family_request);
        assert_eq!(verified.model_fingerprint().model_id, descriptor.model_id);
        assert!(verified.events().len() >= family_events.len());
        assert_eq!(
            verified.terminal_sampled_token_ids().len(),
            family_outputs.len()
        );
        for (output, terminal_token_id) in family_outputs
            .iter()
            .zip(verified.terminal_sampled_token_ids())
        {
            assert_eq!(
                terminal_token_id.is_some(),
                output.finish_reason == "end_of_generation"
            );
        }
        assert_eq!(family_outputs[0].branch_id, "seed-41");
        assert_eq!(family_outputs[1].branch_id, "seed-42");
        assert!(family_outputs.iter().all(|output| {
            output.metrics.cache.batch_shared_prefix_tokens == exact_tokens.len() - 1
        }));
        for case_id in ["seed-41", "seed-42"] {
            let terminals = family_events
                .iter()
                .filter(|event| {
                    event.branch_id == case_id
                        && matches!(
                            event.event,
                            GenerationEventKind::State {
                                state: GenerationState::Completed
                                    | GenerationState::Cancelled
                                    | GenerationState::Failed
                            }
                        )
                })
                .count();
            assert_eq!(terminals, 1);
        }
        for case_id in ["seed-41", "seed-42"] {
            let retained = verified
                .events()
                .iter()
                .filter(|event| event.branch_id == case_id)
                .collect::<Vec<_>>();
            assert!(
                retained
                    .iter()
                    .enumerate()
                    .all(|(index, event)| event.event_index == index as u64)
            );
            assert_eq!(
                retained
                    .iter()
                    .filter(|event| {
                        matches!(
                            event.event,
                            GenerationEventKind::State {
                                state: GenerationState::Completed | GenerationState::Cancelled
                            }
                        )
                    })
                    .count(),
                1
            );
        }

        let mut legacy_request = family_request;
        legacy_request.request_id = "native-raw-family-legacy".to_string();
        let legacy_outputs = require_ready(
            handle
                .generate_batch(legacy_request)?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        for (sealed, legacy) in family_outputs.iter().zip(&legacy_outputs) {
            assert_eq!(sealed.branch_id, legacy.branch_id);
            assert_eq!(sealed.generated_token_ids, legacy.generated_token_ids);
            assert_eq!(sealed.text, legacy.text);
            assert_eq!(sealed.state, legacy.state);
            assert_eq!(sealed.finish_reason, legacy.finish_reason);
        }

        let default_seed_request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "native-default-seed-strict".to_string(),
            model_id: descriptor.model_id.clone(),
            media: Vec::new(),
            cases: vec![GenerationCase {
                case_id: "default-seed".to_string(),
                input: GenerationInput::Completion {
                    prompts: vec![CompletionPrompt::Tokens {
                        token_ids: exact_tokens.clone(),
                    }],
                },
                sampling: SamplingConfig {
                    max_tokens: 1,
                    ..SamplingConfig::default()
                },
                cached_prefix: None,
            }],
        };
        let default_seed_error = handle
            .generate_batch(default_seed_request.clone())?
            .wait_verified_timeout(Duration::from_mins(2))
            .expect_err("llama.cpp's randomized seed sentinel must stay unverified");
        assert_eq!(
            default_seed_error.code,
            NativeErrorCode::UnsupportedParameter
        );
        let mut legacy_default_seed_request = default_seed_request;
        legacy_default_seed_request.request_id = "native-default-seed-legacy".to_string();
        let legacy_default_seed_outputs = require_ready(
            handle
                .generate_batch(legacy_default_seed_request)?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(legacy_default_seed_outputs.len(), 1);
        assert!(legacy_default_seed_outputs[0].real_engine_invoked);

        assert!(exact_tokens.len() >= 2);
        let alternate_tokens = handle.prepare_input(GenerationInput::Completion {
            prompts: vec![CompletionPrompt::Text {
                text: "Unrelated cache source".to_string(),
                special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
            }],
        })?[0]
            .token_ids
            .clone();
        let source_token = alternate_tokens
            .into_iter()
            .find(|token_id| *token_id != exact_tokens[0])
            .expect("alternate text must contain a token distinct from the target prefix");
        let cache_source_request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "native-forged-cache-source".to_string(),
            model_id: descriptor.model_id.clone(),
            media: Vec::new(),
            cases: vec![GenerationCase {
                case_id: "source".to_string(),
                input: GenerationInput::Completion {
                    prompts: vec![CompletionPrompt::Tokens {
                        token_ids: vec![source_token],
                    }],
                },
                sampling: SamplingConfig {
                    seed: 73,
                    temperature: 0.0,
                    max_tokens: 1,
                    ..SamplingConfig::default()
                },
                cached_prefix: None,
            }],
        };
        require_ready(
            handle
                .generate_batch(cache_source_request)?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        let mut forged_cache = handle.snapshot_sequence(0)?;
        assert_eq!(forged_cache.token_count, 1);
        assert_eq!(forged_cache.token_ids, vec![source_token]);
        forged_cache.token_ids = vec![exact_tokens[0]];

        let forged_request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "native-forged-cache-strict".to_string(),
            model_id: descriptor.model_id.clone(),
            media: Vec::new(),
            cases: vec![GenerationCase {
                case_id: "forged".to_string(),
                input: GenerationInput::Completion {
                    prompts: vec![CompletionPrompt::Tokens {
                        token_ids: exact_tokens.clone(),
                    }],
                },
                sampling: SamplingConfig {
                    seed: 79,
                    temperature: 0.0,
                    max_tokens: 2,
                    ..SamplingConfig::default()
                },
                cached_prefix: Some(forged_cache.clone()),
            }],
        };
        let forged_error = handle
            .generate_batch(forged_request.clone())?
            .wait_verified_timeout(Duration::from_mins(2))
            .expect_err("relabelled public cache bytes must stay unverified");
        assert_eq!(forged_error.code, NativeErrorCode::UnsupportedParameter);

        let mut legacy_forged_request = forged_request;
        legacy_forged_request.request_id = "native-forged-cache-legacy".to_string();
        let legacy_forged_outputs = require_ready(
            handle
                .generate_batch(legacy_forged_request)?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(legacy_forged_outputs.len(), 1);
        assert!(legacy_forged_outputs[0].real_engine_invoked);
        assert_eq!(
            legacy_forged_outputs[0]
                .metrics
                .cache
                .supplied_prefix_tokens,
            1
        );
        assert_eq!(
            legacy_forged_outputs[0]
                .metrics
                .cache
                .restored_prefix_tokens,
            1
        );

        let cancel_ticket = handle.generate(GenerationRequest {
            request_id: "native-completion-cancel".to_string(),
            model_id: descriptor.model_id.clone(),
            input: GenerationInput::Completion {
                prompts: vec![
                    CompletionPrompt::Text {
                        text: "Continue this sentence: The first result".to_string(),
                        special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
                    },
                    CompletionPrompt::Text {
                        text: "Continue this sentence: The cancelled result".to_string(),
                        special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
                    },
                ],
            },
            sampling: SamplingConfig {
                seed: 9,
                temperature: 0.0,
                max_tokens: 8,
                ..SamplingConfig::default()
            },
            media: Vec::new(),
            cached_prefix: None,
        })?;
        assert!(cancel_ticket.cancel_branch("completion-1"));
        let cancelled_outputs = require_ready(cancel_ticket.wait_timeout(Duration::from_mins(2))?)?;
        assert_eq!(cancelled_outputs[0].state, GenerationState::Completed);
        assert_eq!(cancelled_outputs[1].state, GenerationState::Cancelled);

        let error = handle
            .generate(GenerationRequest {
                request_id: "native-fim-blocker".to_string(),
                model_id: descriptor.model_id.clone(),
                input: GenerationInput::FillInMiddle {
                    prefix: "fn main() {".to_string(),
                    suffix: "}".to_string(),
                },
                sampling: SamplingConfig::default(),
                media: Vec::new(),
                cached_prefix: None,
            })
            .expect_err("unverified FIM must fail closed");
        assert_eq!(error.code, NativeErrorCode::UnsupportedPromptForm);
        Ok(())
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH, MOM_LLAMA_MODEL_SHA256, and a real local GGUF"]
    fn real_strict_batch_retains_a_pre_cancelled_case_under_exact_model_binding()
    -> Result<(), Box<dyn std::error::Error>> {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MODEL_PATH")?;
        let model_sha256 = std::env::var("MOM_LLAMA_MODEL_SHA256")?;
        let mut config = NativeModelConfig::local(PathBuf::from(model_path));
        config.expected_model_sha256 = Some(model_sha256.clone());
        config.device = NativeDevice::Cpu;
        config.context_tokens = 512;
        config.batch_tokens = 64;
        config.max_sequences = 2;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let status = handle.status();
        let fingerprint = status
            .fingerprint
            .as_ref()
            .expect("real resident exposes a fingerprint");
        assert_eq!(fingerprint.model_sha256, model_sha256);

        let prepared = handle.prepare_input(GenerationInput::Completion {
            prompts: vec![CompletionPrompt::Text {
                text: "The rain stopped before Mara reached the house.".to_string(),
                special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
            }],
        })?;
        let prompt_tokens = prepared
            .first()
            .expect("one prepared completion")
            .token_ids
            .clone();
        assert!(!prompt_tokens.is_empty());

        let request = GenerationBatchRequest {
            first_word_choices: None,
            request_id: "native-real-strict-mixed-cancel".to_string(),
            model_id: status.model_id,
            media: Vec::new(),
            cases: vec![
                GenerationCase {
                    case_id: "completed".to_string(),
                    input: GenerationInput::Completion {
                        prompts: vec![CompletionPrompt::Tokens {
                            token_ids: prompt_tokens.clone(),
                        }],
                    },
                    sampling: SamplingConfig {
                        seed: 101,
                        temperature: 0.0,
                        max_tokens: 8,
                        ..SamplingConfig::default()
                    },
                    cached_prefix: None,
                },
                GenerationCase {
                    case_id: "cancelled".to_string(),
                    input: GenerationInput::Completion {
                        prompts: vec![CompletionPrompt::Tokens {
                            token_ids: prompt_tokens,
                        }],
                    },
                    sampling: SamplingConfig {
                        seed: 102,
                        temperature: 0.0,
                        max_tokens: 128,
                        ..SamplingConfig::default()
                    },
                    cached_prefix: None,
                },
            ],
        };
        let budget = exact_token_batch_cell_budget(&request)?;
        assert!(budget.fits(512));
        let ticket = handle.generate_batch(request.clone())?;
        assert!(ticket.cancel_branch("cancelled"));
        let verified = require_ready(ticket.wait_verified_timeout(Duration::from_mins(2))?)?;

        assert_eq!(verified.request(), &request);
        assert_eq!(verified.outputs().len(), 2);
        assert_eq!(verified.outputs()[0].state, GenerationState::Completed);
        assert_eq!(verified.outputs()[1].state, GenerationState::Cancelled);
        assert_eq!(verified.outputs()[1].finish_reason, "cancelled");
        assert!(verified.terminal_sampled_token_ids()[1].is_none());
        assert_eq!(
            verified.token_piece_traces().len(),
            verified.outputs().len()
        );
        for (index, output) in verified.outputs().iter().enumerate() {
            let trace = &verified.token_piece_traces()[index];
            assert_eq!(
                trace.cumulative_boundaries().len(),
                output.generated_token_ids.len() + 1
            );
            assert_eq!(trace.cumulative_boundaries().first(), Some(&0));
            assert_eq!(
                trace.cumulative_boundaries().last().copied(),
                Some(u64::try_from(trace.raw_piece_bytes().len())?)
            );
            assert_eq!(
                strict_verified_utf8_bytes(trace.raw_piece_bytes())?,
                output.text
            );
            let terminal_count = verified
                .events()
                .iter()
                .filter(|event| {
                    event.input_index == index
                        && matches!(
                            event.event,
                            GenerationEventKind::State {
                                state: GenerationState::Completed | GenerationState::Cancelled
                            }
                        )
                })
                .count();
            assert_eq!(terminal_count, 1);
            assert!(output.real_engine_invoked);
            assert!(!output.fake_fixture);
            assert_eq!(output.transport, NativeTransport::InProcess);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH and a real local GGUF"]
    fn real_per_token_embeddings_preserve_generation_context()
    -> Result<(), Box<dyn std::error::Error>> {
        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = std::env::var("MOM_LLAMA_MODEL_PATH")?;
        let mut config = NativeModelConfig::local(PathBuf::from(model_path));
        config.device = NativeDevice::Auto;
        config.context_tokens = 512;
        config.batch_tokens = 64;
        config.max_sequences = 1;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let status_before = handle.status();
        let resident_fingerprint = status_before
            .fingerprint
            .clone()
            .expect("loaded model has a resident fingerprint");
        let model_id = status_before.model_id;

        let prepared = handle.prepare_input(GenerationInput::Completion {
            prompts: vec![CompletionPrompt::Text {
                text: "Once upon a time, the locked garden opened at midnight.".to_string(),
                special_tokens: SpecialTokenPolicy::NoBosParseSpecial,
            }],
        })?;
        let mut exact_tokens = prepared[0].token_ids.clone();
        exact_tokens.truncate(8);
        assert!(
            exact_tokens.len() >= 2,
            "the real tokenizer must produce at least two test tokens"
        );

        let generation_request = |request_id: &str| GenerationRequest {
            request_id: request_id.to_string(),
            model_id: model_id.clone(),
            input: GenerationInput::Completion {
                prompts: vec![CompletionPrompt::Tokens {
                    token_ids: exact_tokens.clone(),
                }],
            },
            sampling: SamplingConfig {
                seed: 91,
                temperature: 0.0,
                max_tokens: 2,
                ..SamplingConfig::default()
            },
            media: Vec::new(),
            cached_prefix: None,
        };
        let before = require_ready(
            handle
                .generate(generation_request("embedding-baseline-before"))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;

        let input_tokens = [exact_tokens.clone(), exact_tokens[..2].to_vec()];
        let cancelled_ticket = handle.embed_batch(EmbeddingBatchRequest::new(
            "real-cancelled-embedding".to_string(),
            model_id.clone(),
            vec![EmbeddingInput::new(
                "cancelled".to_string(),
                input_tokens[0].clone(),
            )?],
            EmbeddingPooling::None,
            EmbeddingNormalization::None,
        )?)?;
        cancelled_ticket.cancel();
        assert_eq!(
            cancelled_ticket
                .wait_verified_timeout(Duration::from_mins(2))
                .expect_err("cancelled real embeddings cannot mint a seal")
                .code,
            NativeErrorCode::Cancelled
        );
        assert_eq!(
            handle
                .status()
                .descriptor
                .as_ref()
                .expect("loaded model descriptor remains present")
                .capabilities
                .exact
                .evidence
                .embeddings
                .declaration(),
            CapabilityDeclarationStatus::Unreported,
            "failed authority must not publish embedding capability status"
        );

        let verified_embedding = require_ready(
            handle
                .embed_batch(EmbeddingBatchRequest::new(
                    "real-per-token-embedding".to_string(),
                    model_id.clone(),
                    vec![
                        EmbeddingInput::new("full".to_string(), input_tokens[0].clone())?,
                        EmbeddingInput::new("prefix".to_string(), input_tokens[1].clone())?,
                    ],
                    EmbeddingPooling::None,
                    EmbeddingNormalization::None,
                )?)?
                .wait_verified_timeout(Duration::from_mins(2))?,
        )?;
        let embedding = verified_embedding.output();

        assert_eq!(embedding.request_id(), "real-per-token-embedding");
        assert_eq!(embedding.model_id(), model_id);
        assert_eq!(embedding.config().pooling(), EmbeddingPooling::None);
        assert!(embedding.config().dimensions() > 0);
        assert_eq!(embedding.outputs().len(), input_tokens.len());
        for (index, (output, expected_tokens)) in embedding
            .outputs()
            .iter()
            .zip(input_tokens.iter())
            .enumerate()
        {
            assert_eq!(output.input_index(), index);
            assert_eq!(output.token_ids(), expected_tokens);
            assert_eq!(output.row_count() as usize, expected_tokens.len());
            assert_eq!(
                output.values().len(),
                expected_tokens.len() * embedding.config().dimensions() as usize
            );
            assert!(output.values().iter().all(|value| value.is_finite()));
            assert_eq!(
                output
                    .values()
                    .chunks_exact(embedding.config().dimensions() as usize)
                    .count(),
                expected_tokens.len()
            );
        }
        assert_eq!(embedding.evidence().transport(), NativeTransport::InProcess);
        assert!(embedding.evidence().real_engine_invoked());
        assert!(!embedding.evidence().fake_fixture());
        assert_eq!(
            embedding.model_fingerprint().model_sha256,
            resident_fingerprint.model_sha256
        );
        assert_eq!(
            embedding.model_fingerprint().tokenizer_sha256,
            resident_fingerprint.tokenizer_sha256
        );
        assert_eq!(
            embedding.model_fingerprint().batch_tokens,
            exact_tokens.len() as u32
        );
        assert_eq!(embedding.model_fingerprint().max_sequences, 1);
        assert_eq!(
            verified_embedding.execution_fingerprint(),
            embedding.model_fingerprint()
        );
        assert_eq!(
            verified_embedding.resident_model_fingerprint(),
            &resident_fingerprint
        );
        assert_eq!(
            verified_embedding.terminal(),
            VerifiedEmbeddingTerminal::Completed
        );
        assert_eq!(
            verified_embedding.requested_pooling(),
            EmbeddingPooling::None
        );
        assert_eq!(
            verified_embedding.requested_normalization(),
            EmbeddingNormalization::None
        );
        assert_eq!(verified_embedding.resolved_config(), embedding.config());
        assert_eq!(verified_embedding.transport(), NativeTransport::InProcess);
        assert_eq!(verified_embedding.request_sha256().len(), 64);
        assert_eq!(verified_embedding.output_bits_sha256().len(), 64);
        assert_eq!(verified_embedding.ledger_sha256().len(), 64);
        assert_eq!(verified_embedding.owner_call_sequence(), 1);
        assert_ne!(
            embedding.model_fingerprint().kv_layout_sha256,
            resident_fingerprint.kv_layout_sha256
        );

        let status_after_embedding = handle.status();
        assert_eq!(
            status_after_embedding.fingerprint.as_ref(),
            Some(&resident_fingerprint),
            "a temporary embedding context must not replace resident generation identity"
        );
        let embedding_capabilities = status_after_embedding
            .descriptor
            .as_ref()
            .expect("loaded model descriptor remains present")
            .capabilities
            .exact
            .evidence
            .embeddings;
        assert_eq!(
            embedding_capabilities.declaration(),
            CapabilityDeclarationStatus::Inspected
        );
        assert!(embedding_capabilities.pooling().none);
        assert_eq!(
            embedding_capabilities.dimensions(),
            Some(embedding.config().dimensions())
        );

        let after = require_ready(
            handle
                .generate(generation_request("embedding-baseline-after"))?
                .wait_timeout(Duration::from_mins(2))?,
        )?;
        assert_eq!(before.len(), 1);
        assert_eq!(after.len(), 1);
        assert_eq!(before[0].generated_token_ids, after[0].generated_token_ids);
        assert_eq!(before[0].text, after[0].text);
        assert_eq!(before[0].state, after[0].state);
        let joined = owner.shutdown_joined()?;
        assert!(verified_embedding.belongs_to_joined_model(&joined));
        Ok(())
    }

    #[test]
    fn released_foreground_without_running_allows_speculative_readmission() {
        for abandon_command in [false, true] {
            let (handle, command_rx, speculative_rx) =
                test_admission_handle(admission_test_status(), COMMAND_CAPACITY);
            let speculative = handle
                .generate_speculative(admission_generation_request("orphan-watch-speculative"))
                .expect("initial speculative request is admitted");
            let foreground = handle
                .generate(admission_generation_request("orphan-watch-foreground"))
                .expect("foreground preempts the speculative request");
            let unrelated = handle
                .generate(admission_generation_request("unrelated-foreground"))
                .expect("unrelated foreground is admitted after the watched request");
            assert!(speculative.control.snapshot().cancellation_requested);
            assert_eq!(
                foreground.control.snapshot().phase,
                operation_registry::RequestPhase::Queued
            );

            let watched_command = command_rx.recv().expect("watched foreground queues first");
            reject_queued_command(
                command_rx
                    .recv()
                    .expect("unrelated foreground queues second"),
            );
            assert_eq!(
                unrelated
                    .wait()
                    .expect_err("unrelated request is rejected")
                    .code,
                NativeErrorCode::Cancelled
            );
            assert_eq!(
                handle.speculative_admission_status(),
                SpeculativeAdmissionStatus::Occupied,
                "an unrelated release cannot retire the watched foreground"
            );

            let SpeculativeWorkerCommand { command, _permit } = speculative_rx
                .recv()
                .expect("preempted speculative command remains queued");
            reject_queued_command(command);
            assert_eq!(
                speculative
                    .wait()
                    .expect_err("preempted speculative request is rejected")
                    .code,
                NativeErrorCode::Cancelled
            );
            drop(_permit);
            assert_eq!(
                handle.speculative_admission_status(),
                SpeculativeAdmissionStatus::Occupied,
                "releasing the speculative lane does not release its foreground owner"
            );

            if abandon_command {
                drop(watched_command);
            } else {
                reject_queued_command(watched_command);
            }
            assert_eq!(
                foreground.control.snapshot().phase,
                operation_registry::RequestPhase::Released,
                "the actual executor lease releases without a Running transition"
            );
            assert_eq!(
                foreground
                    .wait()
                    .expect_err("foreground returns its actual terminal result")
                    .code,
                if abandon_command {
                    NativeErrorCode::WorkerStopped
                } else {
                    NativeErrorCode::Cancelled
                }
            );

            // Exercise public reservation directly, before a status read can
            // prune the abandoned watch. No elapsed Running latency exists.
            let next = handle
                .generate_speculative(admission_generation_request("readmitted-speculative"))
                .expect("released foreground cannot strand the speculative lane");
            let SpeculativeWorkerCommand { command, _permit } = speculative_rx
                .recv()
                .expect("readmitted speculative command is queued");
            reject_queued_command(command);
            assert_eq!(
                next.wait()
                    .expect_err("readmitted fixture is rejected")
                    .code,
                NativeErrorCode::Cancelled
            );
            assert_eq!(
                handle.speculative_admission_status(),
                SpeculativeAdmissionStatus::Occupied,
                "the newly admitted speculative executor still owns its permit"
            );
            drop(_permit);
            assert_eq!(
                handle.speculative_admission_status(),
                SpeculativeAdmissionStatus::Available
            );
        }
    }

    #[test]
    fn foreground_terminal_reply_keeps_preemption_until_executor_release() {
        let (handle, command_rx, speculative_rx) =
            test_admission_handle(admission_test_status(), COMMAND_CAPACITY);
        let speculative = handle
            .generate_speculative(admission_generation_request("terminal-watch-speculative"))
            .expect("initial speculative request is admitted");
        let foreground = handle
            .generate(admission_generation_request("terminal-watch-foreground"))
            .expect("foreground preempts the speculative request");
        let SpeculativeWorkerCommand { command, _permit } =
            speculative_rx.recv().expect("speculative command queues");
        reject_queued_command(command);
        assert_eq!(
            speculative
                .wait()
                .expect_err("speculative request is rejected")
                .code,
            NativeErrorCode::Cancelled
        );
        drop(_permit);

        let WorkerCommand::GenerateBatch {
            request_lease,
            result_tx,
            ..
        } = command_rx.recv().expect("foreground command queues")
        else {
            panic!("public generation must queue the actual batch command");
        };
        request_lease
            .cancel_queued()
            .expect("actual queued owner becomes terminal");
        assert_eq!(
            foreground.control.snapshot().phase,
            operation_registry::RequestPhase::Terminal
        );
        assert_eq!(
            handle.speculative_admission_status(),
            SpeculativeAdmissionStatus::Occupied,
            "terminal classification alone does not release executor authority"
        );
        result_tx
            .send(Err(NativeError::new(
                NativeErrorCode::Cancelled,
                "terminal owner fixture cancels the admitted request",
            )))
            .expect("actual final reply is delivered");
        assert_eq!(
            foreground
                .wait()
                .expect_err("public ticket sees actual cancellation")
                .code,
            NativeErrorCode::Cancelled
        );
        assert_eq!(
            handle.speculative_admission_status(),
            SpeculativeAdmissionStatus::Occupied,
            "delivery does not substitute for the non-clonable executor lease"
        );
        drop(request_lease);
        assert_eq!(
            handle.speculative_admission_status(),
            SpeculativeAdmissionStatus::Available,
            "only actual executor release retires this preemption watch"
        );
    }

    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH and MOM_LLAMA_MTP_ASSISTANT_PATH"]
    fn real_gemma4_mtp_assistant_reports_acceptance_and_throughput()
    -> Result<(), Box<dyn std::error::Error>> {
        use llama_cpp_2::context::params::LlamaContextType;
        use llama_cpp_2::speculative::{MtpSpeculative, MtpSpeculativeParams};

        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = PathBuf::from(std::env::var("MOM_LLAMA_MODEL_PATH")?);
        let assistant_path = PathBuf::from(std::env::var("MOM_LLAMA_MTP_ASSISTANT_PATH")?);
        let backend = backend()?;
        let gpu_layers = if backend.supports_gpu_offload() {
            u32::MAX
        } else {
            0
        };
        let model_params = LlamaModelParams::default().with_n_gpu_layers(gpu_layers);
        let target_model = LlamaModel::load_from_file(backend, &model_path, &model_params)?;
        let assistant_model = LlamaModel::load_from_file(backend, &assistant_path, &model_params)?;
        let target_params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(2048))
            .with_n_batch(256)
            .with_n_ubatch(256)
            .with_n_seq_max(1)
            .with_n_threads(native_thread_count())
            .with_n_threads_batch(native_thread_count())
            .with_kv_unified(true)
            .with_no_perf(false);
        let target_context = target_model.new_context(backend, target_params.clone())?;
        let assistant_params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(2048))
            .with_n_batch(256)
            .with_n_ubatch(256)
            .with_n_seq_max(1)
            .with_n_threads(native_thread_count())
            .with_n_threads_batch(native_thread_count())
            .with_kv_unified(true)
            .with_no_perf(false)
            .with_context_type(LlamaContextType::Mtp);
        let assistant_context = assistant_model.new_context_with_ctx_other(
            backend,
            assistant_params,
            &target_context,
        )?;
        let mtp_max = std::env::var("MOM_LLAMA_MTP_MAX")
            .ok()
            .and_then(|value| value.parse::<i32>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(3);
        let mut speculative = MtpSpeculative::new(
            target_context,
            assistant_context,
            MtpSpeculativeParams {
                n_max: mtp_max,
                n_min: 0,
                p_min: 0.0,
            },
        )?;

        let prompt = "<start_of_turn>user\nReply with one friendly sentence about listening carefully.<end_of_turn>\n<start_of_turn>model\n";
        let prompt_tokens = target_model.str_to_token(prompt, AddBos::Always)?;
        let mut prompt_batch = LlamaBatch::new(prompt_tokens.len(), 1);
        for (position, token) in prompt_tokens.iter().copied().enumerate() {
            prompt_batch.add(
                token,
                position as i32,
                &[0],
                position + 1 == prompt_tokens.len(),
            )?;
        }
        speculative.begin(&prompt_tokens)?;
        let prefill_started = Instant::now();
        speculative.target_context_mut().decode(&mut prompt_batch)?;
        speculative.process(&prompt_batch)?;
        let prefill_ms = prefill_started.elapsed().as_secs_f64() * 1_000.0;

        let sampling = SamplingConfig {
            seed: 0x4d54_5031,
            temperature: 1.0,
            max_tokens: 48,
            ..SamplingConfig::default()
        };
        let mut sampler = build_sampler(&target_model, &sampling);
        let decode_started = Instant::now();
        let mut id_last = sampler.sample(speculative.target_context(), -1);
        let first_token_ms = decode_started.elapsed().as_secs_f64() * 1_000.0;
        let mut output_tokens = vec![id_last];
        let mut n_past = i32::try_from(prompt_tokens.len())?;
        let mut proposed = 0_usize;
        let mut accepted = 0_usize;
        let mut verification_steps = 0_usize;

        while output_tokens.len() < sampling.max_tokens as usize
            && !target_model.is_eog_token(id_last)
        {
            let draft = speculative.draft(n_past, id_last, &[])?;
            proposed = proposed.saturating_add(draft.len());
            verification_steps = verification_steps.saturating_add(1);
            let mut batch = LlamaBatch::new(draft.len() + 1, 1);
            batch.add(id_last, n_past, &[0], true)?;
            for (offset, token) in draft.iter().copied().enumerate() {
                batch.add(token, n_past + 1 + offset as i32, &[0], true)?;
            }
            speculative.target_context_mut().decode(&mut batch)?;
            speculative.process(&batch)?;

            let mut sampled = Vec::with_capacity(draft.len() + 1);
            for row in 0..=draft.len() {
                let token = sampler.sample(speculative.target_context(), row as i32);
                sampled.push(token);
                if row == draft.len() || token != draft[row] {
                    break;
                }
            }
            let accepted_now = sampled.len().saturating_sub(1);
            accepted = accepted.saturating_add(accepted_now);
            speculative.accept(u16::try_from(accepted_now)?)?;
            let rollback_from = n_past
                .saturating_add(1)
                .saturating_add(i32::try_from(accepted_now)?);
            if accepted_now < draft.len() {
                let removed = speculative.target_context_mut().clear_kv_cache_seq(
                    Some(0),
                    Some(u32::try_from(rollback_from)?),
                    None,
                )?;
                if !removed {
                    return Err("target context refused MTP rollback".into());
                }
            }
            n_past = n_past.saturating_add(i32::try_from(sampled.len())?);
            for token in sampled {
                id_last = token;
                output_tokens.push(token);
                if output_tokens.len() >= sampling.max_tokens as usize
                    || target_model.is_eog_token(token)
                {
                    break;
                }
            }
        }
        let decode_ms = decode_started.elapsed().as_secs_f64() * 1_000.0;
        let text = output_tokens
            .iter()
            .take_while(|token| !target_model.is_eog_token(**token))
            .map(|token| generated_token_piece(&target_model, *token))
            .collect::<Result<Vec<_>, _>>()?
            .concat();
        let text = String::from_utf8_lossy(&text).into_owned();

        let mut baseline_context = target_model.new_context(backend, target_params)?;
        let mut baseline_batch = LlamaBatch::new(prompt_tokens.len(), 1);
        for (position, token) in prompt_tokens.iter().copied().enumerate() {
            baseline_batch.add(
                token,
                position as i32,
                &[0],
                position + 1 == prompt_tokens.len(),
            )?;
        }
        baseline_context.decode(&mut baseline_batch)?;
        let mut baseline_sampler = build_sampler(&target_model, &sampling);
        let baseline_started = Instant::now();
        let mut baseline_tokens = Vec::with_capacity(sampling.max_tokens as usize);
        let mut baseline_position = i32::try_from(prompt_tokens.len())?;
        while baseline_tokens.len() < sampling.max_tokens as usize {
            let token = baseline_sampler.sample(&baseline_context, -1);
            if target_model.is_eog_token(token) {
                break;
            }
            baseline_tokens.push(token);
            let mut batch = LlamaBatch::new(1, 1);
            batch.add(token, baseline_position, &[0], true)?;
            baseline_context.decode(&mut batch)?;
            baseline_position = baseline_position.saturating_add(1);
        }
        let baseline_decode_ms = baseline_started.elapsed().as_secs_f64() * 1_000.0;
        let baseline_tokens_per_second =
            baseline_tokens.len() as f64 / (baseline_decode_ms / 1000.0);
        let mtp_tokens_per_second = output_tokens.len() as f64 / (decode_ms / 1000.0);
        println!(
            "GEMMA4_MTP_BENCHMARK {}",
            serde_json::to_string(&serde_json::json!({
                "assistant_path": assistant_path,
                "temperature": sampling.temperature,
                "prefill_ms": prefill_ms,
                "first_token_ms": first_token_ms,
                "decode_ms": decode_ms,
                "completion_tokens": output_tokens.len(),
                "tokens_per_second": mtp_tokens_per_second,
                "baseline_decode_ms": baseline_decode_ms,
                "baseline_completion_tokens": baseline_tokens.len(),
                "baseline_tokens_per_second": baseline_tokens_per_second,
                "mtp_speedup": mtp_tokens_per_second / baseline_tokens_per_second,
                "draft_tokens_proposed": proposed,
                "draft_tokens_accepted": accepted,
                "draft_acceptance_rate": if proposed == 0 { 0.0 } else { accepted as f64 / proposed as f64 },
                "verification_steps": verification_steps,
                "text": text,
            }))?
        );
        assert!(!output_tokens.is_empty());
        assert!(proposed > 0, "MTP assistant proposed no tokens");
        Ok(())
    }

    #[test]
    #[ignore = "requires the real Gemma 4 model, MTP assistant, projector, and audio WAV"]
    fn real_gemma4_mtp_audio_reports_silence_to_streamed_text()
    -> Result<(), Box<dyn std::error::Error>> {
        use llama_cpp_2::context::params::LlamaContextType;
        use llama_cpp_2::speculative::{MtpSpeculative, MtpSpeculativeParams};

        let _real_model_guard = REAL_MODEL_TEST_LOCK.lock().expect("real-model test lock");
        let model_path = PathBuf::from(std::env::var("MOM_LLAMA_MULTIMODAL_MODEL_PATH")?);
        let assistant_path = PathBuf::from(std::env::var("MOM_LLAMA_MTP_ASSISTANT_PATH")?);
        let projector_path = std::env::var("MOM_LLAMA_MM_PROJ_PATH")?;
        let wav_path = PathBuf::from(std::env::var("MOM_LLAMA_TEST_VOICE_WAV")?);
        let wav = std::fs::read(&wav_path)?;
        let data_marker = wav
            .windows(4)
            .position(|window| window == b"data")
            .ok_or("benchmark WAV omitted its data chunk")?;
        let data_start = data_marker.saturating_add(8);
        let pcm = wav
            .get(data_start..)
            .ok_or("benchmark WAV data chunk was truncated")?
            .chunks_exact(2)
            .take(4 * 16_000)
            .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]) as f32 / 32768.0)
            .collect::<Vec<_>>();
        if pcm.len() != 4 * 16_000 {
            return Err("benchmark WAV contains less than four seconds of PCM".into());
        }
        let backend = backend()?;
        let gpu_layers = if backend.supports_gpu_offload() {
            u32::MAX
        } else {
            0
        };
        let model_params = LlamaModelParams::default().with_n_gpu_layers(gpu_layers);
        let target_model = LlamaModel::load_from_file(backend, &model_path, &model_params)?;
        let assistant_model = LlamaModel::load_from_file(backend, &assistant_path, &model_params)?;
        let multimodal = MtmdContext::init_from_file(
            &projector_path,
            &target_model,
            &MtmdContextParams {
                use_gpu: backend.supports_gpu_offload(),
                n_threads: native_thread_count(),
                ..MtmdContextParams::default()
            },
        )?;
        let target_params = LlamaContextParams::default()
            .with_n_ctx(NonZeroU32::new(8192))
            .with_n_batch(256)
            .with_n_ubatch(256)
            .with_n_seq_max(1)
            .with_n_threads(native_thread_count())
            .with_n_threads_batch(native_thread_count())
            .with_kv_unified(true)
            .with_no_perf(false);
        let target_context = target_model.new_context(backend, target_params)?;
        let assistant_context = assistant_model.new_context_with_ctx_other(
            backend,
            LlamaContextParams::default()
                .with_n_ctx(NonZeroU32::new(8192))
                .with_n_batch(256)
                .with_n_ubatch(256)
                .with_n_seq_max(1)
                .with_n_threads(native_thread_count())
                .with_n_threads_batch(native_thread_count())
                .with_kv_unified(true)
                .with_no_perf(false)
                .with_context_type(LlamaContextType::Mtp),
            &target_context,
        )?;
        let mtp_max = std::env::var("MOM_LLAMA_MTP_MAX")
            .ok()
            .and_then(|value| value.parse::<i32>().ok())
            .filter(|value| *value > 0)
            .unwrap_or(3);
        let mut speculative = MtpSpeculative::new(
            target_context,
            assistant_context,
            MtpSpeculativeParams {
                n_max: mtp_max,
                n_min: 0,
                p_min: 0.0,
            },
        )?;

        let marker = mtmd_default_marker();
        let audio_instruction = std::env::var("MOM_LLAMA_MTP_AUDIO_INSTRUCTION")
            .unwrap_or_else(|_| "Reply briefly and naturally to what you hear.".to_string());
        let rendered = render_multimodal_case_prompt(
            &target_model,
            &[MediaInput {
                id: "phone-audio".to_string(),
                kind: MediaKind::Audio,
                mime: "audio/wav".to_string(),
                sha256: format!("{:x}", Sha256::digest(&wav)),
                bytes: Vec::new(),
            }],
            &GenerationInput::Chat {
                messages: vec![ChatMessage {
                    role: ChatRole::User,
                    content: audio_instruction,
                }],
                template: ChatTemplateChoice::ModelDefault,
            },
        )?;
        let (prefix, suffix) = rendered
            .text
            .split_once(marker)
            .ok_or("audio prompt omitted its marker")?;
        let no_bitmaps: Vec<&MtmdBitmap> = Vec::new();
        let prefix_chunks = multimodal.tokenize(
            MtmdInputText {
                text: prefix.to_string(),
                add_special: rendered.add_special,
                parse_special: true,
            },
            &no_bitmaps,
        )?;
        let mut prefix_tokens = Vec::new();
        for index in 0..prefix_chunks.len() {
            let chunk = prefix_chunks
                .get(index)
                .ok_or("audio prefix chunk disappeared")?;
            prefix_tokens.extend_from_slice(
                chunk
                    .text_tokens()
                    .ok_or("audio prefix unexpectedly contained media")?,
            );
        }
        decode_tokens_chunked(
            speculative.target_context_mut(),
            &prefix_tokens,
            0,
            0,
            false,
        )?;
        let bitmap = MtmdBitmap::from_audio_data(&pcm)?;
        let audio_chunks = multimodal.tokenize(
            MtmdInputText {
                text: marker.to_string(),
                add_special: false,
                parse_special: true,
            },
            &[&bitmap],
        )?;
        let next_position = audio_chunks.eval_chunks(
            &multimodal,
            speculative.target_context_mut(),
            i32::try_from(prefix_tokens.len())?,
            0,
            256,
            false,
        )?;
        let suffix_chunks = multimodal.tokenize(
            MtmdInputText {
                text: suffix.to_string(),
                add_special: false,
                parse_special: true,
            },
            &no_bitmaps,
        )?;
        let mut suffix_tokens = Vec::new();
        for index in 0..suffix_chunks.len() {
            let chunk = suffix_chunks
                .get(index)
                .ok_or("audio suffix chunk disappeared")?;
            suffix_tokens.extend_from_slice(
                chunk
                    .text_tokens()
                    .ok_or("audio suffix unexpectedly contained media")?,
            );
        }
        if suffix_tokens.is_empty() {
            return Err("audio suffix produced no tokens".into());
        }
        speculative.begin(&prefix_tokens)?;
        let silence_started = Instant::now();
        let mut suffix_batch = LlamaBatch::new(suffix_tokens.len(), 1);
        for (offset, token) in suffix_tokens.iter().copied().enumerate() {
            suffix_batch.add(
                token,
                next_position + i32::try_from(offset)?,
                &[0],
                offset + 1 == suffix_tokens.len(),
            )?;
        }
        speculative.target_context_mut().decode(&mut suffix_batch)?;
        speculative.process(&suffix_batch)?;

        let sampling = SamplingConfig {
            seed: 0x4155_4449,
            temperature: 1.0,
            max_tokens: 48,
            ..SamplingConfig::default()
        };
        let mut sampler = build_sampler(&target_model, &sampling);
        let mut id_last = sampler.sample(speculative.target_context(), -1);
        let first_token_ms = silence_started.elapsed().as_secs_f64() * 1_000.0;
        let mut output_tokens = vec![id_last];
        let mut n_past = next_position.saturating_add(i32::try_from(suffix_tokens.len())?);
        let mut proposed = 0_usize;
        let mut accepted = 0_usize;
        let mtp_enabled = std::env::var("MOM_LLAMA_MTP_DRAFT")
            .map_or(true, |value| value != "0" && value != "false");
        let mtp_warmup_tokens = std::env::var("MOM_LLAMA_MTP_WARMUP_TOKENS")
            .ok()
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(0);
        let emit = |token: LlamaToken| -> Result<(), Box<dyn std::error::Error>> {
            if target_model.is_eog_token(token) {
                return Ok(());
            }
            let text =
                String::from_utf8_lossy(&generated_token_piece(&target_model, token)?).into_owned();
            println!(
                "VOICE_MTP_DELTA_BENCHMARK {}",
                serde_json::to_string(&serde_json::json!({
                    "silence_elapsed_ms": silence_started.elapsed().as_secs_f64() * 1_000.0,
                    "delta": text,
                }))?
            );
            Ok(())
        };
        emit(id_last)?;
        if mtp_enabled && mtp_warmup_tokens > 1 {
            let catchup_capacity = mtp_warmup_tokens.saturating_sub(1);
            let mut assistant_catchup = LlamaBatch::new(catchup_capacity, 1);
            let mut catchup_tokens = 0_usize;
            while output_tokens.len() < mtp_warmup_tokens
                && output_tokens.len() < sampling.max_tokens as usize
                && !target_model.is_eog_token(id_last)
            {
                assistant_catchup.add(id_last, n_past, &[0], true)?;
                catchup_tokens = catchup_tokens.saturating_add(1);
                let mut target_batch = LlamaBatch::new(1, 1);
                target_batch.add(id_last, n_past, &[0], true)?;
                speculative.target_context_mut().decode(&mut target_batch)?;
                n_past = n_past.saturating_add(1);
                id_last = sampler.sample(speculative.target_context(), -1);
                output_tokens.push(id_last);
                emit(id_last)?;
            }
            if catchup_tokens > 0 {
                speculative.process(&assistant_catchup)?;
            }
        }
        while mtp_enabled
            && output_tokens.len() < sampling.max_tokens as usize
            && !target_model.is_eog_token(id_last)
        {
            let draft = speculative.draft(n_past, id_last, &[])?;
            proposed = proposed.saturating_add(draft.len());
            let mut batch = LlamaBatch::new(draft.len() + 1, 1);
            batch.add(id_last, n_past, &[0], true)?;
            for (offset, token) in draft.iter().copied().enumerate() {
                batch.add(token, n_past + 1 + i32::try_from(offset)?, &[0], true)?;
            }
            speculative.target_context_mut().decode(&mut batch)?;
            speculative.process(&batch)?;
            let mut sampled = Vec::with_capacity(draft.len() + 1);
            for row in 0..=draft.len() {
                let token = sampler.sample(speculative.target_context(), i32::try_from(row)?);
                sampled.push(token);
                if row == draft.len() || token != draft[row] {
                    break;
                }
            }
            let accepted_now = sampled.len().saturating_sub(1);
            accepted = accepted.saturating_add(accepted_now);
            speculative.accept(u16::try_from(accepted_now)?)?;
            if accepted_now < draft.len() {
                let rollback_from = n_past
                    .saturating_add(1)
                    .saturating_add(i32::try_from(accepted_now)?);
                if !speculative.target_context_mut().clear_kv_cache_seq(
                    Some(0),
                    Some(u32::try_from(rollback_from)?),
                    None,
                )? {
                    return Err("target context refused MTP rollback".into());
                }
            }
            n_past = n_past.saturating_add(i32::try_from(sampled.len())?);
            for token in sampled {
                id_last = token;
                output_tokens.push(token);
                emit(token)?;
                if output_tokens.len() >= sampling.max_tokens as usize
                    || target_model.is_eog_token(token)
                {
                    break;
                }
            }
        }
        while !mtp_enabled
            && output_tokens.len() < sampling.max_tokens as usize
            && !target_model.is_eog_token(id_last)
        {
            let mut batch = LlamaBatch::new(1, 1);
            batch.add(id_last, n_past, &[0], true)?;
            speculative.target_context_mut().decode(&mut batch)?;
            n_past = n_past.saturating_add(1);
            id_last = sampler.sample(speculative.target_context(), -1);
            output_tokens.push(id_last);
            emit(id_last)?;
        }
        let total_ms = silence_started.elapsed().as_secs_f64() * 1_000.0;
        println!(
            "GEMMA4_MTP_AUDIO_BENCHMARK {}",
            serde_json::to_string(&serde_json::json!({
                "audio_samples": pcm.len(),
                "mtp_enabled": mtp_enabled,
                "mtp_max": mtp_max,
                "mtp_warmup_tokens": mtp_warmup_tokens,
                "temperature": sampling.temperature,
                "silence_to_first_token_ms": first_token_ms,
                "silence_to_completion_ms": total_ms,
                "completion_tokens": output_tokens.len(),
                "tokens_per_second": output_tokens.len() as f64 / (total_ms / 1000.0),
                "draft_tokens_proposed": proposed,
                "draft_tokens_accepted": accepted,
                "draft_acceptance_rate": if proposed == 0 { 0.0 } else { accepted as f64 / proposed as f64 },
            }))?
        );
        if mtp_enabled {
            assert!(
                proposed > 0,
                "MTP assistant proposed no audio-response tokens"
            );
        }
        Ok(())
    }
}
