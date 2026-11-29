use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::Duration;
use std::{
    collections::{HashMap, HashSet},
    io,
};

use crossbeam_channel::Sender;
use orca_core::cancel::{OperationId, OperationIdAllocator};

use crate::prestart_mcp::{McpServers, PrestartedMcp};
use crate::process_interrupt::ProcessInterruptHandle;
use crate::protocol::{
    SubmitToken, TuiEvent, TuiInteractionKey, TuiInteractionKind, TuiInteractionResponse,
};
use crate::surface_projection::TuiStreamDeliveryWatermark;

/// Presentation-side correlation for a typed runtime surface operation.
///
/// This handle intentionally exposes no legacy operation handle, interaction
/// broker, or generation control to the typed surface client.
#[derive(Clone, Debug)]
pub(crate) struct TuiSurfaceTaskControl {
    hosted: Arc<HostedOperationState>,
    surface_ids: Arc<OperationIdAllocator>,
    process_interrupt: ProcessInterruptHandle,
    user_config_dir: Option<PathBuf>,
    pub(crate) last_valid_mcp: Arc<Mutex<Option<crate::protocol::McpAttachmentConfigs>>>,
}

impl TuiSurfaceTaskControl {
    pub(crate) fn new() -> Self {
        Self {
            hosted: Arc::new(HostedOperationState::default()),
            surface_ids: Arc::new(OperationIdAllocator::default()),
            process_interrupt: ProcessInterruptHandle::shared_with_runtime(),
            user_config_dir: None,
            last_valid_mcp: Default::default(),
        }
    }

    pub(crate) fn with_user_config_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.user_config_dir = dir;
        self
    }

    pub(crate) fn user_config_dir(&self) -> Option<&std::path::Path> {
        self.user_config_dir.as_deref()
    }

    #[cfg(test)]
    pub(crate) fn isolated_for_test() -> Self {
        Self::new()
    }
}

#[derive(Debug, Default)]
struct HostedOperationState {
    inner: Mutex<HostedOperationInner>,
    surface_presentation_transition: Mutex<()>,
    settings_order: Mutex<crate::hosted_settings::HostedSettingsOrder>,
    next_settings_sequence: std::sync::atomic::AtomicU64,
    changed: Condvar,
}

#[derive(Debug, Default)]
struct HostedOperationInner {
    surface_active: Option<SurfaceActiveOperation>,
    /// The messages submitted to the controller that threads are handling
    /// now (see [`TuiSurfaceTaskControl::handle_submit`]).
    handling_submits: Vec<HandlingSubmit>,
    /// Interaction bindings for the live child currently shown in the
    /// conversation. This is separate from the parent's active operation so
    /// focusing a child never steals cancellation/background ownership.
    focused_child_surface: Option<SurfaceActiveOperation>,
    followed_surfaces: HashMap<orca_runtime::surface::SurfaceOperationId, SurfaceActiveOperation>,
    follow_recovery: Option<(orca_runtime::surface::SurfaceOperationId, &'static str)>,
    surface_presentation_tasks: Vec<SurfacePresentationTask>,
    surface_activation_armed: bool,
    interrupt_requested: bool,
    background_requested: bool,
    surface_delivery_watermarks:
        HashMap<orca_runtime::surface::SurfaceOperationId, TuiStreamDeliveryWatermark>,
    surface_terminal_deliveries: HashSet<orca_runtime::surface::SurfaceOperationId>,
    queue_event_tx: Arc<Mutex<Option<Sender<TuiEvent>>>>,
    queue_runtime: Option<orca_runtime::runtime_host::RuntimeThreadHandle>,
    settings_config: Option<Arc<Mutex<orca_core::config::RunConfig>>>,
    settings_target_thread_id: Option<String>,
    settings_restricted: bool,
    queue_watcher_stop: Option<Arc<AtomicBool>>,
    queue_interactions: HashMap<TuiInteractionKey, PendingQueueInteraction>,
    queue_interactions_closed: bool,
    /// The MCP servers that started with the TUI, until a thread takes them.
    prestart_mcp: Option<PrestartedMcp>,
    /// Whether those servers wait for first-run setup to be done before
    /// they start.
    mcp_prestart_held: bool,
    /// Where `/mcp` saves and deletes MCP logins: the config's
    /// `mcp_credentials_path`.
    mcp_credentials_path: Option<PathBuf>,
    /// What is on screen, once the controller has started. The dispatcher
    /// changes it without waiting for the controller.
    view: Option<crate::hosted_view::HostedView>,
    shutdown: bool,
}

#[derive(Debug)]
struct PendingQueueInteraction {
    thread_id: String,
    event: TuiEvent,
    response: std::sync::mpsc::SyncSender<io::Result<TuiInteractionResponse>>,
}

/// A message submitted to the controller, as the thread handling it knows it.
#[derive(Debug)]
struct HandlingSubmit {
    thread: std::thread::ThreadId,
    token: Option<SubmitToken>,
    /// Whether an operation has become active for it.
    operation_active: bool,
}

/// Ends the handling of a submit that [`TuiSurfaceTaskControl::handle_submit`]
/// began, when it goes out of scope.
pub(crate) struct SubmitHandling<'a> {
    control: &'a TuiSurfaceTaskControl,
}

impl SubmitHandling<'_> {
    /// Whether an operation became active for the submit.
    pub(crate) fn operation_became_active(&self) -> bool {
        let thread = std::thread::current().id();
        self.control
            .lock_hosted()
            .handling_submits
            .iter()
            .rev()
            .find(|submit| submit.thread == thread)
            .is_some_and(|submit| submit.operation_active)
    }
}

impl Drop for SubmitHandling<'_> {
    fn drop(&mut self) {
        let thread = std::thread::current().id();
        let mut hosted = self.control.lock_hosted();
        // The thread's latest: a submit handled inside another ends first.
        if let Some(index) = hosted
            .handling_submits
            .iter()
            .rposition(|submit| submit.thread == thread)
        {
            hosted.handling_submits.remove(index);
        }
    }
}

#[derive(Debug)]
struct SurfacePresentationTask {
    operation_id: orca_runtime::surface::SurfaceOperationId,
    cancelled: Arc<AtomicBool>,
    handle: std::thread::JoinHandle<()>,
}

#[derive(Clone, Debug)]
pub(crate) struct SurfacePresentationCancellation {
    cancelled: Arc<AtomicBool>,
}

impl SurfacePresentationCancellation {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

#[cfg_attr(test, allow(dead_code))]
impl TuiSurfaceTaskControl {
    #[cfg(test)]
    pub(crate) fn current_id(&self) -> Option<OperationId> {
        self.lock_hosted()
            .surface_active
            .as_ref()
            .map(|operation| operation.ui_operation_id)
    }

    #[cfg(test)]
    pub(crate) fn has_pending_interrupt(&self) -> bool {
        self.lock_hosted().interrupt_requested
    }

    /// Notes that the calling thread is handling a message submitted to the
    /// controller, until the returned guard goes out of scope. `token` is the
    /// name the renderer gave the message, if it did. The operations this
    /// thread makes active meanwhile are that message's: they carry the token
    /// ([`Self::submit_token`]), and the guard says whether any became active.
    /// The operations of every other thread, and of this one when it is not
    /// handling a submit, are not.
    pub(crate) fn handle_submit(&self, token: Option<SubmitToken>) -> SubmitHandling<'_> {
        self.lock_hosted().handling_submits.push(HandlingSubmit {
            thread: std::thread::current().id(),
            token,
            operation_active: false,
        });
        SubmitHandling { control: self }
    }

    /// The token of the message the calling thread is handling, if it is
    /// handling one that has a token.
    pub(crate) fn submit_token(&self) -> Option<SubmitToken> {
        let thread = std::thread::current().id();
        self.lock_hosted()
            .handling_submits
            .iter()
            .rev()
            .find(|submit| submit.thread == thread)
            .and_then(|submit| submit.token)
    }

    pub(crate) fn interrupt_current(&self) -> io::Result<bool> {
        // First stop the OS process group directly. A shell blocked in a TCP
        // recv cannot be reached through a degraded session write, and a
        // cancellation token only asks the runtime to stop the next turn.
        self.process_interrupt.force_kill();
        let mut hosted = self.lock_hosted();
        if cancel_surface_if_active_checked(&mut hosted)? {
            return Ok(true);
        }
        drop(hosted);
        if self
            .interrupt_runtime_turn(self.main_or_side_runtime(), false)?
            .is_some()
        {
            return Ok(true);
        }
        let mut hosted = self.lock_hosted();
        if hosted.shutdown || !hosted.surface_activation_armed {
            return Ok(false);
        }
        hosted.interrupt_requested = true;
        Ok(true)
    }

    fn interrupt_runtime_turn(
        &self,
        queue_runtime: Option<orca_runtime::runtime_host::RuntimeThreadHandle>,
        shutting_down: bool,
    ) -> io::Result<Option<orca_runtime::runtime_host::OperationCompletion>> {
        if let Some(runtime) = queue_runtime.filter(|runtime| shutting_down || runtime.is_busy())
            && (shutting_down
                || Self::pause_running_queue(&runtime)
                || !self.lock_hosted().surface_activation_armed)
        {
            if !shutting_down {
                self.cancel_queue_interactions();
            }
            return runtime
                .interrupt_active_with_completion()
                .map_err(|error| io::Error::other(error.to_string()));
        }
        Ok(None)
    }

