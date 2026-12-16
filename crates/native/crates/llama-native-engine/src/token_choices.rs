//! Eight short edges from one logits row. A single bounded root checkpoint
//! supports lookahead without asking recurrent state to rewind partially.
use super::*;
pub use llama_native_types::{TokenChoice, TokenChoicesOutput, TokenChoicesRequest};
use std::collections::BTreeSet;

const MAX_PROMPT_BYTES: usize = 64 * 1024;
const MAX_PATH: usize = 64;
const MAX_CHECKPOINT_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug)]
pub struct TokenChoicesTicket {
    result: Receiver<NativeResult<TokenChoicesOutput>>,
    control: Arc<ActiveRequest>,
}
impl TokenChoicesTicket {
    pub fn cancel(&self) {
        self.control.cancel_all();
    }
    pub fn wait(self) -> NativeResult<TokenChoicesOutput> {
        self.result.recv().map_err(|_| {
            NativeError::new(
                NativeErrorCode::WorkerStopped,
                "native token-choice worker stopped",
            )
        })?
    }
}
impl Drop for TokenChoicesTicket {
    fn drop(&mut self) {
        self.control.cancel_all();
    }
}

impl NativeModelHandle {
    pub fn token_choices(&self, request: TokenChoicesRequest) -> NativeResult<TokenChoicesTicket> {
        if request.prompt.len() > MAX_PROMPT_BYTES || request.path.len() > MAX_PATH {
            return Err(invalid("token-choice prompt or path exceeds its bound"));
        }
        let cancellation = Arc::new(AtomicBool::new(false));
        let (result, receiver) = bounded(1);
        let control = self.inner.admit_command(
            request.request_id.clone(),
            RequestClass::Generation,
            RequestControls::Generation {
                cancellations: vec![("choices".into(), Arc::clone(&cancellation))],
                reasoning_forces: Vec::new(),
            },
            |request_lease| WorkerCommand::TokenChoices {
                request,
                result,
                cancellation,
                request_lease,
            },
            "submitting token choices",
        )?;
        Ok(TokenChoicesTicket {
            result: receiver,
            control,
        })
    }
}

fn invalid(message: &str) -> NativeError {
    NativeError::new(NativeErrorCode::InvalidConfig, message)
}
fn cancelled() -> NativeError {
    NativeError::new(NativeErrorCode::Cancelled, "token choices cancelled")
}

#[derive(Default)]
pub(super) struct RootCheckpoint {
    prompt: String,
    tokens: Vec<LlamaToken>,
    snapshot: Option<SequenceStateBlob>,
    stable_snapshot: Option<SequenceStateBlob>,
    logits: Vec<f32>,
}

