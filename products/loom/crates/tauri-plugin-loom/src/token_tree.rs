//! Transient local lookahead. Only the editor's explicit key action writes text.
use super::*;
use llama_native_types::{TokenChoicesOutput, TokenChoicesRequest};
use loom_backend_llama::NativeModelHandle;

#[derive(Debug, Default)]
pub(super) struct TreeOwner {
    active: Mutex<Option<(String, NativeModelHandle)>>,
}
struct ActiveNode<'a>(&'a TreeOwner);
impl Drop for ActiveNode<'_> {
    fn drop(&mut self) {
        if let Ok(mut active) = self.0.active.lock() {
            *active = None;
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct NodeRequest {
    project_id: String,
    session_id: String,
    model_id: String,
    request: TokenChoicesRequest,
}

#[tauri::command]
pub(crate) async fn token_tree_node<R: Runtime>(
    app: AppHandle<R>,
    input: NodeRequest,
) -> Result<TokenChoicesOutput, IpcFailure> {
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<PluginState>();
        let _application = lock_application_admission(&state, "growing token choices")?;
        let _model = lock_model_lifecycle(&state)?;
        let loaded = loaded_model(&state)?;
        if loaded.descriptor.stable_model_id != input.model_id {
            return Err(IpcFailure::new(
                "tree_model_changed",
                "The writing model changed",
                false,
            ));
        }
        let authorized = AuthorizedWeaveModel::bind(
            ValidatedWeavePolicy::AutomaticV2,
            loaded.clone(),
            &state.build_model_policy,
        )?;
        {
            let mut session = lock_session(&state)?;
            authorized.admit(&session.agency)?;
            require_bound_store(&mut session, &input.project_id, &input.session_id)?;
        }
        let handle = state
            .native_runtime
            .acquire_research_handle(&loaded.profile)
            .map_err(|error| IpcFailure::new("tree_native_unavailable", error.to_string(), true))?;
        {
            let mut active = state.token_tree.active.lock().map_err(|_| {
                IpcFailure::new(
                    "tree_owner_failed",
                    "Token-tree ownership is unavailable",
                    false,
                )
            })?;
            if active.is_some() {
                return Err(IpcFailure::new("tree_busy", "Token choices are busy", true));
            }
            *active = Some((input.request.request_id.clone(), handle.clone()));
        }
        let _active = ActiveNode(&state.token_tree);
        let ticket = handle
            .token_choices(input.request)
            .map_err(|error| IpcFailure::new("tree_generation_failed", error.to_string(), true))?;
        ticket
            .wait()
            .map_err(|error| IpcFailure::new("tree_generation_failed", error.to_string(), true))
    })
    .await
    .map_err(|error| IpcFailure::new("tree_worker_failed", error.to_string(), false))?
}

#[tauri::command]
#[allow(clippy::needless_pass_by_value)] // Tauri command owns deserialized arguments.
pub(crate) fn token_tree_cancel(
    state: State<'_, PluginState>,
    request_id: String,
) -> Result<(), IpcFailure> {
    let active = state.token_tree.active.lock().map_err(|_| {
        IpcFailure::new(
            "tree_owner_failed",
            "Token-tree ownership is unavailable",
            false,
        )
    })?;
    if let Some((id, handle)) = active.as_ref().filter(|(id, _)| *id == request_id) {
        handle.cancel(id, None);
    }
    Ok(())
}