    fn pause_running_queue(runtime: &orca_runtime::runtime_host::RuntimeThreadHandle) -> bool {
        let snapshot = runtime.subscribe_prompt_queue().borrow().clone();
        let queued_turn = snapshot.running_item().is_some();
        if queued_turn && !snapshot.paused {
            // Persist the pause before waking a blocked interaction. The
            // interaction may be the last thing keeping the active task
            // alive; cancelling it first could let the next FIFO item
            // start before the interrupt command reaches the actor.
            let _ = runtime.prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::Pause {
                expected_revision: snapshot.revision,
            });
        }
        queued_turn
    }

    pub(crate) fn request_background_current(&self) -> bool {
        let mut hosted = self.lock_hosted();
        if hosted.shutdown {
            return false;
        }
        if let Some(surface) = hosted.surface_active.as_mut() {
            surface.background_requested = true;
        } else {
            hosted.background_requested = true;
        }
        drop(hosted);
        self.hosted.changed.notify_all();
        true
    }

    pub(crate) fn queue_prompt(
        &self,
        prompt: String,
        bindings: orca_runtime::mentions::MentionBindings,
        images: Vec<orca_core::conversation::ImageInput>,
    ) -> io::Result<Option<orca_runtime::prompt_queue::PromptQueueSnapshot>> {
        let surface = self.lock_hosted().surface_active.clone();
        let Some(surface) = surface else {
            return Ok(None);
        };
        surface
            .client
            .prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::Add {
                input: orca_runtime::prompt_queue::PromptQueueInput {
                    text: prompt,
                    mention_bindings: bindings,
                    images,
                },
            })
            .map(Some)
            .map_err(|error| io::Error::other(format!("runtime prompt queue failed: {error:?}")))
    }

    /// `Ctrl+Enter` while a turn runs. Plain text joins the running turn
    /// through its steer channel, so the model sees it before its next
    /// request; the runtime's steer carries text only, so a follow-up with
    /// attachments — or one that arrives as the turn ends — is queued ahead
    /// of every other follow-up instead.
    pub(crate) fn submit_now(
        &self,
        prompt: String,
        bindings: orca_runtime::mentions::MentionBindings,
        images: Vec<orca_core::conversation::ImageInput>,
    ) -> io::Result<SubmitNowOutcome> {
        let (surface, runtime) = {
            let hosted = self.lock_hosted();
            // A child in view has the queue bound to its thread; its turn is
            // not the one Ctrl+Enter speaks to.
            let runtime = hosted
                .focused_child_surface
                .is_none()
                .then(|| hosted.queue_runtime.clone())
                .flatten();
            (hosted.surface_active.clone(), runtime)
        };
        // Steering needs only the running turn, which the runtime may have
        // started itself (a queued message, or a wake after background agents
        // finish) without a TUI operation.
        if bindings.is_empty()
            && images.is_empty()
            && runtime.is_some_and(|runtime| steer_running_turn(&runtime, &prompt))
        {
            return Ok(SubmitNowOutcome::Steered);
        }
        let Some(surface) = surface else {
            return Ok(SubmitNowOutcome::NoActiveOperation);
        };
        let queued = surface
            .client
            .prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::Add {
                input: orca_runtime::prompt_queue::PromptQueueInput {
                    text: prompt,
                    mention_bindings: bindings,
                    images,
                },
            })
            .map_err(|error| io::Error::other(format!("runtime prompt queue failed: {error:?}")))?;
        let Some(ordered_ids) = newest_first_order(&queued) else {
            return Ok(SubmitNowOutcome::Queued(queued));
        };
        // A rejected reorder (the queue moved on meanwhile) leaves the
        // follow-up queued last rather than lost.
        let reordered = surface
            .client
            .prompt_queue(orca_runtime::prompt_queue::PromptQueueAction::Reorder {
                expected_revision: queued.revision,
                ordered_ids,
            })
            .unwrap_or(queued);
        Ok(SubmitNowOutcome::Queued(reordered))
    }

    pub(crate) fn prompt_queue_action(
        &self,
        action: orca_runtime::prompt_queue::PromptQueueAction,
    ) -> io::Result<Option<orca_runtime::prompt_queue::PromptQueueSnapshot>> {
        let surface = self.lock_hosted().surface_active.clone();
        let Some(surface) = surface else {
            return Ok(None);
        };
        let result = surface.client.prompt_queue(action.clone());
        crate::queued_input::settled_queue_action(&action, result)
            .map(Some)
            .map_err(|error| io::Error::other(error.to_string()))
    }

    pub(crate) fn stop_background_task(
        &self,
        task_id: &str,
        event_tx: &Sender<TuiEvent>,
    ) -> Result<Option<crate::surface_client::TaskStopResult>, crate::surface_client::TaskStopError>
    {
        let runtime = self.main_runtime();
        let Some(runtime) = runtime else {
            return Ok(None);
        };
        if runtime
            .task_registry()
            .get(task_id)
            .is_some_and(|task| task.task_type == orca_core::task_types::TaskType::MainSession)
        {
            return Ok(None);
        }
        crate::surface_client::stop_task(&runtime.typed_surface(), task_id, self, event_tx)
            .map(Some)
    }

    /// Reads an agent's transcript without going through the hosted
    /// controller, which a running turn keeps busy until the turn ends: the
    /// Agents panel opened on a running agent otherwise sat on "Loading" for
    /// as long as the parent waited for that agent. `None` before the runtime
    /// thread exists, when the controller answers instead.
    pub(crate) fn read_task_transcript(
        &self,
        request: &crate::protocol::TaskTranscriptRequest,
    ) -> Option<crate::protocol::TaskTranscriptResult> {
        let runtime = self.main_or_side_runtime()?;
        Some(crate::surface_client::read_task_transcript(
            &runtime.typed_surface(),
            request,
        ))
    }

    /// Called once by the controller as it starts, before it takes its
    /// first action.
    pub(crate) fn bind_view(&self, view: crate::hosted_view::HostedView) {
        self.lock_hosted().view = Some(view);
    }

    /// Lets go of the view as the controller ends: it holds the runtime
    /// host's handle.
    pub(crate) fn unbind_view(&self) {
        self.lock_hosted().view = None;
    }

    pub(crate) fn view(&self) -> Option<crate::hosted_view::HostedView> {
        self.lock_hosted().view.clone()
    }

    /// Whether a message sent now would miss the conversation on screen: a
    /// child is on screen, which has nowhere to take a message yet, or the
    /// controller runs a turn, or is about to, on a child that is not.
    pub(crate) fn message_would_miss_the_conversation_in_view(
        &self,
    ) -> Option<crate::hosted_view::OutOfStep> {
        let (view, turn_active) = {
            let hosted = self.lock_hosted();
            (
                hosted.view.clone(),
                hosted.surface_active.is_some() || hosted.surface_activation_armed,
            )
        };
        view?
            .out_of_step()
            .filter(|reason| *reason != crate::hosted_view::OutOfStep::AgentRuns || turn_active)
    }

    pub(crate) fn bind_hosted_settings_config(
        &self,
        config: Arc<Mutex<orca_core::config::RunConfig>>,
    ) {
        let _order = self
            .hosted
            .settings_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.lock_hosted().settings_config = Some(config);
    }

    pub(crate) fn restrict_hosted_settings(&self, restricted: bool) {
        let _order = self
            .hosted
            .settings_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.lock_hosted().settings_restricted = restricted;
    }

    pub(crate) fn with_hosted_session_install<R>(
        &self,
        started: &orca_runtime::runtime_host::RuntimeThreadHandle,
        install: impl FnOnce() -> R,
    ) -> R {
        let _order = self
            .hosted
            .settings_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let result = install();
        // Retire the old settings target before the new attachment is
        // announced. A dispatcher may still have captured its old handle.
        self.lock_hosted().settings_target_thread_id = Some(started.thread_id().to_string());
        result
    }

    pub(crate) fn stamp_settings_action(&self, encoded: String) -> String {
        let thread_id = self.runtime_thread().map(|bound| {
            self.view()
                .and_then(|view| view.returned_to_parent_of(&bound))
                .unwrap_or(bound)
                .thread_id()
                .to_owned()
        });
        crate::hosted_settings::QueuedSettings {
            sequence: self
                .hosted
                .next_settings_sequence
                .fetch_add(1, Ordering::Relaxed),
            thread_id,
            encoded,
        }
        .encode()
    }

    pub(crate) fn apply_ordered_settings(
        &self,
        thread: Option<&orca_runtime::runtime_host::RuntimeThreadHandle>,
        config: &Arc<Mutex<orca_core::config::RunConfig>>,
        event_tx: &Sender<TuiEvent>,
        patches: Vec<orca_runtime::surface::RuntimeSettingsPatch>,
        queued: Option<&crate::hosted_settings::QueuedSettings>,
    ) -> bool {
        // Serialize the runtime commit, config mirror, and event publication
        // across the dispatcher and hosted controller. No hosted/config lock
        // is held while calling the runtime.
        let mut order = self
            .hosted
            .settings_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let (target_changed, restricted) = {
            let hosted = self.lock_hosted();
            (
                hosted
                    .settings_target_thread_id
                    .as_deref()
                    .is_some_and(|id| {
                        thread.map(orca_runtime::runtime_host::RuntimeThreadHandle::thread_id)
                            != Some(id)
                    }),
                hosted.settings_restricted || hosted.focused_child_surface.is_some(),
            )
        };
        let reply_id = queued
            .and_then(|queued| crate::hosted_settings::QueuedSettings::reply_id(&queued.encoded));
        let refusal = if target_changed {
            Some("settings target is no longer in view")
        } else if restricted
            && patches.contains(&orca_runtime::surface::RuntimeSettingsPatch::EnableFullAccess)
        {
            Some("this command is unavailable in a side conversation; return to main first")
        } else {
            None
        };
        if let Some(message) = refusal {
            let event = match reply_id {
                Some(id) => TuiEvent::SettingsReply {
                    id,
                    result: Err(message.into()),
                },
                None => TuiEvent::Error(message.into()),
            };
            let _ = event_tx.send(event);
            return false;
        }
        order.commit_hosted_settings(thread, config, event_tx, patches, queued)
    }

    /// A foreground turn keeps the hosted controller busy, including while
    /// waiting on approval. Let the runtime answer form submissions and
    /// confirmed Full Access while that turn is still active.
    pub(crate) fn try_apply_active_settings(&self, encoded: &str) -> bool {
        let queued = crate::hosted_settings::QueuedSettings::decode(encoded);
        let encoded = queued
            .as_ref()
            .map_or(encoded, |queued| queued.encoded.as_str());
        let Some(intent) = crate::slash_command_actions::decode_settings_intent(encoded) else {
            return false;
        };
        if !intent.full_access_confirmed && intent.reply_id.is_none() {
            return false;
        }
        let (runtime, config, event_tx, restricted) = {
            let hosted = self.lock_hosted();
            let (Some(runtime), Some(config)) =
                (hosted.queue_runtime.clone(), hosted.settings_config.clone())
            else {
                return false;
            };
            let Some(event_tx) = hosted
                .queue_event_tx
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
            else {
                return false;
            };
            let restricted = hosted.settings_restricted
                || hosted.focused_child_surface.is_some()
                || runtime.parent_thread_id().is_some();
            (runtime, config, event_tx, restricted)
        };
        if !runtime.is_busy() {
            return false;
        }
        if self
            .view()
            .is_some_and(|view| view.returned_to_parent_of(&runtime).is_some())
        {
            return false;
        }
        if restricted {
            crate::hosted_settings::report_settings_rejection(
                Some(&runtime),
                &event_tx,
                "this command is unavailable in a side conversation; return to main first".into(),
                intent.reply_id,
            );
            return true;
        }
        self.apply_ordered_settings(
            Some(&runtime),
            &config,
            &event_tx,
            crate::hosted_settings::settings_intent_patches(intent),
            queued.as_ref(),
        );
        true
    }

    /// The runtime thread the controller operates on. `None` before the
    /// conversation starts.
    pub(crate) fn runtime_thread(&self) -> Option<orca_runtime::runtime_host::RuntimeThreadHandle> {
        self.lock_hosted().queue_runtime.clone()
    }

    /// Main's thread, even while visiting an agent or a side conversation.
    pub(crate) fn main_runtime(&self) -> Option<orca_runtime::runtime_host::RuntimeThreadHandle> {
        let hosted = self.lock_hosted();
        let Some(view) = hosted.view.clone() else {
            return hosted
                .focused_child_surface
                .is_none()
                .then(|| hosted.queue_runtime.clone())
                .flatten();
        };
        drop(hosted);
        view.main_runtime(self)
    }

    /// A side conversation owns its own work; visiting an agent still targets main's work.
    pub(crate) fn main_or_side_runtime(
        &self,
    ) -> Option<orca_runtime::runtime_host::RuntimeThreadHandle> {
        if self.view().is_some_and(|view| view.side_active()) {
            self.runtime_thread()
        } else {
            self.main_runtime()
        }
    }

    /// Lets go of the runtime thread in view, and it of this control, as the
    /// controller ends. Its prompt queue's interaction handlers hold the
    /// control, which holds the thread: otherwise neither would be dropped
    /// on quitting, nor the thread's MCP servers stopped.
    pub(crate) fn release_runtime_thread(&self) {
        let runtime = self.lock_hosted().queue_runtime.take();
        if let Some(runtime) = runtime {
            runtime.set_prompt_queue_interaction_handlers(
                orca_runtime::runtime_host::PromptQueueInteractionHandlers::default(),
            );
        }
    }

    /// Keeps the MCP servers of the config from starting with the TUI until
    /// first-run setup is done ([`crate::protocol::UserAction::SetupFinished`]),
    /// and with them the conversation `--resume` or `--continue` names:
    /// nothing a workspace's config runs starts before the user has accepted
    /// the workspace.
    pub(crate) fn hold_mcp_prestart(&self) {
        self.lock_hosted().mcp_prestart_held = true;
    }

    /// Whether the MCP servers wait for first-run setup to be done.
    pub(crate) fn mcp_prestart_held(&self) -> bool {
        self.lock_hosted().mcp_prestart_held
    }

    /// Lets the MCP servers held back for first-run setup start. Returns
    /// whether they were held back, once.
    pub(crate) fn release_mcp_prestart(&self) -> bool {
        std::mem::take(&mut self.lock_hosted().mcp_prestart_held)
    }

    /// Keeps `prestarted`, the MCP servers that started with the TUI, for
    /// `/mcp` and the MCP prompt commands to use, and for the first thread
    /// to take.
    pub(crate) fn set_prestart_mcp(&self, prestarted: PrestartedMcp) {
        let replaced = self.lock_hosted().prestart_mcp.replace(prestarted);
        // Stopping servers takes no lock of the controller's.
        if let Some(replaced) = replaced {
            replaced.close();
        }
    }

    /// The MCP servers that started with the TUI, while no thread has taken
    /// them.
    #[cfg(test)]
    pub(crate) fn prestart_mcp_registry(&self) -> Option<orca_mcp::McpRegistry> {
        self.lock_hosted()
            .prestart_mcp
            .as_ref()
            .map(|prestarted| prestarted.registry().clone())
    }

    pub(crate) fn prestart_mcp_registry_for(
        &self,
        configs: &[orca_core::mcp_types::McpServerConfig],
    ) -> Option<orca_mcp::McpRegistry> {
        self.lock_hosted()
            .prestart_mcp
            .as_ref()
            .filter(|prestarted| prestarted.configs == configs)
            .map(|prestarted| prestarted.registry().clone())
    }

    /// Hands the MCP servers that started with the TUI over to `thread`,
    /// when it is the thread that took them: it closes them when it ends,
    /// and the renderer hears no more of them from here.
    pub(crate) fn hand_over_prestart_mcp(
        &self,
        thread: &orca_runtime::runtime_host::RuntimeThreadHandle,
    ) {
        let prestarted = self.lock_hosted().prestart_mcp.take();
        if let Some(prestarted) = prestarted {
            if prestarted.registry().is_same(&thread.mcp_registry()) {
                thread.adopt_mcp_registry();
            } else {
                prestarted.close();
            }
        }
    }

    /// Stops the MCP servers that started with the TUI, those still
    /// connecting too, unless a thread has taken them, as quitting does.
    pub(crate) fn close_prestart_mcp(&self) {
        let prestarted = self.lock_hosted().prestart_mcp.take();
        // Stopping servers takes no lock of the controller's.
        if let Some(prestarted) = prestarted {
            prestarted.close();
        }
    }

    /// The MCP servers `/mcp` and the MCP prompt commands act on now: those
    /// of main while visiting an agent, the side's own in a side conversation,
    /// or those that started with the TUI before there is a thread.
    pub(crate) fn mcp_servers(&self) -> Option<McpServers> {
        self.main_or_side_runtime()
            .map(|runtime| McpServers::Thread(Box::new(runtime)))
            .or_else(|| {
                self.lock_hosted()
                    .prestart_mcp
                    .as_ref()
                    .map(|prestarted| McpServers::Prestarted(prestarted.registry().clone()))
            })
    }

    pub(crate) fn set_mcp_credentials_path(&self, credentials_path: Option<PathBuf>) {
        self.lock_hosted().mcp_credentials_path = credentials_path;
    }

    /// Where `/mcp` saves and deletes MCP logins: the config's
    /// `mcp_credentials_path`, which a test config leaves unset.
    pub(crate) fn mcp_credentials_path(&self) -> Option<PathBuf> {
        self.lock_hosted().mcp_credentials_path.clone()
    }

    pub(crate) fn pause_current_goal(&self) -> io::Result<bool> {
        let surface = self.lock_hosted().surface_active.clone();
        let Some(surface) = surface else {
            return Ok(false);
        };
        let Some(goal_fence) = surface.goal_fence else {
            return Ok(false);
        };
        match surface
            .client
            .pause_goal_operation(orca_runtime::surface::SurfaceRequestId::new(), goal_fence)
            .map_err(|error| io::Error::other(format!("typed Goal pause failed: {error:?}")))?
        {
            orca_runtime::surface::MutationReply::Committed { .. } => Ok(true),
            orca_runtime::surface::MutationReply::Deferred { mutation, .. } => {
                Err(io::Error::other(format!(
                    "typed Goal pause deferred: request={:?} commit={:?}",
                    mutation.request_id, mutation.commit_id
                )))
            }
            orca_runtime::surface::MutationReply::Uncommitted { mutation } => Err(
                io::Error::other(format!("typed Goal pause did not commit: {mutation:?}")),
            ),
        }
    }

    pub(crate) fn shutdown(&self) {
        // The MCP servers no thread took stop, with no lock held.
        self.close_prestart_mcp();
        let main = self.main_runtime();
        let side = self
            .view()
            .filter(|view| view.side_active())
            .and_then(|_| self.runtime_thread())
            .filter(|side| {
                main.as_ref()
                    .is_none_or(|main| main.thread_id() != side.thread_id())
            });
        let _transition = self
            .hosted
            .surface_presentation_transition
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.is_shutdown() {
            return;
        }
        self.lock_hosted().queue_interactions_closed = true;
        for runtime in main.iter().chain(&side) {
            Self::pause_running_queue(runtime);
        }
        self.cancel_queue_interactions();
        self.process_interrupt.force_kill();
        let surface_cancelled = cancel_surface_if_active(&mut self.lock_hosted());
        if side.is_some() || !surface_cancelled {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            let completions: Vec<_> = main
                .into_iter()
                .chain(side)
                .filter_map(|runtime| {
                    self.interrupt_runtime_turn(Some(runtime), true)
                        .ok()
                        .flatten()
                })
                .collect();
            for completion in completions {
                let _ = completion
                    .wait_timeout(deadline.saturating_duration_since(std::time::Instant::now()));
            }
        }
        let surface_presentation_tasks = {
            let mut hosted = self.lock_hosted();
            hosted.shutdown = true;
            if let Some(stop) = hosted.queue_watcher_stop.take() {
                stop.store(true, Ordering::Release);
            }
            hosted.surface_delivery_watermarks = HashMap::new();
            hosted.surface_terminal_deliveries = HashSet::new();
            for task in &hosted.surface_presentation_tasks {
                task.cancelled.store(true, Ordering::Release);
            }
            std::mem::take(&mut hosted.surface_presentation_tasks)
        };
        self.hosted.changed.notify_all();
        for task in surface_presentation_tasks {
            let _ = task.handle.join();
        }
    }

    pub(crate) fn begin_surface_activation(&self) -> io::Result<bool> {
        let mut hosted = self.lock_hosted();
        if hosted.shutdown {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "TUI surface task control is shutting down",
            ));
        }
        if hosted.surface_activation_armed {
            return Ok(false);
        }
        if hosted.surface_active.is_some() {
            return Err(io::Error::other("TUI operation is still active"));
        }
        hosted.surface_activation_armed = true;
        hosted.interrupt_requested = false;
        drop(hosted);
        self.hosted.changed.notify_all();
        Ok(true)
    }

    pub(crate) fn cancel_surface_activation(&self) {
        let mut hosted = self.lock_hosted();
        hosted.surface_activation_armed = false;
        hosted.interrupt_requested = false;
        drop(hosted);
        self.hosted.changed.notify_all();
    }

    /// Drop a pre-activation arm left by an input that was redirected to the
    /// runtime queue. A real typed operation owns `surface_active` and must
    /// never have its activation state cleared by this recovery path.
    pub(crate) fn cancel_surface_activation_if_idle(&self) {
        let mut hosted = self.lock_hosted();
        if hosted.surface_active.is_none() {
            hosted.surface_activation_armed = false;
            hosted.interrupt_requested = false;
        }
        drop(hosted);
        self.hosted.changed.notify_all();
    }

    pub(crate) fn bind_prompt_queue_runtime(
        &self,
        runtime: orca_runtime::runtime_host::RuntimeThreadHandle,
        event_tx: &Sender<TuiEvent>,
    ) -> Option<Arc<AtomicBool>> {
        let _order = self
            .hosted
            .settings_order
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut hosted = self.lock_hosted();
        let watcher_needs_restart = hosted
            .queue_runtime
            .as_ref()
            .is_none_or(|current| current.thread_id() != runtime.thread_id())
            || hosted
                .queue_watcher_stop
                .as_ref()
                .is_none_or(|stop| stop.load(Ordering::Acquire));
        if watcher_needs_restart {
            if let Some(stop) = hosted.queue_watcher_stop.take() {
                stop.store(true, Ordering::Release);
            }
            hosted.queue_watcher_stop = Some(Arc::new(AtomicBool::new(false)));
        }
        // The thread the view leaves is no longer shown: it must not start a
        // turn of its own for finished agents until the view comes back.
        if let Some(previous) = hosted.queue_runtime.as_ref()
            && previous.thread_id() != runtime.thread_id()
        {
            previous.detach_prompt_queue_surface();
        }
        hosted.settings_target_thread_id = Some(runtime.thread_id().to_string());
        hosted.queue_runtime = Some(runtime);
        *hosted
            .queue_event_tx
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(event_tx.clone());
        watcher_needs_restart.then(|| {
            hosted
                .queue_watcher_stop
                .as_ref()
                .expect("queue watcher stop token")
                .clone()
        })
    }

    pub(crate) fn pending_queue_interactions(&self, thread_id: &str) -> Vec<TuiEvent> {
        self.lock_hosted()
            .queue_interactions
            .values()
            .filter(|pending| pending.thread_id == thread_id)
            .map(|pending| pending.event.clone())
            .collect()
    }

    pub(crate) fn prompt_queue_event_sender(&self) -> Arc<Mutex<Option<Sender<TuiEvent>>>> {
        self.lock_hosted().queue_event_tx.clone()
    }

    pub(crate) fn await_queue_interaction(
        &self,
        thread_id: &str,
        event_tx: &Sender<TuiEvent>,
        request_id: String,
        kind: TuiInteractionKind,
        event: impl FnOnce(TuiInteractionKey) -> TuiEvent,
    ) -> io::Result<TuiInteractionResponse> {
        let (response_tx, response_rx) = std::sync::mpsc::sync_channel(1);
        let (key, event) = {
            let mut hosted = self.lock_hosted();
            if hosted.queue_interactions_closed || hosted.shutdown {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "TUI surface task control is shutting down",
                ));
            }
            let key = TuiInteractionKey::new(self.surface_ids.allocate(), request_id, kind);
            let event = event(key.clone());
            hosted.queue_interactions.insert(
                key.clone(),
                PendingQueueInteraction {
                    thread_id: thread_id.to_owned(),
                    event: event.clone(),
                    response: response_tx,
                },
            );
            (key, event)
        };
        if event_tx.send(event).is_err() {
            self.lock_hosted().queue_interactions.remove(&key);
            return Err(io::Error::new(
                io::ErrorKind::BrokenPipe,
                "TUI event channel closed while requesting queued interaction",
            ));
        }
        let response = response_rx.recv().map_err(|_| {
            io::Error::new(
                io::ErrorKind::Interrupted,
                "queued runtime interaction response channel closed",
            )
        })?;
        self.lock_hosted().queue_interactions.remove(&key);
        response
    }

    pub(crate) fn respond_queue_interaction(
        &self,
        key: &TuiInteractionKey,
        response: &TuiInteractionResponse,
    ) -> io::Result<bool> {
        let Some(sender) = self.lock_hosted().queue_interactions.remove(key) else {
            return Ok(false);
        };
        sender.response.send(Ok(response.clone())).map_err(|_| {
            io::Error::new(
                io::ErrorKind::BrokenPipe,
                "queued runtime interaction waiter closed",
            )
        })?;
        Ok(true)
    }

    fn cancel_queue_interactions(&self) {
        let waiters = {
            let mut hosted = self.lock_hosted();
            hosted
                .queue_interactions
                .drain()
                .map(|(_, pending)| pending.response)
                .collect::<Vec<_>>()
        };
        for sender in waiters {
            let _ = sender.send(Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "queued runtime interaction cancelled",
            )));
        }
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.lock_hosted().shutdown
    }

    pub(crate) fn spawn_surface_presentation(
        &self,
        operation_id: orca_runtime::surface::SurfaceOperationId,
        name: &str,
        task: impl FnOnce(SurfacePresentationCancellation) + Send + 'static,
    ) -> io::Result<()> {
        let _transition = self
            .hosted
            .surface_presentation_transition
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let completed = {
            let mut hosted = self.lock_hosted();
            if hosted.shutdown {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "TUI surface task control is shutting down",
                ));
            }
            let mut completed = Vec::new();
            let mut running = Vec::with_capacity(hosted.surface_presentation_tasks.len());
            for presentation in hosted.surface_presentation_tasks.drain(..) {
                if presentation.operation_id == operation_id || presentation.handle.is_finished() {
                    presentation.cancelled.store(true, Ordering::Release);
                    completed.push(presentation.handle);
                } else {
                    running.push(presentation);
                }
            }
            hosted.surface_presentation_tasks = running;
            completed
        };
        for task in completed {
            let _ = task.join();
        }
        let mut hosted = self.lock_hosted();
        if hosted.shutdown {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "TUI surface task control is shutting down",
            ));
        }
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancellation = SurfacePresentationCancellation {
            cancelled: Arc::clone(&cancelled),
        };
        let handle = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || task(cancellation))?;
        hosted
            .surface_presentation_tasks
            .push(SurfacePresentationTask {
                operation_id,
                cancelled,
                handle,
            });
        Ok(())
    }

    pub(crate) fn retire_surface_presentation(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) {
        let _transition = self
            .hosted
            .surface_presentation_transition
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let retired = {
            let mut hosted = self.lock_hosted();
            let mut retired = Vec::new();
            let mut running = Vec::with_capacity(hosted.surface_presentation_tasks.len());
            for presentation in hosted.surface_presentation_tasks.drain(..) {
                if &presentation.operation_id == operation_id {
                    presentation.cancelled.store(true, Ordering::Release);
                    retired.push(presentation.handle);
                } else {
                    running.push(presentation);
                }
            }
            hosted.surface_presentation_tasks = running;
            retired
        };
        for task in retired {
            let _ = task.join();
        }
    }

    pub(crate) fn begin_surface_background_handoff(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) -> bool {
        let mut hosted = self.lock_hosted();
        let Some(surface) = hosted
            .surface_active
            .as_mut()
            .filter(|surface| &surface.operation_id == operation_id)
        else {
            return false;
        };
        if surface.background_handoff_pending || !std::mem::take(&mut surface.background_requested)
        {
            return false;
        }
        surface.background_handoff_pending = true;
        true
    }

    pub(crate) fn commit_surface_background_handoff(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) -> bool {
        let mut hosted = self.lock_hosted();
        let committed = hosted.surface_active.as_ref().is_some_and(|surface| {
            &surface.operation_id == operation_id && surface.background_handoff_pending
        });
        if committed {
            hosted.surface_active = None;
            hosted.surface_activation_armed = false;
            hosted.interrupt_requested = false;
        }
        drop(hosted);
        self.hosted.changed.notify_all();
        committed
    }

    pub(crate) fn rollback_surface_background_handoff(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) {
        let cancel = {
            let mut hosted = self.lock_hosted();
            let should_cancel = hosted.shutdown || hosted.interrupt_requested;
            let Some(surface) = hosted
                .surface_active
                .as_mut()
                .filter(|surface| &surface.operation_id == operation_id)
            else {
                return;
            };
            if !surface.background_handoff_pending {
                return;
            }
            surface.background_handoff_pending = false;
            should_cancel.then(|| (surface.client.clone(), surface.operation_id.clone()))
        };
        if let Some((client, operation_id)) = cancel {
            let _ = client
                .cancel_operation(orca_runtime::surface::SurfaceRequestId::new(), operation_id);
        }
    }

    pub(crate) fn install_surface(
        &self,
        client: orca_runtime::surface::RuntimeSurfaceClientHandle,
        operation_id: orca_runtime::surface::SurfaceOperationId,
    ) -> io::Result<()> {
        self.install_surface_with_goal(client, operation_id, None)
    }

    pub(crate) fn install_surface_goal(
        &self,
        client: orca_runtime::surface::RuntimeSurfaceClientHandle,
        operation_id: orca_runtime::surface::SurfaceOperationId,
        goal_fence: orca_runtime::surface::SurfaceGoalFence,
    ) -> io::Result<()> {
        self.install_surface_with_goal(client, operation_id, Some(goal_fence))
    }

    fn install_surface_with_goal(
        &self,
        client: orca_runtime::surface::RuntimeSurfaceClientHandle,
        operation_id: orca_runtime::surface::SurfaceOperationId,
        goal_fence: Option<orca_runtime::surface::SurfaceGoalFence>,
    ) -> io::Result<()> {
        self.retire_surface_presentation(&operation_id);
        let mut cancel_committed = false;
        let background_requested = loop {
            let mut hosted = self.lock_hosted();
            if hosted.shutdown {
                return Err(io::Error::new(
                    io::ErrorKind::Interrupted,
                    "TUI operation controller is shutting down",
                ));
            }
            if hosted.surface_active.is_some() {
                return Err(io::Error::other("TUI operation is still active"));
            }
            if hosted.interrupt_requested && !cancel_committed {
                drop(hosted);
                cancel_surface_operation_checked(&client, operation_id.clone())?;
                cancel_committed = true;
                continue;
            }
            let background_requested = hosted.background_requested;
            hosted.background_requested = false;
            hosted.surface_active = Some(SurfaceActiveOperation {
                reader: Default::default(),
                client: client.clone(),
                operation_id: operation_id.clone(),
                goal_fence,
                ui_operation_id: self.surface_ids.allocate(),
                interactions: HashMap::new(),
                background_requested,
                background_handoff_pending: false,
            });
            let thread = std::thread::current().id();
            if let Some(submit) = hosted
                .handling_submits
                .iter_mut()
                .rev()
                .find(|submit| submit.thread == thread)
            {
                submit.operation_active = true;
            }
            hosted.surface_activation_armed = false;
            hosted.interrupt_requested = false;
            break background_requested;
        };
        self.hosted.changed.notify_all();
        if background_requested {
            self.hosted.changed.notify_all();
        }
        Ok(())
    }

    pub(crate) fn complete_surface(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) {
        let mut hosted = self.lock_hosted();
        if hosted
            .surface_active
            .as_ref()
            .is_some_and(|active| &active.operation_id == operation_id)
        {
            hosted.surface_active = None;
        }
        hosted.surface_activation_armed = false;
        hosted.interrupt_requested = false;
        drop(hosted);
        self.hosted.changed.notify_all();
    }

    pub(crate) fn remember_surface_delivery_watermark(
        &self,
        operation_id: orca_runtime::surface::SurfaceOperationId,
        watermark: TuiStreamDeliveryWatermark,
    ) {
        self.lock_hosted()
            .surface_delivery_watermarks
            .insert(operation_id, watermark);
    }

    pub(crate) fn surface_delivery_watermark(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) -> TuiStreamDeliveryWatermark {
        self.lock_hosted()
            .surface_delivery_watermarks
            .get(operation_id)
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(test)]
    pub(crate) fn clear_surface_delivery_watermark(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) {
        self.lock_hosted()
            .surface_delivery_watermarks
            .remove(operation_id);
    }

    pub(crate) fn surface_terminal_was_delivered(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) -> bool {
        self.lock_hosted()
            .surface_terminal_deliveries
            .contains(operation_id)
    }

    pub(crate) fn remember_surface_terminal_delivery(
        &self,
        operation_id: orca_runtime::surface::SurfaceOperationId,
    ) {
        self.lock_hosted()
            .surface_terminal_deliveries
            .insert(operation_id);
    }

    pub(crate) fn register_surface_interaction(
        &self,
        interaction: &orca_runtime::surface::SurfaceInteractionView,
    ) -> Option<TuiEvent> {
        let mut hosted = self.lock_hosted();
        let active = if hosted
            .surface_active
            .as_ref()
            .is_some_and(|active| active.operation_id == interaction.fence.operation_id)
        {
            hosted
                .surface_active
                .as_mut()
                .expect("active surface checked")
        } else if hosted
            .focused_child_surface
            .as_ref()
            .is_some_and(|active| active.operation_id == interaction.fence.operation_id)
        {
            hosted
                .focused_child_surface
                .as_mut()
                .expect("focused child surface checked")
        } else {
            hosted
                .followed_surfaces
                .get_mut(&interaction.fence.operation_id)?
        };
        let request_id = format!("{:?}", interaction.interaction_id);
        let legacy_user_input = matches!(
            interaction.request,
            orca_runtime::surface::SurfaceInteractionRequest::UserInput { .. }
        );
        let (kind, event, permissions) = match &interaction.request {
            orca_runtime::surface::SurfaceInteractionRequest::ToolApproval {
                tool,
                description,
                preview,
                ..
            } => {
                let key = TuiInteractionKey::new(
                    active.ui_operation_id,
                    request_id.clone(),
                    TuiInteractionKind::Approval,
                );
                (
                    TuiInteractionKind::Approval,
                    TuiEvent::ApprovalNeeded {
                        key,
                        tool: tool.name.as_str().to_string(),
                        target: tool.target.as_ref().map(|value| value.as_str().to_string()),
                        preview: preview
                            .as_ref()
                            .or(Some(description))
                            .map(|value| value.as_str().to_string()),
                    },
                    None,
                )
            }
            orca_runtime::surface::SurfaceInteractionRequest::PermissionRequest {
                tool_call_id,
                reason,
                permissions,
                ..
            } => {
                let key = TuiInteractionKey::new(
                    active.ui_operation_id,
                    request_id.clone(),
                    TuiInteractionKind::Permission,
                );
                let tool = tool_call_id.as_str().to_string();
                (
                    TuiInteractionKind::Permission,
                    TuiEvent::PermissionApprovalNeeded {
                        key,
                        tool,
                        target: None,
                        preview: reason.as_ref().map(|value| value.as_str().to_string()),
                        permission_kind: permission_kind(permissions),
                    },
                    Some(permissions.clone()),
                )
            }
            orca_runtime::surface::SurfaceInteractionRequest::UserInput {
                question,
                suggestions,
            } => {
                let key = TuiInteractionKey::new(
                    active.ui_operation_id,
                    request_id.clone(),
                    TuiInteractionKind::UserInput,
                );
                (
                    TuiInteractionKind::UserInput,
                    TuiEvent::UserInputRequested {
                        key,
                        questionnaire: crate::protocol::TuiUserInputQuestionnaire {
                            questions: vec![crate::protocol::TuiUserInputQuestion {
                                id: "question-1".to_string(),
                                header: "Question".to_string(),
                                question: question.as_str().to_string(),
                                options: suggestions
                                    .iter()
                                    .map(|value| crate::protocol::TuiUserInputOption {
                                        label: value.as_str().to_string(),
                                        description: String::new(),
                                        preview: None,
                                    })
                                    .collect(),
                                multi_select: false,
                            }],
                        },
                    },
                    None,
                )
            }
            orca_runtime::surface::SurfaceInteractionRequest::UserQuestionnaire {
                questionnaire,
            } => {
                let key = TuiInteractionKey::new(
                    active.ui_operation_id,
                    request_id.clone(),
                    TuiInteractionKind::UserInput,
                );
                (
                    TuiInteractionKind::UserInput,
                    TuiEvent::UserInputRequested {
                        key,
                        questionnaire: crate::protocol::TuiUserInputQuestionnaire {
                            questions: questionnaire
                                .questions
                                .as_slice()
                                .iter()
                                .map(|question| crate::protocol::TuiUserInputQuestion {
                                    id: question.id.as_str().to_string(),
                                    header: question.header.as_str().to_string(),
                                    question: question.question.as_str().to_string(),
                                    options: question
                                        .options
                                        .as_slice()
                                        .iter()
                                        .map(|option| crate::protocol::TuiUserInputOption {
                                            label: option.label.as_str().to_string(),
                                            description: option.description.as_str().to_string(),
                                            preview: option
                                                .preview
                                                .as_ref()
                                                .map(|value| value.as_str().to_string()),
                                        })
                                        .collect(),
                                    multi_select: question.multi_select,
                                })
                                .collect(),
                        },
                    },
                    None,
                )
            }
            orca_runtime::surface::SurfaceInteractionRequest::McpElicitation {
                server_name,
                message,
                request,
                ..
            } => {
                let key = TuiInteractionKey::new(
                    active.ui_operation_id,
                    request_id.clone(),
                    TuiInteractionKind::McpElicitation,
                );
                let (mode, url, requested_schema_json) = match request {
                    orca_runtime::surface::SurfaceMcpElicitationRequest::Form {
                        requested_schema,
                        ..
                    } => (
                        crate::protocol::TuiMcpElicitationMode::Form,
                        None,
                        requested_schema.as_ref().map(|value| {
                            serde_json::to_string(value)
                                .expect("surface MCP schema is serializable")
                        }),
                    ),
                    orca_runtime::surface::SurfaceMcpElicitationRequest::Url {
                        raw_url,
                        requested_schema,
                    } => (
                        crate::protocol::TuiMcpElicitationMode::Url,
                        raw_url.as_ref().map(|value| value.as_str().to_string()),
                        requested_schema.as_ref().map(|value| {
                            serde_json::to_string(value)
                                .expect("surface MCP schema is serializable")
                        }),
                    ),
                };
                (
                    TuiInteractionKind::McpElicitation,
                    TuiEvent::McpElicitationRequested {
                        key,
                        server_name: server_name.as_str().to_string(),
                        mode,
                        message: message.as_str().to_string(),
                        url,
                        requested_schema_json,
                    },
                    None,
                )
            }
            _ => return None,
        };
        let key = match &event {
            TuiEvent::ApprovalNeeded { key, .. }
            | TuiEvent::PermissionApprovalNeeded { key, .. }
            | TuiEvent::UserInputRequested { key, .. }
            | TuiEvent::McpElicitationRequested { key, .. } => key.clone(),
            _ => return None,
        };
        active
            .interactions
            .entry(key)
            .or_insert(SurfaceInteractionBinding {
                client: active.client.clone(),
                interaction_id: interaction.interaction_id.clone(),
                kind,
                permissions,
                legacy_user_input,
            });
        Some(event)
    }

    pub(crate) fn respond_surface_interaction(
        &self,
        key: &TuiInteractionKey,
        response: &TuiInteractionResponse,
    ) -> io::Result<bool> {
        let binding = {
            let hosted = self.lock_hosted();
            hosted
                .surface_active
                .iter()
                .chain(hosted.focused_child_surface.iter())
                .chain(hosted.followed_surfaces.values())
                .find_map(|active| active.interactions.get(key).cloned())
        };
        let Some(binding) = binding else {
            return Ok(false);
        };
        let answer = match (binding.kind, response) {
            (TuiInteractionKind::Approval, TuiInteractionResponse::Approval(approved)) => {
                orca_runtime::surface::SurfaceClientInteractionAnswer::ToolApproval {
                    decision: if *approved {
                        orca_runtime::surface::SurfaceAllowDeny::Allow
                    } else {
                        orca_runtime::surface::SurfaceAllowDeny::Deny
                    },
                }
            }
            (TuiInteractionKind::Permission, TuiInteractionResponse::Permission(decision)) => {
                let permissions = binding
                    .permissions
                    .clone()
                    .ok_or_else(|| io::Error::other("typed TUI permission profile is missing"))?;
                let decision = match decision {
                    crate::protocol::TuiPermissionDecision::AllowOnce => {
                        orca_runtime::surface::SurfacePermissionClientDecision::Allow {
                            scope: orca_runtime::surface::PermissionGrantScope::Turn,
                            permissions,
                            strict_auto_review: false,
                        }
                    }
                    crate::protocol::TuiPermissionDecision::AllowSession => {
                        orca_runtime::surface::SurfacePermissionClientDecision::Allow {
                            scope: orca_runtime::surface::PermissionGrantScope::Session,
                            permissions,
                            strict_auto_review: false,
                        }
                    }
                    crate::protocol::TuiPermissionDecision::Deny => {
                        orca_runtime::surface::SurfacePermissionClientDecision::Deny {
                            scope: orca_runtime::surface::PermissionGrantScope::Turn,
                            permissions,
                            strict_auto_review: false,
                        }
                    }
                };
                orca_runtime::surface::SurfaceClientInteractionAnswer::PermissionRequest {
                    decision,
                }
            }
            (
                TuiInteractionKind::UserInput,
                TuiInteractionResponse::UserQuestionnaire(
                    crate::protocol::TuiUserInputResponse::Submitted { answers },
                ),
            ) => {
                let response = orca_runtime::surface::SurfaceUserInputResponse {
                    answers: answers
                        .iter()
                        .map(|answer| {
                            Ok(orca_runtime::surface::SurfaceUserInputQuestionAnswer {
                                question_id: orca_runtime::surface::NonEmptyText::try_new(
                                    answer.question_id.clone(),
                                )
                                .map_err(|_| {
                                    io::Error::new(
                                        io::ErrorKind::InvalidInput,
                                        "empty questionnaire answer id",
                                    )
                                })?,
                                answers: answer
                                    .answers
                                    .iter()
                                    .cloned()
                                    .map(orca_runtime::surface::DisplayText::new)
                                    .collect(),
                            })
                        })
                        .collect::<io::Result<Vec<_>>>()?,
                };
                let decision = if binding.legacy_user_input {
                    let answer = response
                        .answers
                        .iter()
                        .flat_map(|answer| answer.answers.iter())
                        .map(|answer| answer.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    orca_runtime::surface::SurfaceUserInputDecision::Answer(
                        orca_runtime::surface::DisplayText::new(answer),
                    )
                } else {
                    orca_runtime::surface::SurfaceUserInputDecision::Submitted(response)
                };
                orca_runtime::surface::SurfaceClientInteractionAnswer::UserInput { decision }
            }
            (
                TuiInteractionKind::UserInput,
                TuiInteractionResponse::UserQuestionnaire(
                    crate::protocol::TuiUserInputResponse::Chat { message },
                ),
            ) => {
                let message = orca_runtime::surface::DisplayText::new(message.clone());
                let decision = if binding.legacy_user_input {
                    orca_runtime::surface::SurfaceUserInputDecision::Answer(message)
                } else {
                    orca_runtime::surface::SurfaceUserInputDecision::Chat(message)
                };
                orca_runtime::surface::SurfaceClientInteractionAnswer::UserInput { decision }
            }
            (
                TuiInteractionKind::UserInput,
                TuiInteractionResponse::UserQuestionnaire(
                    crate::protocol::TuiUserInputResponse::Cancelled,
                ),
            ) => orca_runtime::surface::SurfaceClientInteractionAnswer::UserInput {
                decision: orca_runtime::surface::SurfaceUserInputDecision::Cancel,
            },
            (TuiInteractionKind::UserInput, TuiInteractionResponse::UserInput(answer)) => {
                orca_runtime::surface::SurfaceClientInteractionAnswer::UserInput {
                    decision: orca_runtime::surface::SurfaceUserInputDecision::Answer(
                        orca_runtime::surface::DisplayText::new(answer.clone()),
                    ),
                }
            }
            (
                TuiInteractionKind::McpElicitation,
                TuiInteractionResponse::McpElicitation {
                    accepted,
                    content_json,
                },
            ) => {
                let decision = if *accepted {
                    let content = serde_json::from_str(content_json.as_deref().unwrap_or("{}"))
                        .map_err(|error| {
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                format!("invalid typed MCP elicitation content: {error}"),
                            )
                        })?;
                    orca_runtime::surface::SurfaceMcpElicitationDecision::Accept { content }
                } else {
                    orca_runtime::surface::SurfaceMcpElicitationDecision::Decline
                };
                orca_runtime::surface::SurfaceClientInteractionAnswer::McpElicitation { decision }
            }
            _ => return Ok(false),
        };
        match binding.client.respond_interaction_by_id(
            orca_runtime::surface::SurfaceRequestId::new(),
            binding.interaction_id,
            answer,
        ) {
            Ok(orca_runtime::surface::MutationReply::Committed { .. }) => {
                let mut hosted = self.lock_hosted();
                let hosted = &mut *hosted;
                if let Some(surface) = hosted
                    .surface_active
                    .iter_mut()
                    .chain(hosted.focused_child_surface.iter_mut())
                    .chain(hosted.followed_surfaces.values_mut())
                    .find(|surface| surface.ui_operation_id == key.operation_id)
                {
                    surface.interactions.remove(key);
                }
                Ok(true)
            }
            Ok(orca_runtime::surface::MutationReply::Deferred { .. })
            | Ok(orca_runtime::surface::MutationReply::Uncommitted { .. }) => Err(
                io::Error::other("typed TUI interaction response was not committed"),
            ),
            Err(error) => Err(io::Error::other(format!(
                "typed TUI interaction response failed: {error:?}"
            ))),
        }
    }

    pub(crate) fn respond(
        &self,
        key: &TuiInteractionKey,
        response: &TuiInteractionResponse,
    ) -> io::Result<bool> {
        if self.respond_surface_interaction(key, response)? {
            return Ok(true);
        }
        self.respond_queue_interaction(key, response)
    }

    #[cfg(test)]
    pub(crate) fn has_surface_active(&self) -> bool {
        self.lock_hosted().surface_active.is_some()
    }

    #[cfg(test)]
    pub(crate) fn wait_for_surface_active(&self, timeout: Duration) -> bool {
        let hosted = self.lock_hosted();
        let (hosted, _) = self
            .hosted
            .changed
            .wait_timeout_while(hosted, timeout, |hosted| {
                hosted.surface_active.is_none() && !hosted.shutdown
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        hosted.surface_active.is_some()
    }

    #[cfg(test)]
    pub(crate) fn wait_for_surface_inactive(&self, timeout: Duration) -> bool {
        let hosted = self.lock_hosted();
        let (hosted, _) = self
            .hosted
            .changed
            .wait_timeout_while(hosted, timeout, |hosted| {
                hosted.surface_active.is_some() && !hosted.shutdown
            })
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        hosted.surface_active.is_none()
    }

    pub(crate) fn bind_followed_surface(
        &self,
        client: orca_runtime::surface::RuntimeSurfaceClientHandle,
        operation_id: orca_runtime::surface::SurfaceOperationId,
    ) {
        self.lock_hosted().followed_surfaces.insert(
            operation_id.clone(),
            SurfaceActiveOperation {
                reader: Default::default(),
                client,
                operation_id,
                goal_fence: None,
                ui_operation_id: self.surface_ids.allocate(),
                interactions: HashMap::new(),
                background_requested: false,
                background_handoff_pending: false,
            },
        );
    }

    pub(crate) fn unbind_followed_surface(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) {
        self.lock_hosted().followed_surfaces.remove(operation_id);
    }

    pub(crate) fn main_reader(
        &self,
        operation: &orca_runtime::surface::SurfaceOperationId,
    ) -> Option<MainReader> {
        let hosted = self.lock_hosted();
        hosted
            .surface_active
            .as_ref()
            .filter(|active| &active.operation_id == operation)
            .or_else(|| hosted.followed_surfaces.get(operation))
            .map(|active| active.reader.clone())
    }

    pub(crate) fn note_follow_recovery(
        &self,
        operation: orca_runtime::surface::SurfaceOperationId,
        message: &'static str,
    ) {
        self.lock_hosted().follow_recovery = Some((operation, message));
    }

    pub(crate) fn follow_recovery(
        &self,
        operation: &orca_runtime::surface::SurfaceOperationId,
    ) -> Option<&'static str> {
        self.lock_hosted()
            .follow_recovery
            .as_ref()
            .filter(|(owner, _)| owner == operation)
            .map(|(_, message)| *message)
    }

    pub(crate) fn install_focused_child_surface(
        &self,
        client: orca_runtime::surface::RuntimeSurfaceClientHandle,
        operation_id: orca_runtime::surface::SurfaceOperationId,
    ) -> io::Result<()> {
        let mut hosted = self.lock_hosted();
        if hosted.shutdown {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "TUI operation controller is shutting down",
            ));
        }
        hosted.focused_child_surface = Some(SurfaceActiveOperation {
            reader: Default::default(),
            client,
            operation_id,
            goal_fence: None,
            ui_operation_id: self.surface_ids.allocate(),
            interactions: HashMap::new(),
            background_requested: false,
            background_handoff_pending: false,
        });
        Ok(())
    }

    pub(crate) fn clear_focused_child_surface(
        &self,
        operation_id: &orca_runtime::surface::SurfaceOperationId,
    ) {
        let mut hosted = self.lock_hosted();
        if hosted
            .focused_child_surface
            .as_ref()
            .is_some_and(|surface| &surface.operation_id == operation_id)
        {
            hosted.focused_child_surface = None;
        }
    }

    pub(crate) fn clear_any_focused_child_surface(&self) {
        self.lock_hosted().focused_child_surface = None;
    }

    #[cfg(test)]
    pub(crate) fn has_focused_child_surface(&self) -> bool {
        self.lock_hosted().focused_child_surface.is_some()
    }

    fn lock_hosted(&self) -> MutexGuard<'_, HostedOperationInner> {
        self.hosted
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[derive(Clone)]
struct SurfaceActiveOperation {
    reader: MainReader,
    client: orca_runtime::surface::RuntimeSurfaceClientHandle,
    operation_id: orca_runtime::surface::SurfaceOperationId,
    goal_fence: Option<orca_runtime::surface::SurfaceGoalFence>,
    ui_operation_id: OperationId,
    interactions: HashMap<TuiInteractionKey, SurfaceInteractionBinding>,
    background_requested: bool,
    background_handoff_pending: bool,
}