pub(super) fn execute(
    model: &LlamaModel,
    context: &mut LlamaContext<'_>,
    fingerprint: &ModelFingerprint,
    cache: &mut RootCheckpoint,
    request: &TokenChoicesRequest,
    cancellation: &AtomicBool,
) -> NativeResult<TokenChoicesOutput> {
    let stopped = || cancellation.load(Ordering::Acquire);
    if stopped() {
        return Err(cancelled());
    }
    if request
        .path
        .iter()
        .any(|id| *id < 0 || *id >= model.n_vocab() || model.is_eog_token(LlamaToken::new(*id)))
    {
        return Err(invalid(
            "token-choice path contains an invalid or terminal token",
        ));
    }
    let mut root_reused = false;
    let mut prefill_tokens = 0;
    if cache.tokens.is_empty() || cache.prompt != request.prompt {
        let mut tokens = model
            .str_to_token(&request.prompt, AddBos::Always)
            .map_err(|error| native_decode_error("tokenize tree root", error))?;
        if tokens.is_empty() {
            // GPT-style base vocabularies (including Inkling) may explicitly
            // disable BOS insertion. Seed an empty document with the model's
            // own boundary token; never submit an empty llama_decode batch.
            let boundary = [model.token_bos(), model.token_eos()]
                .into_iter()
                .find(|token| token.0 >= 0 && token.0 < model.n_vocab())
                .ok_or_else(|| {
                    invalid("empty tree root requires a model document-boundary token")
                })?;
            tokens.push(boundary);
        }
        if tokens.len() + MAX_PATH >= context.n_ctx() as usize {
            return Err(NativeError::new(
                NativeErrorCode::PromptTooLarge,
                "tree root exceeds the resident context",
            ));
        }
        context.clear_kv_cache();
        let stable_count = tokens.len().saturating_sub(8);
        let mut start = 0;
        if let Some(stable) = &cache.stable_snapshot
            && stable.token_count <= stable_count
            && tokens
                .iter()
                .take(stable.token_count)
                .map(|token| token.0)
                .eq(stable.token_ids.iter().copied())
            && state_buffer::import_sequence(context, fingerprint, stable, 0)?
        {
            start = stable.token_count;
            root_reused = true;
        }
        prefill_tokens = tokens.len() - start;
        // Keep a short undecoded tail in the stable checkpoint: ordinary typing
        // can merge the last BPE pieces without invalidating the long prefix.
        if stable_count > start {
            decode_tokens_chunked_cancellable(
                context,
                &tokens[start..stable_count],
                0,
                start as i32,
                false,
                stopped,
            )?;
        }
        let stable_snapshot = if stable_count > 0 {
            state_buffer::export_sequence_bounded_while(
                context,
                fingerprint,
                0,
                stable_count,
                tokens[..stable_count].iter().map(|token| token.0).collect(),
                MAX_CHECKPOINT_BYTES / 2,
                &|| !stopped(),
            )?
        } else {
            None
        };
        decode_tokens_chunked_cancellable(
            context,
            &tokens[stable_count..],
            0,
            stable_count as i32,
            true,
            stopped,
        )?;
        let logits = context.get_logits().to_vec();
        let snapshot = state_buffer::export_sequence_bounded_while(
            context,
            fingerprint,
            0,
            tokens.len(),
            tokens.iter().map(|token| token.0).collect(),
            MAX_CHECKPOINT_BYTES / 2,
            &|| !stopped(),
        )?;
        if stopped() {
            return Err(cancelled());
        }
        *cache = RootCheckpoint {
            prompt: request.prompt.clone(),
            tokens,
            snapshot,
            stable_snapshot,
            logits,
        };
    }
    let mut checkpoint_reused = root_reused;
    let logits = if request.path.is_empty() {
        cache.logits.clone()
    } else {
        context.clear_kv_cache();
        checkpoint_reused = false;
        if let Some(snapshot) = &cache.snapshot {
            checkpoint_reused = state_buffer::import_sequence(context, fingerprint, snapshot, 0)?;
        }
        if !checkpoint_reused {
            decode_tokens_chunked_cancellable(context, &cache.tokens, 0, 0, false, stopped)?;
        }
        let path = request
            .path
            .iter()
            .copied()
            .map(LlamaToken::new)
            .collect::<Vec<_>>();
        decode_tokens_chunked_cancellable(
            context,
            &path,
            0,
            cache.tokens.len() as i32,
            true,
            stopped,
        )?;
        context.get_logits().to_vec()
    };
    if stopped() {
        return Err(cancelled());
    }
    let mut ranked = logits
        .iter()
        .copied()
        .enumerate()
        .filter(|(_, logit)| logit.is_finite())
        .collect::<Vec<_>>();
    ranked.sort_unstable_by(|(a, x), (b, y)| y.total_cmp(x).then(a.cmp(b)));
    let mut texts = BTreeSet::new();
    let mut choices = Vec::with_capacity(8);
    for (id, _) in ranked {
        let token = LlamaToken::new(id as i32);
        if model.is_eog_token(token)
            || [
                llama_cpp_2::token_type::LlamaTokenAttr::Unknown,
                llama_cpp_2::token_type::LlamaTokenAttr::Unused,
                llama_cpp_2::token_type::LlamaTokenAttr::Control,
                llama_cpp_2::token_type::LlamaTokenAttr::UserDefined,
            ]
            .into_iter()
            .any(|attribute| model.token_attr(token).contains(attribute))
        {
            continue;
        }
        let Ok(bytes) = model.token_to_piece_bytes(token, 256, false, None) else {
            continue;
        };
        let Ok(text) = String::from_utf8(bytes) else {
            continue;
        };
        if !displayable(&text, request.single_line) || !texts.insert(text.clone()) {
            continue;
        }
        choices.push(TokenChoice {
            token_id: id as i32,
            text,
        });
        if choices.len() == 8 {
            break;
        }
    }
    Ok(TokenChoicesOutput {
        request_id: request.request_id.clone(),
        choices,
        prompt_tokens: cache.tokens.len(),
        prefill_tokens,
        checkpoint_reused,
    })
}