#[derive(Clone, Default)]
pub(crate) struct MainReader(Arc<Mutex<ReaderDelivery>>);

#[derive(Default)]
struct ReaderDelivery {
    draining: bool,
    seeded: Option<orca_runtime::surface::SurfaceCursor>,
}

impl MainReader {
    pub(crate) fn begin(&self) {
        self.0
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .draining = true;
    }

    pub(crate) fn seed(&self, cursor: &orca_runtime::surface::SurfaceCursor) -> bool {
        let mut reader = self.0.lock().unwrap_or_else(|err| err.into_inner());
        if !reader.draining {
            return false;
        }
        reader.seeded.get_or_insert_with(|| cursor.clone());
        true
    }

    pub(crate) fn close(&self) -> Option<orca_runtime::surface::SurfaceCursor> {
        let mut reader = self.0.lock().unwrap_or_else(|err| err.into_inner());
        reader.draining = false;
        reader.seeded.take()
    }
}

#[derive(Clone)]
struct SurfaceInteractionBinding {
    client: orca_runtime::surface::RuntimeSurfaceClientHandle,
    interaction_id: orca_runtime::surface::SurfaceInteractionId,
    kind: TuiInteractionKind,
    permissions: Option<orca_runtime::surface::SurfacePermissionProfile>,
    legacy_user_input: bool,
}

impl std::fmt::Debug for SurfaceActiveOperation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SurfaceActiveOperation")
            .field("operation_id", &self.operation_id)
            .finish_non_exhaustive()
    }
}

fn cancel_surface_if_active(hosted: &mut HostedOperationInner) -> bool {
    cancel_surface_if_active_checked(hosted).unwrap_or(false)
}

/// What `Ctrl+Enter` did with a follow-up while a turn runs.
#[derive(Debug)]
pub(crate) enum SubmitNowOutcome {
    /// The running turn took it through its steer channel.
    Steered,
    /// It could not join the running turn, so it was queued first.
    Queued(orca_runtime::prompt_queue::PromptQueueSnapshot),
    /// No operation is active yet; the caller defers it like a queued prompt.
    NoActiveOperation,
}

/// Steers `prompt` into the thread's running turn. `false` when nothing is
/// running or the turn ended before the steer landed.
fn steer_running_turn(
    runtime: &orca_runtime::runtime_host::RuntimeThreadHandle,
    prompt: &str,
) -> bool {
    let Ok(orca_runtime::runtime_host::RuntimeThreadState::Running { generation, .. }) =
        runtime.state()
    else {
        return false;
    };
    matches!(
        runtime.steer_operation(generation.operation_id(), prompt),
        Ok(orca_runtime::runtime_host::SteerOperationResult::Accepted { .. })
    )
}