fn displayable(text: &str, single_line: bool) -> bool {
    !text.is_empty()
        && text.len() <= 128
        && !text.chars().any(|c| {
            (c.is_control() && c != '\n' && c != '\t')
                || c == '\u{fffd}'
                || (single_line && (c == '\n' || c == '\r'))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn edges_preserve_spaces_subwords_and_unicode() {
        for text in [" the", "ing", "é", " ", ".", "\n"] {
            assert!(displayable(text, false));
        }
        for text in ["", "\u{0}", "\u{fffd}", "\n"] {
            assert!(!displayable(text, true));
        }
    }
    #[test]
    #[ignore = "requires MOM_LLAMA_MODEL_PATH pointing to a hybrid GGUF"]
    fn real_hybrid_tree_expands_three_levels_without_partial_rewinds()
    -> Result<(), Box<dyn std::error::Error>> {
        let _guard = crate::tests::REAL_MODEL_TEST_LOCK
            .lock()
            .expect("real-model lock");
        let mut config = NativeModelConfig::local(std::env::var("MOM_LLAMA_MODEL_PATH")?.into());
        config.device = NativeDevice::Auto;
        config.context_tokens = 4096;
        let owner = NativeModelOwner::load(config)?;
        let handle = owner.handle();
        let prompt =
            "The old observatory stood above the winter harbor, and every night its brass dome";
        let started = Instant::now();
        let mut queue = VecDeque::from([Vec::<i32>::new()]);
        let mut nodes = 0;
        let mut first = None;
        let mut reused = 0;
        while let Some(path) = queue.pop_front() {
            let output = handle
                .token_choices(TokenChoicesRequest {
                    request_id: format!("tree-{nodes}"),
                    prompt: prompt.into(),
                    path: path.clone(),
                    single_line: true,
                })?
                .wait()?;
            assert_eq!(output.choices.len(), 8);
            assert_eq!(
                output
                    .choices
                    .iter()
                    .map(|edge| edge.token_id)
                    .collect::<BTreeSet<_>>()
                    .len(),
                8
            );
            assert!(
                output
                    .choices
                    .iter()
                    .all(|edge| displayable(&edge.text, true))
            );
            if path.is_empty() {
                eprintln!(
                    "tree root choices ready in {} ms",
                    started.elapsed().as_millis()
                );
                first = Some(output.choices.clone());
            } else if output.checkpoint_reused {
                reused += 1;
            }
            if path.len() < 2 {
                for edge in output.choices {
                    let mut child = path.clone();
                    child.push(edge.token_id);
                    queue.push_back(child);
                }
            }
            nodes += 1;
        }
        assert_eq!(nodes, 73);
        assert_eq!(
            reused, 72,
            "lookahead must reuse its bounded root checkpoint on this model"
        );
        let repeated = handle
            .token_choices(TokenChoicesRequest {
                request_id: "tree-repeat".into(),
                prompt: prompt.into(),
                path: vec![],
                single_line: true,
            })?
            .wait()?;
        assert_eq!(Some(repeated.choices), first);
        eprintln!(
            "tree 584 edges ready in {} ms; {reused} checkpoint restores",
            started.elapsed().as_millis()
        );
        let grown = format!("{prompt} gathered a new skin of salt");
        let query = |id: &str, text: &str| {
            handle
                .token_choices(TokenChoicesRequest {
                    request_id: id.into(),
                    prompt: text.into(),
                    path: vec![],
                    single_line: true,
                })?
                .wait()
        };
        let warm = query("tree-typed", &grown)?;
        assert!(warm.checkpoint_reused);
        assert!(warm.prefill_tokens < warm.prompt_tokens);
        let _ = query("tree-other-document", "A different document begins here.")?;
        let cold = query("tree-cold-parity", &grown)?;
        assert_eq!(
            warm.choices, cold.choices,
            "typing prefix reuse must match a cold evaluation"
        );
        eprintln!(
            "typing replayed {} of {} prompt tokens",
            warm.prefill_tokens, warm.prompt_tokens
        );
        let empty = query("tree-empty-document", "")?;
        assert_eq!(empty.choices.len(), 8);
        assert!(empty.prompt_tokens > 0);
        assert_eq!(empty.choices, query("tree-empty-repeat", "")?.choices);
        eprintln!(
            "empty document produced eight choices from {} boundary token(s)",
            empty.prompt_tokens
        );
        owner.shutdown_joined()?;
        Ok(())
    }
}