/// The queue order that puts the item `Add` just appended first — right after
/// a running item, which the runtime keeps at the front while it is being
/// dispatched. `None` when it is already there.
fn newest_first_order(
    snapshot: &orca_runtime::prompt_queue::PromptQueueSnapshot,
) -> Option<Vec<orca_runtime::prompt_queue::QueuedSubmissionId>> {
    let front = usize::from(snapshot.running_item().is_some());
    let mut ordered_ids = snapshot
        .items
        .iter()
        .map(|item| item.id.clone())
        .collect::<Vec<_>>();
    if ordered_ids.len() <= front + 1 {
        return None;
    }
    let newest = ordered_ids.pop()?;
    ordered_ids.insert(front, newest);
    Some(ordered_ids)
}

fn cancel_surface_if_active_checked(hosted: &mut HostedOperationInner) -> io::Result<bool> {
    let Some(surface) = hosted.surface_active.as_ref() else {
        return Ok(false);
    };
    if surface.background_handoff_pending {
        hosted.interrupt_requested = true;
        return Ok(true);
    }
    let surface = surface.clone();
    cancel_surface_operation_checked(&surface.client, surface.operation_id)?;
    Ok(true)
}

fn cancel_surface_operation_checked(
    client: &orca_runtime::surface::RuntimeSurfaceClientHandle,
    operation_id: orca_runtime::surface::SurfaceOperationId,
) -> io::Result<()> {
    let request_id = orca_runtime::surface::SurfaceRequestId::new();
    match retry_transient_surface_unavailability(
        || client.cancel_operation(request_id.clone(), operation_id.clone()),
        Duration::from_secs(5),
    )
    .map_err(|error| io::Error::other(format!("typed surface cancel failed: {error:?}")))?
    {
        orca_runtime::surface::MutationReply::Committed { .. } => Ok(()),
        orca_runtime::surface::MutationReply::Deferred { mutation, .. } => {
            Err(io::Error::other(format!(
                "typed surface cancel deferred: request={:?} commit={:?}",
                mutation.request_id, mutation.commit_id
            )))
        }
        orca_runtime::surface::MutationReply::Uncommitted { mutation } => Err(io::Error::other(
            format!("typed surface cancel did not commit: {mutation:?}"),
        )),
    }
}

fn retry_transient_surface_unavailability<T>(
    mut operation: impl FnMut() -> Result<T, orca_runtime::surface::SurfaceClientCommandError>,
    timeout: Duration,
) -> Result<T, orca_runtime::surface::SurfaceClientCommandError> {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        match operation() {
            Err(orca_runtime::surface::SurfaceClientCommandError::RuntimeUnavailable)
                if std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            result => return result,
        }
    }
}

fn permission_kind(
    profile: &orca_runtime::surface::SurfacePermissionProfile,
) -> orca_runtime::runtime_permission::RuntimePermissionRequestKind {
    if profile
        .network
        .as_ref()
        .is_some_and(|network| network.enabled == Some(true) || !network.domains.is_empty())
    {
        return orca_runtime::runtime_permission::RuntimePermissionRequestKind::NetworkBlock;
    }
    orca_runtime::runtime_permission::RuntimePermissionRequestKind::CapabilityBoundary
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::{TuiSurfaceTaskControl, newest_first_order};
    use orca_runtime::prompt_queue::{
        PromptQueueAction, PromptQueueSnapshot, PromptQueueState, QueueDispatchFence,
    };
    use orca_runtime::surface::{ByteOffset, SurfaceOperationId, SurfaceStreamId};

    use crate::surface_projection::TuiStreamDeliveryWatermark;

    // The refusing result needs a child on screen and a turn the controller
    // runs, which takes a live child thread; it is checked in a real
    // terminal, not here.
    #[test]
    fn a_message_is_never_refused_while_main_is_on_screen() {
        let control = TuiSurfaceTaskControl::isolated_for_test();
        assert!(control.view().is_none());
        assert!(
            control
                .message_would_miss_the_conversation_in_view()
                .is_none(),
            "no view, no turn: nothing to miss"
        );

        let host = orca_runtime::runtime_host::RuntimeHost::start_with_background_capacity(1)
            .expect("runtime host");
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let attachment = crate::protocol::SessionAttachmentId::new(1);
        control.bind_view(crate::hosted_view::HostedView::new(
            host.handle(),
            event_tx.clone(),
            std::sync::Arc::new(std::sync::Mutex::new(
                crate::attachment_routing::AttachmentRouting::new(attachment),
            )),
            event_tx,
            attachment,
        ));
        assert!(control.view().is_some());
        assert!(
            control
                .message_would_miss_the_conversation_in_view()
                .is_none(),
            "main is on screen"
        );

        control.unbind_view();
        assert!(control.view().is_none());
    }

    #[test]
    fn a_message_in_an_agents_view_is_handed_back_whether_or_not_a_turn_runs() {
        let on_child = crate::hosted_child::live_child_for_test::ViewOnChild::start();
        let control = &on_child.control;
        assert!(on_child.view.has_focus(), "a child is on screen");
        // No surface operation is active and none is armed.
        assert_eq!(
            control.message_would_miss_the_conversation_in_view(),
            Some(crate::hosted_view::OutOfStep::AgentOnScreen)
        );
        // A turn the controller runs changes nothing about it.
        {
            let mut hosted = control.lock_hosted();
            hosted.surface_activation_armed = true;
        }
        assert_eq!(
            control.message_would_miss_the_conversation_in_view(),
            Some(crate::hosted_view::OutOfStep::AgentOnScreen)
        );
        {
            let mut hosted = control.lock_hosted();
            hosted.surface_activation_armed = false;
        }
        on_child.shutdown();
    }

    fn test_surface_operation_id(seed: u8) -> SurfaceOperationId {
        let mut bytes = [seed; 16];
        bytes[6] = 0x70 | (seed & 0x0f);
        bytes[8] = 0x80 | (seed & 0x3f);
        SurfaceOperationId::try_from_bytes(bytes).expect("surface operation id")
    }

    #[test]
    fn a_submit_a_thread_is_handling_is_named_on_that_thread_until_it_is_done() {
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let token = crate::protocol::SubmitToken::new(3);
        assert_eq!(control.submit_token(), None);

        {
            let handling = control.handle_submit(Some(token));
            assert_eq!(control.submit_token(), Some(token));
            assert!(!handling.operation_became_active());
            // The operations of another thread are not this submit's.
            let other = control.clone();
            std::thread::spawn(move || assert_eq!(other.submit_token(), None))
                .join()
                .expect("the other thread");
            assert_eq!(control.submit_token(), Some(token));
        }

        assert_eq!(control.submit_token(), None, "it is done");
        // A submit that was given no token has none to carry.
        let handling = control.handle_submit(None);
        assert_eq!(control.submit_token(), None);
        assert!(!handling.operation_became_active());
        drop(handling);

        // One handled inside another ends first, and leaves the other named.
        let outer = control.handle_submit(Some(token));
        let inner = control.handle_submit(Some(crate::protocol::SubmitToken::new(4)));
        assert_eq!(
            control.submit_token(),
            Some(crate::protocol::SubmitToken::new(4))
        );
        drop(inner);
        assert_eq!(control.submit_token(), Some(token));
        drop(outer);
        assert_eq!(control.submit_token(), None);
    }

    #[test]
    fn typed_surface_control_is_constructible_without_a_local_interaction_broker() {
        let control = TuiSurfaceTaskControl::new();

        assert!(!control.is_shutdown());
        control.shutdown();
        assert!(control.is_shutdown());
    }

    #[test]
    fn transient_surface_unavailability_retries_until_success() {
        let mut calls = 0;
        let result = super::retry_transient_surface_unavailability(
            || {
                calls += 1;
                if calls < 3 {
                    Err(orca_runtime::surface::SurfaceClientCommandError::RuntimeUnavailable)
                } else {
                    Ok("committed")
                }
            },
            std::time::Duration::from_secs(1),
        );

        assert_eq!(result.unwrap(), "committed");
        assert_eq!(calls, 3);
    }

    #[test]
    fn permanent_surface_error_is_not_retried() {
        let mut calls = 0;
        let error = super::retry_transient_surface_unavailability(
            || {
                calls += 1;
                Err::<(), _>(orca_runtime::surface::SurfaceClientCommandError::Unauthorized)
            },
            std::time::Duration::from_secs(1),
        )
        .unwrap_err();

        assert!(matches!(
            error,
            orca_runtime::surface::SurfaceClientCommandError::Unauthorized
        ));
        assert_eq!(calls, 1);
    }

    #[test]
    fn transient_surface_unavailability_stops_at_deadline() {
        let mut calls = 0;
        let error = super::retry_transient_surface_unavailability(
            || {
                calls += 1;
                Err::<(), _>(orca_runtime::surface::SurfaceClientCommandError::RuntimeUnavailable)
            },
            std::time::Duration::ZERO,
        )
        .unwrap_err();

        assert!(matches!(
            error,
            orca_runtime::surface::SurfaceClientCommandError::RuntimeUnavailable
        ));
        assert_eq!(calls, 1);
    }

    #[test]
    fn shutdown_signals_and_joins_surface_presentation_tasks() {
        let surface_control = TuiSurfaceTaskControl::new();
        let monitor_control = surface_control.clone();
        let exited = Arc::new(AtomicBool::new(false));
        let monitor_exited = Arc::clone(&exited);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let operation_id = test_surface_operation_id(7);
        surface_control
            .spawn_surface_presentation(
                operation_id.clone(),
                "test-surface-presentation",
                move |cancellation| {
                    started_tx.send(()).expect("signal monitor start");
                    while !cancellation.is_cancelled() && !monitor_control.is_shutdown() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    monitor_exited.store(true, Ordering::Release);
                },
            )
            .expect("spawn supervised presentation");
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("presentation monitor started");

        surface_control.shutdown();

        assert!(exited.load(Ordering::Acquire));
        assert!(
            surface_control
                .spawn_surface_presentation(operation_id, "late-surface-presentation", |_| {},)
                .is_err(),
            "shutdown must reject unowned presentation tasks"
        );
    }

    #[test]
    fn replacement_surface_presentation_retires_the_same_operation_observer() {
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let operation_id = test_surface_operation_id(9);
        let first_exited = Arc::new(AtomicBool::new(false));
        let first_exited_task = Arc::clone(&first_exited);
        let (first_started_tx, first_started_rx) = std::sync::mpsc::sync_channel(1);
        let (first_cancelled_tx, first_cancelled_rx) = std::sync::mpsc::sync_channel(1);
        let (release_first_tx, release_first_rx) = std::sync::mpsc::sync_channel(1);
        controller
            .spawn_surface_presentation(
                operation_id.clone(),
                "first-surface-presentation",
                move |cancellation| {
                    first_started_tx.send(()).expect("first task started");
                    while !cancellation.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    first_cancelled_tx
                        .send(())
                        .expect("first task observed cancellation");
                    release_first_rx.recv().expect("release first presentation");
                    first_exited_task.store(true, Ordering::Release);
                },
            )
            .expect("first presentation");
        first_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("first presentation started");

        let (replacement_started_tx, replacement_started_rx) = std::sync::mpsc::sync_channel(1);
        let replacement_controller = controller.clone();
        let replacement_operation_id = operation_id.clone();
        let (replacement_result_tx, replacement_result_rx) = std::sync::mpsc::sync_channel(1);
        let replacement = std::thread::spawn(move || {
            let result = replacement_controller.spawn_surface_presentation(
                replacement_operation_id,
                "replacement-surface-presentation",
                move |cancellation| {
                    replacement_started_tx
                        .send(())
                        .expect("replacement task started");
                    while !cancellation.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                },
            );
            replacement_result_tx
                .send(result)
                .expect("replacement result");
        });

        first_cancelled_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("first observer cancellation");
        assert!(
            replacement_started_rx.try_recv().is_err(),
            "replacement must not start before the prior observer settles"
        );
        release_first_tx
            .send(())
            .expect("allow first observer to settle");
        replacement_result_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("replacement result")
            .expect("replacement presentation");
        replacement.join().expect("replacement spawner");

        replacement_started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("replacement presentation started");
        assert!(
            first_exited.load(Ordering::Acquire),
            "replacement must join the previous observer before returning"
        );
        controller.retire_surface_presentation(&operation_id);
    }

    #[test]
    fn shutdown_waits_for_an_observer_already_being_retired() {
        let controller = TuiSurfaceTaskControl::new();
        let operation_id = test_surface_operation_id(11);
        let (started_tx, started_rx) = std::sync::mpsc::sync_channel(1);
        let (cancelled_tx, cancelled_rx) = std::sync::mpsc::sync_channel(1);
        let (release_tx, release_rx) = std::sync::mpsc::sync_channel(1);
        controller
            .spawn_surface_presentation(
                operation_id.clone(),
                "retiring-surface-presentation",
                move |cancellation| {
                    started_tx.send(()).expect("observer started");
                    while !cancellation.is_cancelled() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    cancelled_tx.send(()).expect("observer saw cancellation");
                    release_rx.recv().expect("release retiring observer");
                },
            )
            .expect("spawn observer");
        started_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("observer started");

        let retiring_controller = controller.clone();
        let retiring_operation_id = operation_id.clone();
        let retire = std::thread::spawn(move || {
            retiring_controller.retire_surface_presentation(&retiring_operation_id);
        });
        cancelled_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("observer entered retirement");

        let (shutdown_done_tx, shutdown_done_rx) = std::sync::mpsc::sync_channel(1);
        let shutdown_controller = controller.clone();
        let shutdown = std::thread::spawn(move || {
            shutdown_controller.shutdown();
            shutdown_done_tx.send(()).expect("shutdown result");
        });
        assert!(
            shutdown_done_rx
                .recv_timeout(Duration::from_millis(50))
                .is_err(),
            "shutdown must wait for the transition owner to join the retiring observer"
        );

        release_tx.send(()).expect("settle retiring observer");
        retire.join().expect("retire observer");
        shutdown_done_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("shutdown completed after retirement");
        shutdown.join().expect("shutdown thread");
    }

    #[test]
    fn queued_interaction_round_trip_wakes_runtime_waiter() {
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, event_rx) = crossbeam_channel::unbounded();
        let waiting = controller.clone();
        let waiter = std::thread::spawn(move || {
            waiting.await_queue_interaction(
                "main",
                &event_tx,
                "request-1".to_string(),
                crate::protocol::TuiInteractionKind::UserInput,
                |key| crate::protocol::TuiEvent::UserInputRequested {
                    key,
                    questionnaire: crate::protocol::TuiUserInputQuestionnaire::single(
                        "question",
                        Vec::new(),
                    ),
                },
            )
        });
        let key = match event_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("queued event")
        {
            crate::protocol::TuiEvent::UserInputRequested { key, .. } => key,
            event => panic!("unexpected queued event: {event:?}"),
        };
        assert!(
            controller
                .respond(
                    &key,
                    &crate::protocol::TuiInteractionResponse::UserInput("answer".to_string())
                )
                .expect("respond queued interaction")
        );
        assert_eq!(
            waiter
                .join()
                .expect("waiter join")
                .expect("waiter response"),
            crate::protocol::TuiInteractionResponse::UserInput("answer".to_string())
        );
    }

    #[test]
    fn surface_delivery_watermark_survives_background_detach_until_terminal_clear() {
        let controller = TuiSurfaceTaskControl::isolated_for_test();
        let mut operation_bytes = [7; 16];
        operation_bytes[6] = 0x77;
        operation_bytes[8] = 0x87;
        let operation_id =
            SurfaceOperationId::try_from_bytes(operation_bytes).expect("operation id");
        let mut stream_bytes = [8; 16];
        stream_bytes[6] = 0x78;
        stream_bytes[8] = 0x88;
        let stream_id = SurfaceStreamId::try_from_bytes(stream_bytes).expect("stream id");
        let watermark =
            TuiStreamDeliveryWatermark::from([(stream_id.clone(), ByteOffset::new(17))]);

        controller.remember_surface_delivery_watermark(operation_id.clone(), watermark.clone());
        assert_eq!(
            controller.surface_delivery_watermark(&operation_id),
            watermark
        );

        controller.clear_surface_delivery_watermark(&operation_id);
        assert!(
            controller
                .surface_delivery_watermark(&operation_id)
                .is_empty()
        );
    }

    #[test]
    fn queued_submission_releases_idle_surface_activation_arm() {
        let control = TuiSurfaceTaskControl::isolated_for_test();
        assert!(control.begin_surface_activation().expect("arm activation"));

        control.cancel_surface_activation_if_idle();

        assert!(
            control
                .begin_surface_activation()
                .expect("re-arm activation")
        );
    }

    fn queue(texts: &[&str]) -> PromptQueueSnapshot {
        let mut state = PromptQueueState::from_snapshot(PromptQueueSnapshot::default());
        let mut snapshot = PromptQueueSnapshot::default();
        for (at, text) in texts.iter().enumerate() {
            snapshot = state
                .apply(
                    PromptQueueAction::Add {
                        input: (*text).into(),
                    },
                    at as i64,
                )
                .unwrap();
        }
        snapshot
    }

    fn texts(
        snapshot: &PromptQueueSnapshot,
        ids: &[orca_runtime::prompt_queue::QueuedSubmissionId],
    ) -> Vec<String> {
        ids.iter()
            .map(|id| {
                snapshot
                    .items
                    .iter()
                    .find(|item| &item.id == id)
                    .map(|item| item.input.text.clone())
                    .unwrap()
            })
            .collect()
    }

    #[test]
    fn a_follow_up_sent_now_goes_ahead_of_everything_queued() {
        let snapshot = queue(&["first", "second", "urgent"]);
        let order = newest_first_order(&snapshot).expect("reorder");
        assert_eq!(texts(&snapshot, &order), ["urgent", "first", "second"]);

        assert_eq!(
            newest_first_order(&queue(&["urgent"])),
            None,
            "alone in the queue it is already first"
        );
    }

    #[test]
    fn a_follow_up_sent_now_stays_behind_the_item_that_is_running() {
        let mut snapshot = queue(&["running", "second", "urgent"]);
        snapshot.dispatch = Some(QueueDispatchFence::Accepted {
            submission_id: snapshot.items[0].id.clone(),
            client_user_message_id: snapshot.items[0].client_user_message_id.clone(),
            operation_id: "operation".into(),
            accepted_revision: snapshot.revision,
        });

        let order = newest_first_order(&snapshot).expect("reorder");
        assert_eq!(texts(&snapshot, &order), ["running", "urgent", "second"]);
    }

    /// Holds a turn open until it is cancelled.
    struct WaitForCancelExecutor {
        entered: std::sync::mpsc::SyncSender<()>,
    }

    impl orca_runtime::runtime_host::ThreadOperationExecutor for WaitForCancelExecutor {
        fn run_turn(
            &self,
            thread: &mut orca_runtime::thread::RuntimeThread,
            _request: &orca_runtime::runtime_host::HostedTurnRequest,
            _generation: &orca_runtime::runtime_host::GenerationContext,
            _events: &mut orca_core::event_schema::EventFactory,
            _writer: &mut (dyn std::io::Write + Send),
            cancel: &orca_core::cancel::CancelToken,
        ) -> std::io::Result<orca_runtime::runtime_host::ThreadOperationOutcome> {
            let _ = self.entered.send(());
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while !cancel.is_cancelled() && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            let status = if cancel.is_cancelled() {
                orca_core::event_schema::RunStatus::Cancelled
            } else {
                orca_core::event_schema::RunStatus::Success
            };
            thread.lifecycle_mut().finish_task(status.clone());
            Ok(status.into())
        }
    }

    /// Counts the turns a thread runs and ends each at once.
    struct CountingExecutor {
        turns: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct HeldExecutor {
        entered: crossbeam_channel::Sender<orca_core::cancel::CancelToken>,
        release: crossbeam_channel::Receiver<()>,
    }

    impl orca_runtime::runtime_host::ThreadOperationExecutor for HeldExecutor {
        fn run_turn(
            &self,
            _thread: &mut orca_runtime::thread::RuntimeThread,
            _request: &orca_runtime::runtime_host::HostedTurnRequest,
            _generation: &orca_runtime::runtime_host::GenerationContext,
            _events: &mut orca_core::event_schema::EventFactory,
            _writer: &mut (dyn std::io::Write + Send),
            cancel: &orca_core::cancel::CancelToken,
        ) -> std::io::Result<orca_runtime::runtime_host::ThreadOperationOutcome> {
            self.entered.send(cancel.clone()).unwrap();
            let _ = self.release.recv_timeout(Duration::from_secs(12));
            Ok(orca_core::event_schema::RunStatus::Cancelled.into())
        }
    }

    fn with_shutdown_waiting(
        check: impl FnOnce(&TuiSurfaceTaskControl, &crossbeam_channel::Receiver<()>),
    ) {
        let home = crate::test_support::isolate_orca_home();
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().into());
        let (entered, running) = crossbeam_channel::bounded(1);
        let (release, gate) = crossbeam_channel::bounded(1);
        let host =
            orca_runtime::runtime_host::RuntimeHost::start_with_executor(Arc::new(HeldExecutor {
                entered,
                release: gate,
            }))
            .unwrap();
        let main = host.start_thread(config, "main").unwrap();
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (sender, _events) = crossbeam_channel::unbounded();
        crate::hosted_session::announce_runtime_ready(&main, &sender, &control);
        main.prompt_queue(PromptQueueAction::Add {
            input: orca_runtime::prompt_queue::PromptQueueInput::text("held queued turn"),
        })
        .unwrap();
        let cancel = running.recv_timeout(Duration::from_secs(5)).unwrap();
        let (done, returned) = crossbeam_channel::bounded(1);
        let shutting_down = control.clone();
        let worker = std::thread::spawn(move || {
            shutting_down.shutdown();
            let _ = done.send(());
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cancel.is_cancelled() {
            assert!(
                std::time::Instant::now() < deadline,
                "shutdown did not interrupt main"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        check(&control, &returned);
        drop(release);
        worker.join().unwrap();
        host.shutdown().unwrap();
    }

    #[test]
    fn shutdown_bounds_only_the_tui_wait_for_an_uncooperative_queued_turn() {
        // This bounds the TUI completion wait, not process exit: the host still joins the worker.
        with_shutdown_waiting(|_, returned| {
            returned
                .recv_timeout(Duration::from_millis(5500))
                .expect("TUI shutdown is still waiting for the held worker");
        });
    }

    #[test]
    fn shutdown_refuses_a_queue_approval_after_interrupt() {
        with_shutdown_waiting(|control, _| {
            let late = control.clone();
            let (sender, requests) = crossbeam_channel::unbounded();
            let (done, result) = crossbeam_channel::bounded(1);
            let waiter = std::thread::spawn(move || {
                let answer = late.await_queue_interaction(
                    "main",
                    &sender,
                    "late".into(),
                    crate::protocol::TuiInteractionKind::Approval,
                    |key| crate::protocol::TuiEvent::ApprovalNeeded {
                        key,
                        tool: "edit".into(),
                        target: None,
                        preview: None,
                    },
                );
                let _ = done.send(answer);
            });
            let refused = result.recv_timeout(Duration::from_secs(1));
            control.cancel_queue_interactions();
            waiter.join().unwrap();
            assert!(
                matches!(refused, Ok(Err(error)) if error.kind() == std::io::ErrorKind::Interrupted)
            );
            assert!(requests.try_recv().is_err());
        });
    }

    impl orca_runtime::runtime_host::ThreadOperationExecutor for CountingExecutor {
        fn run_turn(
            &self,
            thread: &mut orca_runtime::thread::RuntimeThread,
            _request: &orca_runtime::runtime_host::HostedTurnRequest,
            _generation: &orca_runtime::runtime_host::GenerationContext,
            _events: &mut orca_core::event_schema::EventFactory,
            _writer: &mut (dyn std::io::Write + Send),
            _cancel: &orca_core::cancel::CancelToken,
        ) -> std::io::Result<orca_runtime::runtime_host::ThreadOperationOutcome> {
            self.turns.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let status = orca_core::event_schema::RunStatus::Success;
            thread.lifecycle_mut().finish_task(status.clone());
            Ok(status.into())
        }
    }

    #[test]
    fn a_thread_the_view_moved_away_from_does_not_wake_for_its_finished_agents() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        let turns = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let host = orca_runtime::runtime_host::RuntimeHost::start_with_executor(Arc::new(
            CountingExecutor {
                turns: Arc::clone(&turns),
            },
        ))
        .expect("runtime host");
        let main = host
            .start_thread(config.clone(), "main")
            .expect("main thread");
        let other = host.start_thread(config, "other").expect("other thread");
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        crate::hosted_session::announce_runtime_ready(&main, &event_tx, &control);
        // The view moves on, as it does for a side conversation.
        crate::hosted_session::announce_runtime_ready(&other, &event_tx, &control);

        let registry = main.task_registry();
        let agent = registry.create_subagent("survey the crate".to_string(), None);
        registry.mark_subagent_result_pending(&agent.id);
        registry
            .complete(&agent.id, "survey the crate: done".to_string())
            .expect("finish the agent");
        std::thread::sleep(Duration::from_millis(400));
        let woken = turns.load(std::sync::atomic::Ordering::SeqCst);

        main.shutdown().expect("main shutdown");
        other.shutdown().expect("other shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(value) => unsafe { std::env::set_var("ORCA_HOME", value) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
        assert_eq!(woken, 0, "main started a turn nobody would see");
    }

    #[test]
    fn interrupting_while_a_child_is_in_view_leaves_the_childs_turn_running() {
        // Showing a child binds the queue to its thread, and Ctrl+C then
        // cancelled the child's own generation directly, although focusing
        // a child never takes over cancellation; the child stops from the
        // Agents panel, where its task records it.
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        config.history_mode = orca_core::config::HistoryMode::Record;
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let host = orca_runtime::runtime_host::RuntimeHost::start_with_executor(Arc::new(
            WaitForCancelExecutor {
                entered: entered_tx,
            },
        ))
        .expect("runtime host");
        let child = host
            .start_thread(config, "child in view")
            .expect("child thread");
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let _ = control.bind_prompt_queue_runtime(child.clone(), &event_tx);
        let operation = child
            .start_turn(
                orca_runtime::runtime_host::HostedTurnRequest::new("child work"),
                std::io::sink(),
            )
            .expect("start the child turn");
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the child turn is running");
        let surface = child.surface();
        let attachment = match surface.attach_fresh(orca_runtime::surface::FreshAttachRequest {
            request_id: orca_runtime::surface::SurfaceRequestId::new(),
            role: orca_runtime::surface::SurfaceAttachmentRole::Tui,
            requested_capabilities: std::collections::BTreeSet::from([
                orca_runtime::surface::SurfaceCapability::ReadSnapshot,
            ]),
            interaction_capabilities: Default::default(),
        }) {
            orca_runtime::surface::AttachResult::FreshAttached { attachment } => attachment,
            orca_runtime::surface::AttachResult::Denied { reason } => {
                panic!("attach to the child: denied {reason:?}")
            }
            orca_runtime::surface::AttachResult::Unavailable { reason } => {
                panic!("attach to the child: unavailable {reason:?}")
            }
            _ => panic!("attach to the child"),
        };
        // A turn started outside the typed surface has no surface operation;
        // the one a focused child's live turn has is stood in for here.
        let operation_id = orca_runtime::surface::SurfaceOperationId::try_from_bytes(
            *uuid::Uuid::now_v7().as_bytes(),
        )
        .expect("operation id");
        control
            .install_focused_child_surface(attachment.client.clone(), operation_id)
            .expect("focus the child");

        assert!(
            !control.interrupt_current().expect("interrupt"),
            "nothing of the parent's is running to interrupt"
        );
        assert!(
            operation.wait_timeout(Duration::from_millis(300)).is_none(),
            "the child's turn keeps running"
        );

        let _ = child.interrupt_active();
        let _ = operation.wait_timeout(Duration::from_secs(10));
        child.shutdown().expect("child shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(value) => unsafe { std::env::set_var("ORCA_HOME", value) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn ctrl_enter_steers_a_turn_the_runtime_started_on_its_own() {
        // A queued message or a wake after background agents finish runs
        // without a TUI operation, and Ctrl+Enter then only queued the text
        // for later instead of sending it into the running turn.
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let host = orca_runtime::runtime_host::RuntimeHost::start_with_executor(Arc::new(
            WaitForCancelExecutor {
                entered: entered_tx,
            },
        ))
        .expect("runtime host");
        let thread = host
            .start_thread(config, "runtime-started turn")
            .expect("runtime thread");
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let _ = control.bind_prompt_queue_runtime(thread.clone(), &event_tx);
        let operation = thread
            .start_turn(
                orca_runtime::runtime_host::HostedTurnRequest::new("woken"),
                std::io::sink(),
            )
            .expect("start the turn");
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the turn is running");

        let outcome = control
            .submit_now(
                "also check the tests".to_string(),
                orca_runtime::mentions::MentionBindings::default(),
                Vec::new(),
            )
            .expect("submit now");

        assert!(
            matches!(outcome, super::SubmitNowOutcome::Steered),
            "Ctrl+Enter must steer the running turn"
        );
        let _ = thread.interrupt_active();
        let _ = operation.wait_timeout(Duration::from_secs(10));
        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(value) => unsafe { std::env::set_var("ORCA_HOME", value) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }

    #[test]
    fn esc_interrupts_a_turn_the_runtime_started_on_its_own() {
        let _guard = crate::test_support::lock_process_env();
        let home = tempfile::tempdir().unwrap();
        let previous = std::env::var_os("ORCA_HOME");
        unsafe { std::env::set_var("ORCA_HOME", home.path()) };
        let mut config = crate::test_support::test_run_config();
        config.cwd = Some(home.path().to_path_buf());
        let (entered_tx, entered_rx) = std::sync::mpsc::sync_channel(1);
        let host = orca_runtime::runtime_host::RuntimeHost::start_with_executor(Arc::new(
            WaitForCancelExecutor {
                entered: entered_tx,
            },
        ))
        .expect("runtime host");
        let thread = host
            .start_thread(config, "runtime-started turn")
            .expect("runtime thread");
        let control = TuiSurfaceTaskControl::isolated_for_test();
        let (event_tx, _event_rx) = crossbeam_channel::unbounded();
        let _ = control.bind_prompt_queue_runtime(thread.clone(), &event_tx);

        // Neither the TUI nor its queue started this turn, as when a finished
        // background agent wakes the main thread.
        let operation = thread
            .start_turn(
                orca_runtime::runtime_host::HostedTurnRequest::new("woken"),
                std::io::sink(),
            )
            .expect("start the turn");
        entered_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("the turn is running");

        assert!(
            control.interrupt_current().expect("interrupt"),
            "Esc reaches the running turn"
        );
        assert!(
            operation.wait_timeout(Duration::from_secs(10)).is_some(),
            "the turn ends instead of running on"
        );

        thread.shutdown().expect("thread shutdown");
        host.shutdown().expect("host shutdown");
        match previous {
            Some(value) => unsafe { std::env::set_var("ORCA_HOME", value) },
            None => unsafe { std::env::remove_var("ORCA_HOME") },
        }
    }
}
