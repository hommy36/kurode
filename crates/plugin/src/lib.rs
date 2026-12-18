//! Embedded Lua 5.4 plugin host for Kurode.
//!
//! Plugins live in `<config_dir>/plugins/*.lua` (trusted globally) and
//! `<workspace>/.kurode/plugins/*.lua` (requires explicit workspace trust).
//! Every Lua chunk and callback runs under an instruction-count and wall-time
//! budget so a runaway plugin is aborted without freezing the UI. Callbacks
//! only record [`PluginEffect`] values; the application applies them after the
//! Lua call returns, avoiding re-entrant locks into the UI state.
//!
//! Each plugin runs in its own worker thread with its own Lua VM. Calls from
//! the manager wait on a bounded channel receive, so even a blocking C function
//! cannot freeze the manager: the worker is abandoned, rebuilt from source and
//! the call returns a warning.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use mlua::chunk::ChunkMode;
use mlua::{
    Function, HookTriggers, Lua, LuaOptions, RegistryKey, Result as LuaResult, StdLib, Table,
    Value, Variadic, VmState,
};

/// Directory (under the user config dir) scanned for global plugins.
pub const PLUGINS_DIR_NAME: &str = "plugins";
/// Directory (under the workspace root) scanned for project plugins.
pub const WORKSPACE_PLUGINS_DIR: &str = ".kurode/plugins";

const HOOK_INSTRUCTION_INTERVAL: u32 = 1_000;
const DEFAULT_MAX_INSTRUCTIONS: u64 = 2_000_000;
const DEFAULT_MAX_DURATION: Duration = Duration::from_millis(50);
const MAX_EFFECTS_PER_CALL: usize = 64;
const MAX_EFFECT_BYTES_PER_CALL: usize = 1024 * 1024;
const MAX_EVENT_EFFECTS: usize = 256;
const MAX_EVENT_EFFECT_BYTES: usize = 1024 * 1024;
const MIN_EVENT_DURATION_BUDGET: Duration = Duration::from_millis(100);
const PLUGIN_MEMORY_LIMIT_BYTES: usize = 64 * 1024 * 1024;
const MAX_PLUGIN_FILE_BYTES: u64 = 1024 * 1024;
const MAX_COMMANDS_PER_PLUGIN: usize = 128;
const MAX_COMMANDS_GLOBAL: usize = 256;
const MAX_HOOKS_PER_PLUGIN: usize = 128;
const MAX_HOOKS_GLOBAL: usize = 256;
const MAX_STRING_REP_BYTES: usize = 8 * 1024 * 1024;
const MAX_STRING_PATTERN_BYTES: usize = 4096;
const HARD_TIMEOUT_MARGIN: Duration = Duration::from_millis(250);

/// Execution budget applied to every plugin chunk and callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PluginBudget {
    pub max_instructions: u64,
    pub max_duration: Duration,
}

impl Default for PluginBudget {
    fn default() -> Self {
        Self {
            max_instructions: DEFAULT_MAX_INSTRUCTIONS,
            max_duration: DEFAULT_MAX_DURATION,
        }
    }
}

/// Where a plugin file was discovered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginScope {
    Global,
    Workspace,
}

/// One discovered and loaded plugin file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDescriptor {
    pub name: String,
    pub path: PathBuf,
    pub scope: PluginScope,
}

/// Command metadata registered via `ide.register_command`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginCommandInfo {
    pub id: String,
    pub title: String,
    pub keybinding: Option<String>,
    pub plugin: String,
}

/// Toast severity requested by `ide.ui.notify`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PluginNotifyLevel {
    Info,
    Warn,
    Error,
}

/// Side effects collected from Lua callbacks and applied by the main loop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PluginEffect {
    Notify {
        level: PluginNotifyLevel,
        message: String,
    },
    PtySend {
        id: u64,
        text: String,
        submit: bool,
    },
}

/// Supported lifecycle hook events (`ide.on`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PluginEvent {
    Open,
    Save,
    Diagnostics,
}

impl PluginEvent {
    pub fn lua_name(self) -> &'static str {
        match self {
            Self::Open => "on_open",
            Self::Save => "on_save",
            Self::Diagnostics => "on_diagnostics",
        }
    }
}

/// One diagnostic exposed to Lua via `ide.buffer.diagnostics()`.
/// Line and column numbers are 1-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginDiagnostic {
    pub line: usize,
    pub column: usize,
    pub end_line: usize,
    pub end_column: usize,
    pub severity: String,
    pub message: String,
    pub source: Option<String>,
}

/// Selection exposed to Lua via `ide.buffer.selection()`.
/// Line and column numbers are 1-based.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginSelection {
    pub text: String,
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
}

/// Active PTY information exposed to Lua via `ide.pty.active()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PluginPty {
    pub id: u64,
    pub name: String,
}

/// Snapshot of application state exposed through the `ide.*` read APIs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginContext {
    /// Workspace-relative path with forward slashes, or `None` for no file.
    pub path: Option<String>,
    pub text: String,
    pub selection: Option<PluginSelection>,
    pub diagnostics: Vec<PluginDiagnostic>,
    pub active_pty: Option<PluginPty>,
}

/// Result of invoking one command or dispatching event hooks.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginRunOutcome {
    pub effects: Vec<PluginEffect>,
    pub warnings: Vec<String>,
}

impl PluginRunOutcome {
    pub fn extend(&mut self, other: PluginRunOutcome) {
        self.effects.extend(other.effects);
        self.warnings.extend(other.warnings);
    }
}

/// Result of `reload_all` / initial discovery.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PluginLoadOutcome {
    pub loaded: usize,
    pub failed: usize,
    pub untrusted_workspace_plugins: usize,
    pub warnings: Vec<String>,
    /// Effects emitted by plugin top-level chunks during loading.
    pub effects: Vec<PluginEffect>,
}

struct PendingCommand {
    info: PluginCommandInfo,
    key: RegistryKey,
}

struct PendingHook {
    event: PluginEvent,
    key: RegistryKey,
}

#[derive(Default)]
struct HostState {
    context: PluginContext,
    effects: Vec<PluginEffect>,
    effect_bytes: usize,
    current_plugin: Option<String>,
    current_scope: Option<PluginScope>,
    in_callback: bool,
    pending_commands: Vec<PendingCommand>,
    pending_hooks: Vec<PendingHook>,
    pending_warnings: Vec<String>,
    registered_commands: usize,
    registered_hooks: usize,
}

impl HostState {
    fn clear_effects(&mut self) {
        self.effects.clear();
        self.effect_bytes = 0;
    }

    fn push_effect(&mut self, effect: PluginEffect, bytes: usize) -> Result<(), String> {
        if self.effects.len() >= MAX_EFFECTS_PER_CALL {
            return Err(format!(
                "plugin effect limit exceeded (max {MAX_EFFECTS_PER_CALL} per call)"
            ));
        }
        if self.effect_bytes.saturating_add(bytes) > MAX_EFFECT_BYTES_PER_CALL {
            return Err(format!(
                "plugin effect byte budget exceeded (max {MAX_EFFECT_BYTES_PER_CALL} bytes per call)"
            ));
        }
        self.effects.push(effect);
        self.effect_bytes = self.effect_bytes.saturating_add(bytes);
        Ok(())
    }
}

struct FunctionExecution {
    outcome: PluginRunOutcome,
    instructions: u64,
}

fn effect_bytes(effects: &[PluginEffect]) -> usize {
    effects
        .iter()
        .map(|effect| match effect {
            PluginEffect::Notify { message, .. } => message.len(),
            PluginEffect::PtySend { text, .. } => text.len(),
        })
        .sum()
}

struct BudgetState {
    active: bool,
    instructions: u64,
    started: Option<Instant>,
    triggered: bool,
    reason: Option<String>,
    max_instructions: u64,
    max_duration: Duration,
}

impl BudgetState {
    fn new(config: PluginBudget) -> Self {
        Self {
            active: false,
            instructions: 0,
            started: None,
            triggered: false,
            reason: None,
            max_instructions: config.max_instructions,
            max_duration: config.max_duration,
        }
    }

    fn start(&mut self) {
        self.active = true;
        self.instructions = 0;
        self.started = Some(Instant::now());
        self.triggered = false;
        self.reason = None;
    }

    fn stop(&mut self) {
        self.active = false;
        self.started = None;
    }
}

struct LuaVm {
    lua: Lua,
    host: Rc<RefCell<HostState>>,
    budget: Rc<RefCell<BudgetState>>,
}

enum WorkerRequest {
    Load(LoadRequest),
    InvokeCommand {
        command_id: String,
        context: PluginContext,
    },
    InvokeHook {
        hook_index: usize,
        event: PluginEvent,
        context: PluginContext,
    },
}

struct LoadRequest {
    source: String,
    path: PathBuf,
    name: String,
    scope: PluginScope,
    existing_commands: usize,
    existing_hooks: usize,
}

struct LoadReply {
    error: Option<String>,
    commands: Vec<PluginCommandInfo>,
    hooks: Vec<PluginEvent>,
    warnings: Vec<String>,
    effects: Vec<PluginEffect>,
}

struct RunReply {
    outcome: PluginRunOutcome,
    instructions: u64,
}

enum WorkerResponse {
    Load(LoadReply),
    Run(RunReply),
}

#[derive(Default)]
struct WorkerPluginState {
    name: String,
    commands: HashMap<String, RegistryKey>,
    hooks: Vec<(PluginEvent, RegistryKey)>,
}

struct WorkerHandle {
    tx: Sender<WorkerRequest>,
    rx: Arc<Mutex<Receiver<WorkerResponse>>>,
    _join: Option<JoinHandle<()>>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CallFailure {
    Timeout,
    Disconnected,
}

struct FailureInfo {
    outcome: PluginRunOutcome,
    elapsed: Duration,
    timed_out: bool,
}

enum SendError {
    Unavailable(String),
    Disconnected,
}

fn spawn_worker(budget_config: PluginBudget) -> WorkerHandle {
    let (tx, request_rx) = mpsc::channel::<WorkerRequest>();
    let (response_tx, rx) = mpsc::channel::<WorkerResponse>();
    let join = thread::Builder::new()
        .name("kurode-plugin-worker".to_owned())
        .spawn(move || {
            let vm = create_lua_vm(budget_config);
            let mut plugin_state = WorkerPluginState::default();
            while let Ok(request) = request_rx.recv() {
                match request {
                    WorkerRequest::Load(request) => {
                        let reply = worker_load(&vm, &mut plugin_state, request);
                        if response_tx.send(WorkerResponse::Load(reply)).is_err() {
                            break;
                        }
                    }
                    WorkerRequest::InvokeCommand {
                        command_id,
                        context,
                    } => {
                        let reply =
                            worker_invoke_command(&vm, &plugin_state, &command_id, &context);
                        if response_tx.send(WorkerResponse::Run(reply)).is_err() {
                            break;
                        }
                    }
                    WorkerRequest::InvokeHook {
                        hook_index,
                        event,
                        context,
                    } => {
                        let reply =
                            worker_invoke_hook(&vm, &plugin_state, hook_index, event, &context);
                        if response_tx.send(WorkerResponse::Run(reply)).is_err() {
                            break;
                        }
                    }
                }
            }
        })
        .expect("failed to spawn plugin worker thread");
    WorkerHandle {
        tx,
        rx: Arc::new(Mutex::new(rx)),
        _join: Some(join),
    }
}

fn exchange(
    worker: &WorkerHandle,
    request: WorkerRequest,
    timeout: Duration,
) -> Result<WorkerResponse, CallFailure> {
    worker
        .tx
        .send(request)
        .map_err(|_| CallFailure::Disconnected)?;
    let receiver = worker
        .rx
        .lock()
        .unwrap_or_else(|poison| poison.into_inner());
    match receiver.recv_timeout(timeout) {
        Ok(response) => Ok(response),
        Err(RecvTimeoutError::Timeout) => Err(CallFailure::Timeout),
        Err(RecvTimeoutError::Disconnected) => Err(CallFailure::Disconnected),
    }
}

fn worker_load(vm: &LuaVm, state: &mut WorkerPluginState, request: LoadRequest) -> LoadReply {
    let env = match create_plugin_env(&vm.lua) {
        Ok(env) => env,
        Err(error) => {
            return LoadReply {
                error: Some(format!(
                    "plugin '{}' failed to prepare environment: {error}",
                    request.name
                )),
                commands: Vec::new(),
                hooks: Vec::new(),
                warnings: Vec::new(),
                effects: Vec::new(),
            };
        }
    };
    {
        let mut host = vm.host.borrow_mut();
        host.pending_commands.clear();
        host.pending_hooks.clear();
        host.pending_warnings.clear();
        host.clear_effects();
        host.current_plugin = Some(request.name.clone());
        host.current_scope = Some(request.scope);
        host.in_callback = false;
        host.registered_commands = request.existing_commands;
        host.registered_hooks = request.existing_hooks;
    }
    vm.budget.borrow_mut().start();
    let chunk = vm
        .lua
        .load(&request.source)
        .set_name(format!("@{}", request.path.display()))
        .set_mode(ChunkMode::Text)
        .set_environment(env);
    let result = chunk.exec();
    let (triggered, reason) = {
        let mut budget = vm.budget.borrow_mut();
        budget.stop();
        (budget.triggered, budget.reason.clone())
    };
    let (pending_commands, pending_hooks, pending_warnings, effects) = {
        let mut host = vm.host.borrow_mut();
        host.current_plugin = None;
        host.current_scope = None;
        let effects = std::mem::take(&mut host.effects);
        host.effect_bytes = 0;
        (
            std::mem::take(&mut host.pending_commands),
            std::mem::take(&mut host.pending_hooks),
            std::mem::take(&mut host.pending_warnings),
            effects,
        )
    };
    if let Err(error) = result {
        let message = if triggered {
            let reason = reason.unwrap_or_else(|| "limit".to_owned());
            format!(
                "plugin '{}' aborted: execution budget exceeded ({reason})",
                request.name
            )
        } else {
            format!("plugin '{}' failed: {error}", request.name)
        };
        return LoadReply {
            error: Some(message),
            commands: Vec::new(),
            hooks: Vec::new(),
            warnings: pending_warnings,
            effects: Vec::new(),
        };
    }
    let mut commands = Vec::with_capacity(pending_commands.len());
    let mut command_keys = HashMap::new();
    for pending in pending_commands {
        commands.push(pending.info.clone());
        command_keys.insert(pending.info.id, pending.key);
    }
    let mut hooks = Vec::with_capacity(pending_hooks.len());
    let mut hook_keys = Vec::with_capacity(pending_hooks.len());
    for pending in pending_hooks {
        hooks.push(pending.event);
        hook_keys.push((pending.event, pending.key));
    }
    state.name = request.name;
    state.commands = command_keys;
    state.hooks = hook_keys;
    LoadReply {
        error: None,
        commands,
        hooks,
        warnings: pending_warnings,
        effects,
    }
}

fn execute_callback(
    vm: &LuaVm,
    plugin_name: &str,
    func: &Function,
    payload: Option<Table>,
    context: &PluginContext,
) -> FunctionExecution {
    {
        let mut host = vm.host.borrow_mut();
        host.context = context.clone();
        host.clear_effects();
        host.in_callback = true;
    }
    vm.budget.borrow_mut().start();
    let call_result = match payload {
        Some(payload) => func.call::<()>(payload),
        None => func.call::<()>(()),
    };
    let (triggered, reason, instructions) = {
        let mut budget = vm.budget.borrow_mut();
        budget.stop();
        (budget.triggered, budget.reason.clone(), budget.instructions)
    };
    let (effects, warnings) = if triggered {
        let mut host = vm.host.borrow_mut();
        host.in_callback = false;
        host.clear_effects();
        let reason = reason.unwrap_or_else(|| "limit".to_owned());
        (
            Vec::new(),
            vec![format!(
                "plugin '{plugin_name}' aborted: execution budget exceeded ({reason})"
            )],
        )
    } else if let Err(error) = call_result {
        let mut host = vm.host.borrow_mut();
        host.in_callback = false;
        host.clear_effects();
        (
            Vec::new(),
            vec![format!("plugin '{plugin_name}' error: {error}")],
        )
    } else {
        let mut host = vm.host.borrow_mut();
        host.in_callback = false;
        let effects = std::mem::take(&mut host.effects);
        host.effect_bytes = 0;
        (effects, Vec::new())
    };
    FunctionExecution {
        outcome: PluginRunOutcome { effects, warnings },
        instructions,
    }
}

fn worker_invoke_command(
    vm: &LuaVm,
    state: &WorkerPluginState,
    command_id: &str,
    context: &PluginContext,
) -> RunReply {
    let Some(key) = state.commands.get(command_id) else {
        return RunReply {
            outcome: PluginRunOutcome {
                effects: Vec::new(),
                warnings: vec![format!(
                    "plugin command '{command_id}' is no longer available"
                )],
            },
            instructions: 0,
        };
    };
    let Ok(func) = vm.lua.registry_value::<Function>(key) else {
        return RunReply {
            outcome: PluginRunOutcome {
                effects: Vec::new(),
                warnings: vec![format!(
                    "plugin command '{command_id}' is no longer available"
                )],
            },
            instructions: 0,
        };
    };
    let execution = execute_callback(vm, &state.name, &func, None, context);
    RunReply {
        outcome: execution.outcome,
        instructions: execution.instructions,
    }
}

fn worker_invoke_hook(
    vm: &LuaVm,
    state: &WorkerPluginState,
    hook_index: usize,
    event: PluginEvent,
    context: &PluginContext,
) -> RunReply {
    let Some((hook_event, key)) = state.hooks.get(hook_index) else {
        return RunReply {
            outcome: PluginRunOutcome {
                effects: Vec::new(),
                warnings: vec![format!(
                    "plugin '{}' hook is no longer available",
                    state.name
                )],
            },
            instructions: 0,
        };
    };
    if *hook_event != event {
        return RunReply {
            outcome: PluginRunOutcome {
                effects: Vec::new(),
                warnings: vec![format!(
                    "plugin '{}' hook for '{}' is no longer available",
                    state.name,
                    event.lua_name()
                )],
            },
            instructions: 0,
        };
    }
    let Ok(func) = vm.lua.registry_value::<Function>(key) else {
        return RunReply {
            outcome: PluginRunOutcome {
                effects: Vec::new(),
                warnings: vec![format!(
                    "plugin '{}' hook is no longer available",
                    state.name
                )],
            },
            instructions: 0,
        };
    };
    let mut payload = None;
    if let Ok(table) = vm.lua.create_table() {
        let _ = table.set("event", event.lua_name());
        if let Some(path) = context.path.as_deref() {
            let _ = table.set("path", path);
        }
        let _ = table.set("diagnostics", context.diagnostics.len() as i64);
        payload = Some(table);
    }
    let execution = execute_callback(vm, &state.name, &func, payload, context);
    RunReply {
        outcome: execution.outcome,
        instructions: execution.instructions,
    }
}

struct CommandEntry {
    info: PluginCommandInfo,
    scope: PluginScope,
    instance_id: usize,
}

#[derive(Clone)]
struct HookEntry {
    event: PluginEvent,
    plugin: String,
    instance_id: usize,
    hook_index: usize,
}

enum InstanceStatus {
    Ready,
    Failed(String),
}

struct PluginInstance {
    name: String,
    path: PathBuf,
    scope: PluginScope,
    source: Arc<str>,
    baseline_commands: usize,
    baseline_hooks: usize,
    worker: Option<WorkerHandle>,
    status: InstanceStatus,
}

#[derive(Default)]
struct RuntimeState {
    instances: Vec<PluginInstance>,
    commands: Vec<CommandEntry>,
    hooks: Vec<HookEntry>,
}

/// Embedded plugin manager owning per-plugin Lua workers and metadata caches.
pub struct PluginManager {
    config_dir: PathBuf,
    workspace_root: PathBuf,
    budget_config: PluginBudget,
    workspace_trusted: bool,
    workspace_plugins_pending: usize,
    plugins: Vec<PluginDescriptor>,
    state: RefCell<RuntimeState>,
}

impl PluginManager {
    /// Create a plugin manager and immediately load all authorized plugins.
    pub fn new(
        config_dir: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
    ) -> (Self, PluginLoadOutcome) {
        Self::with_budget(config_dir, workspace_root, PluginBudget::default())
    }

    /// Like [`PluginManager::new`] with a custom execution budget.
    pub fn with_budget(
        config_dir: impl Into<PathBuf>,
        workspace_root: impl Into<PathBuf>,
        budget: PluginBudget,
    ) -> (Self, PluginLoadOutcome) {
        let config_dir = config_dir.into();
        let workspace_root = workspace_root.into();
        let mut manager = Self {
            config_dir,
            workspace_root,
            budget_config: budget,
            workspace_trusted: false,
            workspace_plugins_pending: 0,
            plugins: Vec::new(),
            state: RefCell::new(RuntimeState::default()),
        };
        let outcome = manager.reload_all();
        (manager, outcome)
    }

    pub fn workspace_trusted(&self) -> bool {
        self.workspace_trusted
    }

    pub fn pending_workspace_plugins(&self) -> usize {
        self.workspace_plugins_pending
    }

    pub fn loaded_plugins(&self) -> &[PluginDescriptor] {
        &self.plugins
    }

    /// Metadata for all currently registered plugin commands.
    pub fn commands(&self) -> Vec<PluginCommandInfo> {
        let state = self.state.borrow();
        state
            .commands
            .iter()
            .map(|command| command.info.clone())
            .collect()
    }

    /// Whether any plugin registered a hook for `event`.
    pub fn has_hooks_for(&self, event: PluginEvent) -> bool {
        let state = self.state.borrow();
        state.hooks.iter().any(|hook| hook.event == event)
    }

    /// Trust the workspace's `.kurode/plugins/*.lua` files and load them.
    pub fn trust_workspace_plugins(&mut self) -> PluginLoadOutcome {
        self.workspace_trusted = true;
        self.reload_all()
    }

    /// Discard all plugin state and reload global plugins plus workspace
    /// plugins when the workspace has been trusted.
    pub fn reload_all(&mut self) -> PluginLoadOutcome {
        self.plugins.clear();
        self.workspace_plugins_pending = 0;
        {
            let mut state = self.state.borrow_mut();
            state.instances.clear();
            state.commands.clear();
            state.hooks.clear();
        }

        let mut outcome = PluginLoadOutcome::default();
        let global = scan_plugin_files(
            &self.config_dir.join(PLUGINS_DIR_NAME),
            PluginScope::Global,
            &mut outcome.warnings,
        );
        let workspace = scan_plugin_files(
            &self.workspace_root.join(WORKSPACE_PLUGINS_DIR),
            PluginScope::Workspace,
            &mut outcome.warnings,
        );
        let mut allowed: Vec<ScannedPlugin> = global;
        if self.workspace_trusted {
            allowed.extend(workspace);
        } else {
            self.workspace_plugins_pending = workspace.len();
            outcome.untrusted_workspace_plugins = workspace.len();
        }

        let mut load_effect_bytes = 0usize;
        for plugin in allowed {
            let mut warnings = Vec::new();
            match self.load_plugin(&plugin, &mut warnings) {
                Ok(effects) => {
                    outcome.loaded += 1;
                    outcome.warnings.extend(warnings);
                    let bytes = effect_bytes(&effects);
                    if outcome.effects.len().saturating_add(effects.len()) > MAX_EVENT_EFFECTS
                        || load_effect_bytes.saturating_add(bytes) > MAX_EVENT_EFFECT_BYTES
                    {
                        outcome.warnings.push(format!(
                            "plugin '{}' top-level effects aborted: load effect budget exceeded (max {MAX_EVENT_EFFECTS} effects / {MAX_EVENT_EFFECT_BYTES} bytes)",
                            plugin.name
                        ));
                    } else {
                        load_effect_bytes = load_effect_bytes.saturating_add(bytes);
                        outcome.effects.extend(effects);
                    }
                    self.plugins.push(PluginDescriptor {
                        name: plugin.name.clone(),
                        path: plugin.path.clone(),
                        scope: plugin.scope,
                    });
                }
                Err(message) => {
                    outcome.failed += 1;
                    outcome.warnings.extend(warnings);
                    outcome.warnings.push(message);
                }
            }
        }
        outcome
    }

    /// Execute a plugin command by id, collecting effects and warnings.
    pub fn invoke_command(&self, id: &str, context: &PluginContext) -> PluginRunOutcome {
        let target = {
            let state = self.state.borrow();
            state
                .commands
                .iter()
                .find(|command| command.info.id == id)
                .map(|command| (command.instance_id, command.info.plugin.clone()))
        };
        let Some((instance_id, plugin_name)) = target else {
            return PluginRunOutcome {
                effects: Vec::new(),
                warnings: vec![format!("plugin command '{id}' not found")],
            };
        };
        let request = WorkerRequest::InvokeCommand {
            command_id: id.to_owned(),
            context: context.clone(),
        };
        match self.run_instance_request(instance_id, &plugin_name, request) {
            Ok(WorkerResponse::Run(reply)) => reply.outcome,
            Ok(_) => PluginRunOutcome {
                effects: Vec::new(),
                warnings: vec![format!(
                    "plugin '{plugin_name}' returned an unexpected response"
                )],
            },
            Err(failure) => failure.outcome,
        }
    }

    /// Dispatch a lifecycle event to all registered `ide.on` hooks.
    pub fn dispatch_event(&self, event: PluginEvent, context: &PluginContext) -> PluginRunOutcome {
        let mut combined = PluginRunOutcome::default();
        let mut combined_bytes = 0usize;
        let mut total_instructions = 0u64;
        let event_max_instructions = self.budget_config.max_instructions.saturating_mul(2);
        let event_max_duration = self
            .budget_config
            .max_duration
            .saturating_mul(2)
            .max(MIN_EVENT_DURATION_BUDGET);
        let event_started = Instant::now();
        let mut hard_timeout_total = Duration::ZERO;
        let mut timed_out_instances: HashSet<usize> = HashSet::new();
        let hooks: Vec<HookEntry> = {
            let state = self.state.borrow();
            state
                .hooks
                .iter()
                .filter(|hook| hook.event == event)
                .cloned()
                .collect()
        };
        for hook in hooks {
            if timed_out_instances.contains(&hook.instance_id) {
                continue;
            }
            let request = WorkerRequest::InvokeHook {
                hook_index: hook.hook_index,
                event,
                context: context.clone(),
            };
            match self.run_instance_request(hook.instance_id, &hook.plugin, request) {
                Ok(WorkerResponse::Run(reply)) => {
                    let outcome = reply.outcome;
                    let bytes = effect_bytes(&outcome.effects);
                    if combined.effects.len().saturating_add(outcome.effects.len())
                        > MAX_EVENT_EFFECTS
                    {
                        combined.warnings.extend(outcome.warnings);
                        combined.warnings.push(format!(
                            "plugin '{}' event '{}' effects aborted: event effect count budget exceeded (max {MAX_EVENT_EFFECTS} effects per event)",
                            hook.plugin,
                            event.lua_name()
                        ));
                        break;
                    }
                    if combined_bytes.saturating_add(bytes) > MAX_EVENT_EFFECT_BYTES {
                        combined.warnings.extend(outcome.warnings);
                        combined.warnings.push(format!(
                            "plugin '{}' event '{}' effects aborted: event effect byte budget exceeded (max {MAX_EVENT_EFFECT_BYTES} bytes per event)",
                            hook.plugin,
                            event.lua_name()
                        ));
                        break;
                    }
                    combined_bytes = combined_bytes.saturating_add(bytes);
                    combined.extend(outcome);
                    total_instructions = total_instructions.saturating_add(reply.instructions);
                    let elapsed = event_started.elapsed().saturating_sub(hard_timeout_total);
                    if total_instructions >= event_max_instructions || elapsed >= event_max_duration
                    {
                        let reason = if elapsed >= event_max_duration {
                            "time limit"
                        } else {
                            "instruction limit"
                        };
                        combined.warnings.push(format!(
                            "plugin '{}' event '{}' aborted: event execution budget exceeded ({reason})",
                            hook.plugin,
                            event.lua_name()
                        ));
                        break;
                    }
                }
                Ok(_) => {
                    combined.warnings.push(format!(
                        "plugin '{}' event '{}' returned an unexpected response",
                        hook.plugin,
                        event.lua_name()
                    ));
                }
                Err(failure) => {
                    if failure.timed_out {
                        timed_out_instances.insert(hook.instance_id);
                        hard_timeout_total = hard_timeout_total.saturating_add(failure.elapsed);
                    }
                    combined.extend(failure.outcome);
                    if failure.timed_out {
                        continue;
                    }
                    let elapsed = event_started.elapsed().saturating_sub(hard_timeout_total);
                    if elapsed >= event_max_duration {
                        combined.warnings.push(format!(
                            "plugin '{}' event '{}' aborted: event execution budget exceeded (time limit)",
                            hook.plugin,
                            event.lua_name()
                        ));
                        break;
                    }
                }
            }
        }
        combined
    }

    fn hard_timeout(&self) -> Duration {
        self.budget_config
            .max_duration
            .saturating_add(HARD_TIMEOUT_MARGIN)
    }

    fn load_plugin(
        &self,
        plugin: &ScannedPlugin,
        warnings: &mut Vec<String>,
    ) -> Result<Vec<PluginEffect>, String> {
        let source = read_plugin_source(plugin)?;
        let (existing_commands, existing_hooks) = {
            let state = self.state.borrow();
            (state.commands.len(), state.hooks.len())
        };
        let source_arc: Arc<str> = Arc::from(source.as_str());
        let worker = spawn_worker(self.budget_config);
        let request = LoadRequest {
            source,
            path: plugin.path.clone(),
            name: plugin.name.clone(),
            scope: plugin.scope,
            existing_commands,
            existing_hooks,
        };
        let reply = match exchange(&worker, WorkerRequest::Load(request), self.hard_timeout()) {
            Ok(WorkerResponse::Load(reply)) => reply,
            Ok(_) => {
                return Err(format!(
                    "plugin '{}' failed: unexpected worker response",
                    plugin.name
                ));
            }
            Err(CallFailure::Timeout) => {
                return Err(format!(
                    "plugin '{}' aborted: execution hard timeout",
                    plugin.name
                ));
            }
            Err(CallFailure::Disconnected) => {
                return Err(format!(
                    "plugin '{}' failed: plugin worker terminated",
                    plugin.name
                ));
            }
        };
        warnings.extend(reply.warnings);
        if let Some(error) = reply.error {
            return Err(error);
        }
        let mut state = self.state.borrow_mut();
        let instance_id = state.instances.len();
        for info in reply.commands {
            if let Some(existing_index) = state
                .commands
                .iter()
                .position(|command| command.info.id == info.id)
            {
                if state.commands[existing_index].info.plugin != info.plugin
                    || state.commands[existing_index].scope != plugin.scope
                {
                    warnings.push(format!(
                        "plugin '{}' command '{}' conflicts with plugin '{}'; ignored",
                        plugin.name, info.id, state.commands[existing_index].info.plugin
                    ));
                    continue;
                }
                state.commands.remove(existing_index);
            }
            state.commands.push(CommandEntry {
                info,
                scope: plugin.scope,
                instance_id,
            });
        }
        for (hook_index, event) in reply.hooks.into_iter().enumerate() {
            state.hooks.push(HookEntry {
                event,
                plugin: plugin.name.clone(),
                instance_id,
                hook_index,
            });
        }
        state.instances.push(PluginInstance {
            name: plugin.name.clone(),
            path: plugin.path.clone(),
            scope: plugin.scope,
            source: source_arc,
            baseline_commands: existing_commands,
            baseline_hooks: existing_hooks,
            worker: Some(worker),
            status: InstanceStatus::Ready,
        });
        drop(state);
        Ok(reply.effects)
    }

    fn send_request(
        &self,
        instance_id: usize,
        request: WorkerRequest,
    ) -> Result<Arc<Mutex<Receiver<WorkerResponse>>>, SendError> {
        let state = self.state.borrow();
        let Some(instance) = state.instances.get(instance_id) else {
            return Err(SendError::Disconnected);
        };
        if let InstanceStatus::Failed(reason) = &instance.status {
            return Err(SendError::Unavailable(reason.clone()));
        }
        let Some(worker) = &instance.worker else {
            return Err(SendError::Disconnected);
        };
        worker
            .tx
            .send(request)
            .map_err(|_| SendError::Disconnected)?;
        Ok(worker.rx.clone())
    }

    fn run_instance_request(
        &self,
        instance_id: usize,
        plugin_name: &str,
        request: WorkerRequest,
    ) -> Result<WorkerResponse, FailureInfo> {
        let rx = match self.send_request(instance_id, request) {
            Ok(rx) => rx,
            Err(SendError::Unavailable(reason)) => {
                return Err(FailureInfo {
                    outcome: PluginRunOutcome {
                        effects: Vec::new(),
                        warnings: vec![format!("plugin '{plugin_name}' unavailable: {reason}")],
                    },
                    elapsed: Duration::ZERO,
                    timed_out: false,
                });
            }
            Err(SendError::Disconnected) => {
                return Err(self.handle_call_failure(
                    instance_id,
                    plugin_name,
                    CallFailure::Disconnected,
                    Duration::ZERO,
                ));
            }
        };
        let started = Instant::now();
        let timeout = self.hard_timeout();
        let received = {
            let receiver = rx.lock().unwrap_or_else(|poison| poison.into_inner());
            receiver.recv_timeout(timeout)
        };
        match received {
            Ok(response) => Ok(response),
            Err(RecvTimeoutError::Timeout) => Err(self.handle_call_failure(
                instance_id,
                plugin_name,
                CallFailure::Timeout,
                started.elapsed(),
            )),
            Err(RecvTimeoutError::Disconnected) => Err(self.handle_call_failure(
                instance_id,
                plugin_name,
                CallFailure::Disconnected,
                started.elapsed(),
            )),
        }
    }

    fn handle_call_failure(
        &self,
        instance_id: usize,
        plugin_name: &str,
        failure: CallFailure,
        elapsed: Duration,
    ) -> FailureInfo {
        let message = match failure {
            CallFailure::Timeout => {
                format!("plugin '{plugin_name}' aborted: execution hard timeout")
            }
            CallFailure::Disconnected => {
                format!("plugin '{plugin_name}' aborted: plugin worker terminated")
            }
        };
        self.rebuild_instance(instance_id);
        FailureInfo {
            outcome: PluginRunOutcome {
                effects: Vec::new(),
                warnings: vec![message],
            },
            elapsed,
            timed_out: true,
        }
    }

    fn rebuild_instance(&self, instance_id: usize) {
        let (name, path, scope, source, baseline_commands, baseline_hooks, old_worker) = {
            let mut state = self.state.borrow_mut();
            let Some(instance) = state.instances.get_mut(instance_id) else {
                return;
            };
            let old_worker = instance.worker.take();
            (
                instance.name.clone(),
                instance.path.clone(),
                instance.scope,
                instance.source.clone(),
                instance.baseline_commands,
                instance.baseline_hooks,
                old_worker,
            )
        };
        drop(old_worker);
        let worker = spawn_worker(self.budget_config);
        let request = LoadRequest {
            source: source.to_string(),
            path,
            name: name.clone(),
            scope,
            existing_commands: baseline_commands,
            existing_hooks: baseline_hooks,
        };
        match exchange(&worker, WorkerRequest::Load(request), self.hard_timeout()) {
            Ok(WorkerResponse::Load(reply)) => {
                if let Some(error) = reply.error {
                    self.mark_failed(instance_id, error);
                    return;
                }
                let mut state = self.state.borrow_mut();
                reconcile_metadata(
                    &mut state,
                    instance_id,
                    &name,
                    scope,
                    reply.commands,
                    reply.hooks,
                );
                if let Some(instance) = state.instances.get_mut(instance_id) {
                    instance.worker = Some(worker);
                    instance.status = InstanceStatus::Ready;
                }
            }
            Ok(_) => {
                self.mark_failed(
                    instance_id,
                    "rebuild returned unexpected response".to_owned(),
                );
            }
            Err(CallFailure::Timeout) => {
                self.mark_failed(instance_id, "rebuild hard timeout".to_owned());
            }
            Err(CallFailure::Disconnected) => {
                self.mark_failed(instance_id, "rebuild worker terminated".to_owned());
            }
        }
    }

    fn mark_failed(&self, instance_id: usize, reason: String) {
        let mut state = self.state.borrow_mut();
        if let Some(instance) = state.instances.get_mut(instance_id) {
            instance.worker = None;
            instance.status = InstanceStatus::Failed(reason);
        }
    }
}

fn reconcile_metadata(
    state: &mut RuntimeState,
    instance_id: usize,
    plugin_name: &str,
    scope: PluginScope,
    commands: Vec<PluginCommandInfo>,
    hooks: Vec<PluginEvent>,
) {
    let commands_match = {
        let old: Vec<&PluginCommandInfo> = state
            .commands
            .iter()
            .filter(|command| command.instance_id == instance_id)
            .map(|command| &command.info)
            .collect();
        old.len() == commands.len()
            && old
                .iter()
                .zip(commands.iter())
                .all(|(left, right)| *left == right)
    };
    if !commands_match {
        let insert_at = state
            .commands
            .iter()
            .position(|command| command.instance_id == instance_id)
            .unwrap_or(state.commands.len());
        state
            .commands
            .retain(|command| command.instance_id != instance_id);
        let mut position = insert_at.min(state.commands.len());
        for info in commands {
            if let Some(existing_index) = state
                .commands
                .iter()
                .position(|command| command.info.id == info.id)
            {
                if state.commands[existing_index].info.plugin != info.plugin
                    || state.commands[existing_index].scope != scope
                {
                    continue;
                }
                state.commands.remove(existing_index);
                if existing_index < position {
                    position -= 1;
                }
            }
            let index = position.min(state.commands.len());
            state.commands.insert(
                index,
                CommandEntry {
                    info,
                    scope,
                    instance_id,
                },
            );
            position = index + 1;
        }
    }
    let old_hooks: Vec<PluginEvent> = state
        .hooks
        .iter()
        .filter(|hook| hook.instance_id == instance_id)
        .map(|hook| hook.event)
        .collect();
    if old_hooks != hooks {
        let insert_at = state
            .hooks
            .iter()
            .position(|hook| hook.instance_id == instance_id)
            .unwrap_or(state.hooks.len());
        state.hooks.retain(|hook| hook.instance_id != instance_id);
        let mut position = insert_at.min(state.hooks.len());
        for (hook_index, event) in hooks.into_iter().enumerate() {
            let index = position.min(state.hooks.len());
            state.hooks.insert(
                index,
                HookEntry {
                    event,
                    plugin: plugin_name.to_owned(),
                    instance_id,
                    hook_index,
                },
            );
            position = index + 1;
        }
    }
}

fn read_plugin_source(plugin: &ScannedPlugin) -> Result<String, String> {
    let file = fs::File::open(&plugin.path)
        .map_err(|error| format!("plugin '{}' failed to read: {error}", plugin.name))?;
    let metadata = file
        .metadata()
        .map_err(|error| format!("plugin '{}' failed to read: {error}", plugin.name))?;
    if metadata.len() > MAX_PLUGIN_FILE_BYTES {
        return Err(format!(
            "plugin '{}' rejected: file too large ({} bytes; max {MAX_PLUGIN_FILE_BYTES} bytes)",
            plugin.name,
            metadata.len()
        ));
    }
    let mut source = String::new();
    file.take(MAX_PLUGIN_FILE_BYTES + 1)
        .read_to_string(&mut source)
        .map_err(|error| format!("plugin '{}' failed to read: {error}", plugin.name))?;
    if source.len() as u64 > MAX_PLUGIN_FILE_BYTES {
        return Err(format!(
            "plugin '{}' rejected: file too large (max {MAX_PLUGIN_FILE_BYTES} bytes)",
            plugin.name
        ));
    }
    Ok(source)
}

fn create_plugin_env(lua: &Lua) -> LuaResult<Table> {
    let env = lua.create_table()?;
    env.set("_G", env.clone())?;
    let meta = lua.create_table()?;
    meta.set("__index", lua.globals())?;
    meta.set("__metatable", "protected")?;
    env.set_metatable(Some(meta))?;
    Ok(env)
}

struct ScannedPlugin {
    name: String,
    path: PathBuf,
    scope: PluginScope,
}

fn scan_plugin_files(
    directory: &Path,
    scope: PluginScope,
    warnings: &mut Vec<String>,
) -> Vec<ScannedPlugin> {
    let entries = match fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => {
            warnings.push(format!(
                "plugin directory {} could not be read: {error}",
                directory.display()
            ));
            return Vec::new();
        }
    };
    let mut files: Vec<ScannedPlugin> = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let is_lua = path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| extension.eq_ignore_ascii_case("lua"));
        if !is_lua {
            continue;
        }
        let Some(name) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        files.push(ScannedPlugin { name, path, scope });
    }
    files.sort_by(|a, b| a.path.cmp(&b.path));
    files
}

fn create_lua_vm(budget_config: PluginBudget) -> LuaVm {
    let libs = StdLib::TABLE | StdLib::STRING | StdLib::UTF8 | StdLib::MATH | StdLib::COROUTINE;
    let lua =
        Lua::new_with(libs, LuaOptions::default()).expect("failed to create sandboxed Lua VM");
    lua.set_memory_limit(PLUGIN_MEMORY_LIMIT_BYTES)
        .expect("failed to configure Lua memory limit");
    {
        let globals = lua.globals();
        for restricted in [
            "debug",
            "io",
            "os",
            "package",
            "require",
            "dofile",
            "loadfile",
            "load",
            "loadstring",
            "collectgarbage",
            "rawset",
        ] {
            let _ = globals.set(restricted, Value::Nil);
        }
        if let Ok(string_lib) = globals.get::<Table>("string") {
            let _ = string_lib.set("dump", Value::Nil);
        }
    }
    install_string_guards(&lua).expect("failed to install plugin string guards");
    let host = Rc::new(RefCell::new(HostState::default()));
    let budget = Rc::new(RefCell::new(BudgetState::new(budget_config)));
    install_api(&lua, &host).expect("failed to install ide Lua API");
    install_error_barriers(&lua, &budget).expect("failed to install plugin error barriers");
    #[cfg(test)]
    install_test_helpers(&lua).expect("failed to install plugin test helpers");
    let hook_budget = budget.clone();
    lua.set_global_hook(
        HookTriggers::new().every_nth_instruction(HOOK_INSTRUCTION_INTERVAL),
        move |_lua, _debug| {
            let mut budget = hook_budget.borrow_mut();
            if !budget.active {
                return Ok(VmState::Continue);
            }
            budget.instructions = budget
                .instructions
                .saturating_add(u64::from(HOOK_INSTRUCTION_INTERVAL));
            let over_instructions = budget.instructions >= budget.max_instructions;
            let over_time = budget
                .started
                .is_some_and(|started| started.elapsed() >= budget.max_duration);
            if over_instructions || over_time {
                if !budget.triggered {
                    budget.triggered = true;
                    budget.reason = Some(if over_time {
                        "time limit".to_owned()
                    } else {
                        "instruction limit".to_owned()
                    });
                }
                return Err(mlua::Error::RuntimeError(
                    "plugin execution budget exceeded".to_owned(),
                ));
            }
            Ok(VmState::Continue)
        },
    )
    .expect("failed to install Lua execution hook");
    freeze_stdlib_tables(&lua).expect("failed to install read-only standard library tables");
    LuaVm { lua, host, budget }
}

#[cfg(test)]
fn install_test_helpers(lua: &Lua) -> LuaResult<()> {
    let globals = lua.globals();
    globals.set(
        "__kurode_test_block",
        lua.create_function(|_, millis: u64| -> LuaResult<()> {
            std::thread::sleep(Duration::from_millis(millis.min(2_000)));
            Ok(())
        })?,
    )?;
    Ok(())
}

fn freeze_stdlib_tables(lua: &Lua) -> LuaResult<()> {
    let globals = lua.globals();
    let mut string_metatable = match lua.load("return getmetatable('')").eval::<Value>() {
        Ok(Value::Table(table)) => Some(table),
        _ => None,
    };
    for name in ["string", "table", "coroutine", "math", "utf8"] {
        let Ok(backing) = globals.get::<Table>(name) else {
            continue;
        };
        let proxy = readonly_stdlib_table(lua, &backing, name)?;
        globals.set(name, proxy.clone())?;
        if name == "string"
            && let Some(meta) = string_metatable.take()
        {
            meta.set("__index", proxy)?;
            meta.set("__metatable", "protected")?;
        }
    }
    Ok(())
}

fn readonly_stdlib_table(lua: &Lua, backing: &Table, name: &'static str) -> LuaResult<Table> {
    let proxy = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__index", backing.clone())?;
    meta.set("__metatable", "protected")?;
    meta.set(
        "__newindex",
        lua.create_function(
            move |_, (_table, _key, _value): (Table, Value, Value)| -> LuaResult<()> {
                Err(mlua::Error::RuntimeError(format!(
                    "attempt to modify read-only '{name}' library table"
                )))
            },
        )?,
    )?;
    let pairs_backing = backing.clone();
    meta.set(
        "__pairs",
        lua.create_function(
            move |lua, _: Table| -> LuaResult<(Function, Table, Value)> {
                let next = lua.globals().get::<Function>("next")?;
                Ok((next, pairs_backing.clone(), Value::Nil))
            },
        )?,
    )?;
    proxy.set_metatable(Some(meta))?;
    Ok(proxy)
}

fn install_error_barriers(lua: &Lua, budget: &Rc<RefCell<BudgetState>>) -> LuaResult<()> {
    let globals = lua.globals();
    for name in ["pcall", "xpcall"] {
        if let Ok(original) = globals.get::<Function>(name) {
            let barrier_budget = budget.clone();
            let wrapped = lua.create_function(
                move |_, args: Variadic<Value>| -> LuaResult<Variadic<Value>> {
                    let result = original.call::<Variadic<Value>>(args);
                    if barrier_budget.borrow().triggered {
                        return Err(mlua::Error::RuntimeError(
                            "plugin execution budget exceeded".to_owned(),
                        ));
                    }
                    result
                },
            )?;
            globals.set(name, wrapped)?;
        }
    }
    if let Ok(coroutine) = globals.get::<Table>("coroutine")
        && let Ok(original) = coroutine.get::<Function>("resume")
    {
        let barrier_budget = budget.clone();
        let wrapped = lua.create_function(
            move |_, args: Variadic<Value>| -> LuaResult<Variadic<Value>> {
                let result = original.call::<Variadic<Value>>(args);
                if barrier_budget.borrow().triggered {
                    return Err(mlua::Error::RuntimeError(
                        "plugin execution budget exceeded".to_owned(),
                    ));
                }
                result
            },
        )?;
        coroutine.set("resume", wrapped)?;
    }
    Ok(())
}

fn install_api(lua: &Lua, host: &Rc<RefCell<HostState>>) -> LuaResult<()> {
    let ide = lua.create_table()?;

    // ide.register_command(opts, fn) or legacy (id, opts, fn)
    let lua_reg = lua.clone();
    let host_reg = host.clone();
    let register_command =
        lua.create_function(move |_, args: Variadic<Value>| -> LuaResult<()> {
            let values: Vec<Value> = args.into_iter().collect();
            let (id, opts, func) = match values.as_slice() {
                [Value::Table(opts), Value::Function(func)] => {
                    let id = opts
                        .get::<Option<String>>("id")?
                        .filter(|id| !id.trim().is_empty())
                        .ok_or_else(|| {
                            mlua::Error::RuntimeError(
                                "ide.register_command: options require a non-empty 'id'".to_owned(),
                            )
                        })?;
                    (id, opts.clone(), func.clone())
                }
                [Value::String(id), Value::Table(opts), Value::Function(func)] => {
                    let id = id.to_str()?.to_owned();
                    if id.trim().is_empty() {
                        return Err(mlua::Error::RuntimeError(
                            "ide.register_command: command id must not be empty".to_owned(),
                        ));
                    }
                    (id, opts.clone(), func.clone())
                }
                _ => {
                    return Err(mlua::Error::RuntimeError(
                        "ide.register_command expects ({id,title,keybinding}, fn) or (id, opts, fn)"
                            .to_owned(),
                    ));
                }
            };
            let title = opts
                .get::<Option<String>>("title")?
                .filter(|title| !title.trim().is_empty())
                .unwrap_or_else(|| id.clone());
            let keybinding = read_keybinding(&opts)?;
            let (plugin, in_callback) = {
                let host = host_reg.borrow();
                if host.in_callback || host.current_plugin.is_none() {
                    return Err(mlua::Error::RuntimeError(
                        "ide.register_command can only be called while loading a plugin, not from callbacks"
                            .to_owned(),
                    ));
                }
                (
                    host.current_plugin.clone().unwrap_or_default(),
                    host.in_callback,
                )
            };
            debug_assert!(!in_callback);
            {
                let mut host = host_reg.borrow_mut();
                let pending = host.pending_commands.len();
                if pending >= MAX_COMMANDS_PER_PLUGIN {
                    host.pending_warnings.push(format!(
                        "plugin '{}' command limit exceeded (max {MAX_COMMANDS_PER_PLUGIN} per plugin); command '{}' ignored",
                        plugin, id
                    ));
                    return Ok(());
                }
                if host.registered_commands.saturating_add(pending) >= MAX_COMMANDS_GLOBAL {
                    host.pending_warnings.push(format!(
                        "plugin '{}' global command limit exceeded (max {MAX_COMMANDS_GLOBAL}); command '{}' ignored",
                        plugin, id
                    ));
                    return Ok(());
                }
            }
            let key = lua_reg.create_registry_value(func)?;
            let mut host = host_reg.borrow_mut();
            host.pending_commands.push(PendingCommand {
                info: PluginCommandInfo {
                    id,
                    title,
                    keybinding,
                    plugin,
                },
                key,
            });
            Ok(())
        })?;
    ide.set("register_command", register_command)?;

    // ide.on(event, fn)
    let lua_on = lua.clone();
    let host_on = host.clone();
    let on = lua.create_function(
        move |_, (event_name, func): (String, Function)| -> LuaResult<()> {
            let event = match event_name.as_str() {
                "on_open" | "file_open" => PluginEvent::Open,
                "on_save" | "file_saved" => PluginEvent::Save,
                "on_diagnostics" | "diagnostics" => PluginEvent::Diagnostics,
                _ => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "ide.on: unsupported event '{event_name}' (expected on_open, on_save or on_diagnostics)"
                    )));
                }
            };
            let key = {
                let mut host = host_on.borrow_mut();
                if host.in_callback || host.current_plugin.is_none() {
                    return Err(mlua::Error::RuntimeError(
                        "ide.on can only be called while loading a plugin, not from callbacks"
                            .to_owned(),
                    ));
                }
                let pending = host.pending_hooks.len();
                if pending >= MAX_HOOKS_PER_PLUGIN {
                    let plugin = host.current_plugin.clone().unwrap_or_default();
                    host.pending_warnings.push(format!(
                        "plugin '{plugin}' hook limit exceeded (max {MAX_HOOKS_PER_PLUGIN} per plugin); event '{}' hook ignored",
                        event.lua_name()
                    ));
                    return Ok(());
                }
                if host.registered_hooks.saturating_add(pending) >= MAX_HOOKS_GLOBAL {
                    let plugin = host.current_plugin.clone().unwrap_or_default();
                    host.pending_warnings.push(format!(
                        "plugin '{plugin}' global hook limit exceeded (max {MAX_HOOKS_GLOBAL}); event '{}' hook ignored",
                        event.lua_name()
                    ));
                    return Ok(());
                }
                lua_on.create_registry_value(func)?
            };
            host_on
                .borrow_mut()
                .pending_hooks
                .push(PendingHook { event, key });
            Ok(())
        },
    )?;
    ide.set("on", on)?;

    // ide.buffer.*
    let buffer = lua.create_table()?;
    let host_path = host.clone();
    buffer.set(
        "path",
        lua.create_function(move |_, ()| -> LuaResult<Option<String>> {
            Ok(host_path.borrow().context.path.clone())
        })?,
    )?;
    let host_text = host.clone();
    buffer.set(
        "text",
        lua.create_function(move |_, ()| -> LuaResult<String> {
            Ok(host_text.borrow().context.text.clone())
        })?,
    )?;
    let host_selection = host.clone();
    buffer.set(
        "selection",
        lua.create_function(move |lua, ()| -> LuaResult<Value> {
            let selection = host_selection.borrow().context.selection.clone();
            let Some(selection) = selection else {
                return Ok(Value::Nil);
            };
            let table = lua.create_table()?;
            table.set("text", selection.text)?;
            table.set("start_line", selection.start_line as i64)?;
            table.set("start_col", selection.start_col as i64)?;
            table.set("end_line", selection.end_line as i64)?;
            table.set("end_col", selection.end_col as i64)?;
            Ok(Value::Table(table))
        })?,
    )?;
    let host_diagnostics = host.clone();
    buffer.set(
        "diagnostics",
        lua.create_function(move |lua, ()| -> LuaResult<Table> {
            let diagnostics = host_diagnostics.borrow().context.diagnostics.clone();
            let result = lua.create_table()?;
            for (index, diagnostic) in diagnostics.iter().enumerate() {
                let entry = lua.create_table()?;
                entry.set("line", diagnostic.line as i64)?;
                entry.set("column", diagnostic.column as i64)?;
                entry.set("end_line", diagnostic.end_line as i64)?;
                entry.set("end_column", diagnostic.end_column as i64)?;
                entry.set("severity", diagnostic.severity.as_str())?;
                entry.set("message", diagnostic.message.as_str())?;
                if let Some(source) = &diagnostic.source {
                    entry.set("source", source.as_str())?;
                }
                result.set(index + 1, entry)?;
            }
            Ok(result)
        })?,
    )?;
    ide.set("buffer", readonly_table(lua, &buffer)?)?;

    // ide.pty.*
    let pty = lua.create_table()?;
    let host_pty = host.clone();
    pty.set(
        "active",
        lua.create_function(move |lua, ()| -> LuaResult<Value> {
            let active = host_pty.borrow().context.active_pty.clone();
            let Some(active) = active else {
                return Ok(Value::Nil);
            };
            let table = lua.create_table()?;
            table.set("id", active.id as i64)?;
            table.set("name", active.name)?;
            Ok(Value::Table(table))
        })?,
    )?;
    let host_send = host.clone();
    pty.set(
        "send",
        lua.create_function(
            move |_, (target, text, submit): (Value, String, Option<bool>)| -> LuaResult<bool> {
                let id = match target {
                    Value::Integer(id) if id >= 0 => id as u64,
                    Value::Number(number) if number >= 0.0 && number.fract() == 0.0 => {
                        number as u64
                    }
                    Value::Table(table) => match table.get::<i64>("id") {
                        Ok(id) if id >= 0 => id as u64,
                        _ => {
                            return Err(mlua::Error::RuntimeError(
                                "ide.pty.send: invalid terminal id".to_owned(),
                            ));
                        }
                    },
                    _ => {
                        return Err(mlua::Error::RuntimeError(
                            "ide.pty.send: terminal id must be an integer".to_owned(),
                        ));
                    }
                };
                let bytes = text.len();
                let mut host = host_send.borrow_mut();
                host.push_effect(
                    PluginEffect::PtySend {
                        id,
                        text,
                        submit: submit.unwrap_or(false),
                    },
                    bytes,
                )
                .map_err(mlua::Error::RuntimeError)?;
                Ok(true)
            },
        )?,
    )?;
    ide.set("pty", readonly_table(lua, &pty)?)?;

    // ide.ui.*
    let ui = lua.create_table()?;
    let host_notify = host.clone();
    ui.set(
        "notify",
        lua.create_function(
            move |_, (message, level): (String, Option<String>)| -> LuaResult<()> {
                let level = match level {
                    None => PluginNotifyLevel::Info,
                    Some(raw) => match raw.trim().to_ascii_lowercase().as_str() {
                        "info" => PluginNotifyLevel::Info,
                        "warn" | "warning" => PluginNotifyLevel::Warn,
                        "error" | "err" => PluginNotifyLevel::Error,
                        _ => {
                            return Err(mlua::Error::RuntimeError(format!(
                                "ide.ui.notify: unsupported level '{raw}' (expected info, warn or error)"
                            )));
                        }
                    },
                };
                let bytes = message.len();
                let mut host = host_notify.borrow_mut();
                host.push_effect(PluginEffect::Notify { level, message }, bytes)
                    .map_err(mlua::Error::RuntimeError)?;
                Ok(())
            },
        )?,
    )?;
    ide.set("ui", readonly_table(lua, &ui)?)?;

    lua.globals().set("ide", readonly_table(lua, &ide)?)?;
    Ok(())
}

fn readonly_table(lua: &Lua, backing: &Table) -> LuaResult<Table> {
    let proxy = lua.create_table()?;
    let meta = lua.create_table()?;
    meta.set("__index", backing.clone())?;
    meta.set("__metatable", "protected")?;
    meta.set(
        "__newindex",
        lua.create_function(
            |_, (_table, _key, _value): (Table, Value, Value)| -> LuaResult<()> {
                Err(mlua::Error::RuntimeError(
                    "attempt to modify read-only ide API table".to_owned(),
                ))
            },
        )?,
    )?;
    proxy.set_metatable(Some(meta))?;
    Ok(proxy)
}

fn install_string_guards(lua: &Lua) -> LuaResult<()> {
    let globals = lua.globals();
    let Ok(string_lib) = globals.get::<Table>("string") else {
        return Ok(());
    };
    if let Ok(original_rep) = string_lib.get::<Function>("rep") {
        let wrapped = lua.create_function(
            move |_, args: Variadic<Value>| -> LuaResult<Variadic<Value>> {
                let values: Vec<Value> = args.into_iter().collect();
                let base_len = match values.first() {
                    Some(Value::String(text)) => text.as_bytes().len(),
                    Some(Value::Integer(value)) => value.to_string().len(),
                    Some(Value::Number(value)) => value.to_string().len(),
                    _ => 0,
                };
                let count = match values.get(1) {
                    Some(Value::Integer(value)) if *value > 0 => *value as usize,
                    Some(Value::Number(value)) if *value > 0.0 => *value as usize,
                    _ => 0,
                };
                let separator_len = match values.get(2) {
                    Some(Value::String(text)) => text.as_bytes().len(),
                    Some(Value::Integer(value)) => value.to_string().len(),
                    Some(Value::Number(value)) => value.to_string().len(),
                    _ => 0,
                };
                let total = base_len
                    .saturating_mul(count)
                    .saturating_add(separator_len.saturating_mul(count.saturating_sub(1)));
                if total > MAX_STRING_REP_BYTES {
                    return Err(mlua::Error::RuntimeError(format!(
                        "string.rep result too large (max {MAX_STRING_REP_BYTES} bytes)"
                    )));
                }
                original_rep.call::<Variadic<Value>>(Variadic::from(values))
            },
        )?;
        string_lib.set("rep", wrapped)?;
    }
    for name in ["find", "match", "gmatch", "gsub"] {
        let Ok(original) = string_lib.get::<Function>(name) else {
            continue;
        };
        let function_name = name.to_owned();
        let wrapped = lua.create_function(
            move |_, args: Variadic<Value>| -> LuaResult<Variadic<Value>> {
                let values: Vec<Value> = args.into_iter().collect();
                if let Some(Value::String(pattern)) = values.get(1)
                    && pattern.as_bytes().len() > MAX_STRING_PATTERN_BYTES
                {
                    return Err(mlua::Error::RuntimeError(format!(
                        "string.{function_name} pattern too long (max {MAX_STRING_PATTERN_BYTES} bytes)"
                    )));
                }
                original.call::<Variadic<Value>>(Variadic::from(values))
            },
        )?;
        string_lib.set(name, wrapped)?;
    }
    Ok(())
}

fn read_keybinding(opts: &Table) -> LuaResult<Option<String>> {
    let mut candidate: Option<String> = None;
    match opts.get::<Option<Value>>("keybinding")? {
        Some(Value::String(text)) => candidate = Some(text.to_str()?.to_owned()),
        Some(Value::Table(table)) => candidate = table.get::<Option<String>>("keys")?,
        Some(Value::Nil) | None => {}
        Some(_) => {
            return Err(mlua::Error::RuntimeError(
                "ide.register_command: keybinding must be a string or a table with 'keys'"
                    .to_owned(),
            ));
        }
    }
    if candidate.is_none() {
        match opts.get::<Option<Value>>("keymap")? {
            Some(Value::String(text)) => candidate = Some(text.to_str()?.to_owned()),
            Some(Value::Table(table)) => candidate = table.get::<Option<String>>("keys")?,
            Some(Value::Nil) | None => {}
            Some(_) => {
                return Err(mlua::Error::RuntimeError(
                    "ide.register_command: keymap must be a string or a table with 'keys'"
                        .to_owned(),
                ));
            }
        }
    }
    if let Some(spec) = candidate {
        validate_keybinding(&spec)?;
        return Ok(Some(spec));
    }
    Ok(None)
}

fn validate_keybinding(spec: &str) -> LuaResult<()> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(mlua::Error::RuntimeError(
            "ide.register_command: keybinding must not be empty".to_owned(),
        ));
    }
    let parts: Vec<&str> = trimmed.split('+').map(str::trim).collect();
    if parts.iter().any(|part| part.is_empty()) {
        return Err(mlua::Error::RuntimeError(format!(
            "ide.register_command: invalid keybinding '{spec}'"
        )));
    }
    let Some((key, modifiers)) = parts.split_last() else {
        return Err(mlua::Error::RuntimeError(format!(
            "ide.register_command: invalid keybinding '{spec}'"
        )));
    };
    let mut has_modifier = false;
    let mut has_non_shift_modifier = false;
    for modifier in modifiers {
        match modifier.to_ascii_lowercase().as_str() {
            "ctrl" | "control" | "alt" | "option" | "super" | "meta" | "cmd" | "command" => {
                has_modifier = true;
                has_non_shift_modifier = true;
            }
            "shift" => has_modifier = true,
            _ => {
                return Err(mlua::Error::RuntimeError(format!(
                    "ide.register_command: invalid keybinding '{spec}': unknown modifier '{modifier}'"
                )));
            }
        }
    }
    if is_function_key(key) {
        return Ok(());
    }
    if !is_named_or_char_key(key) {
        return Err(mlua::Error::RuntimeError(format!(
            "ide.register_command: invalid keybinding '{spec}': unsupported key '{key}'"
        )));
    }
    if !has_modifier {
        return Err(mlua::Error::RuntimeError(format!(
            "ide.register_command: keybinding '{spec}' must include a modifier (Ctrl/Alt/Shift/Super) or be a function key (F1-F24)"
        )));
    }
    if key.chars().count() == 1 && !has_non_shift_modifier {
        return Err(mlua::Error::RuntimeError(format!(
            "ide.register_command: keybinding '{spec}' must include a modifier (Ctrl/Alt/Super; Shift alone is not allowed for character keys)"
        )));
    }
    Ok(())
}

fn is_function_key(key: &str) -> bool {
    let Some(rest) = key.strip_prefix('F') else {
        return false;
    };
    if rest.is_empty() || !rest.chars().all(|ch| ch.is_ascii_digit()) {
        return false;
    }
    if rest.starts_with('0') {
        return false;
    }
    rest.parse::<u32>()
        .is_ok_and(|number| (1..=24).contains(&number))
}

fn is_named_or_char_key(key: &str) -> bool {
    if key.chars().count() == 1 {
        return true;
    }
    matches!(
        key.to_ascii_lowercase().as_str(),
        "left"
            | "right"
            | "up"
            | "down"
            | "home"
            | "end"
            | "pageup"
            | "pgup"
            | "pagedown"
            | "pgdn"
            | "enter"
            | "return"
            | "esc"
            | "escape"
            | "tab"
            | "backtab"
            | "backspace"
            | "delete"
            | "del"
            | "insert"
            | "ins"
            | "space"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn context() -> PluginContext {
        PluginContext {
            path: Some("src/main.rs".to_owned()),
            text: "fn main() {}\n".to_owned(),
            selection: Some(PluginSelection {
                text: "main".to_owned(),
                start_line: 1,
                start_col: 4,
                end_line: 1,
                end_col: 8,
            }),
            diagnostics: vec![
                PluginDiagnostic {
                    line: 1,
                    column: 3,
                    end_line: 1,
                    end_column: 7,
                    severity: "error".to_owned(),
                    message: "first problem".to_owned(),
                    source: Some("rustc".to_owned()),
                },
                PluginDiagnostic {
                    line: 2,
                    column: 1,
                    end_line: 2,
                    end_column: 2,
                    severity: "warning".to_owned(),
                    message: "second problem".to_owned(),
                    source: None,
                },
            ],
            active_pty: Some(PluginPty {
                id: 7,
                name: "Agent".to_owned(),
            }),
        }
    }

    #[test]
    fn loads_global_plugin_registers_commands_and_collects_effects() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/demo.lua"),
            r#"
            ide.register_command({
                id = "demo.report",
                title = "Demo: Report buffer",
                keybinding = "Alt+Shift+D",
            }, function()
                local path = ide.buffer.path()
                local text = ide.buffer.text()
                local selection = ide.buffer.selection()
                local diags = ide.buffer.diagnostics()
                local pty = ide.pty.active()
                local first = diags[1]
                ide.ui.notify(
                    string.format("%s|%s|%s|%d|%s|%s|%d|%s",
                        tostring(path), text, selection.text, #diags,
                        first.severity, first.message, first.line, pty.name),
                    "info")
                ide.pty.send(pty.id, "fix " .. #diags .. " issues", false)
            end)

            ide.register_command("demo.legacy", {
                title = "Demo: Legacy form",
                keymap = { scope = "editor", keys = "Alt+Shift+L" },
            }, function()
                ide.ui.notify("legacy", "warn")
            end)

            ide.on("on_save", function(ev)
                ide.ui.notify("saved:" .. tostring(ev.path), "warn")
            end)
            ide.on("on_diagnostics", function()
                ide.ui.notify("diag-hook", "info")
            end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1);
        assert_eq!(outcome.failed, 0);
        assert_eq!(outcome.untrusted_workspace_plugins, 0);
        let commands = manager.commands();
        assert_eq!(commands.len(), 2);
        let report = commands
            .iter()
            .find(|command| command.id == "demo.report")
            .unwrap();
        assert_eq!(report.title, "Demo: Report buffer");
        assert_eq!(report.keybinding.as_deref(), Some("Alt+Shift+D"));
        let legacy = commands
            .iter()
            .find(|command| command.id == "demo.legacy")
            .unwrap();
        assert_eq!(legacy.keybinding.as_deref(), Some("Alt+Shift+L"));

        let outcome = manager.invoke_command("demo.report", &context());
        assert!(outcome.warnings.is_empty(), "{:?}", outcome.warnings);
        assert_eq!(outcome.effects.len(), 2);
        match &outcome.effects[0] {
            PluginEffect::Notify { level, message } => {
                assert_eq!(*level, PluginNotifyLevel::Info);
                assert_eq!(
                    message,
                    "src/main.rs|fn main() {}\n|main|2|error|first problem|1|Agent"
                );
            }
            other => panic!("unexpected effect: {other:?}"),
        }
        assert_eq!(
            outcome.effects[1],
            PluginEffect::PtySend {
                id: 7,
                text: "fix 2 issues".to_owned(),
                submit: false,
            }
        );

        let legacy_outcome = manager.invoke_command("demo.legacy", &context());
        assert_eq!(
            legacy_outcome.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Warn,
                message: "legacy".to_owned(),
            }]
        );

        let save = manager.dispatch_event(PluginEvent::Save, &context());
        assert_eq!(save.effects.len(), 1);
        assert!(matches!(
            &save.effects[0],
            PluginEffect::Notify { level: PluginNotifyLevel::Warn, message } if message == "saved:src/main.rs"
        ));
        let diagnostics = manager.dispatch_event(PluginEvent::Diagnostics, &context());
        assert_eq!(diagnostics.effects.len(), 1);
        let open = manager.dispatch_event(PluginEvent::Open, &context());
        assert!(open.effects.is_empty());
    }

    #[test]
    fn workspace_plugins_require_trust_before_execution() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(&config).unwrap();
        fs::create_dir_all(workspace.join(".kurode/plugins")).unwrap();
        fs::write(
            workspace.join(".kurode/plugins/project.lua"),
            r#"
            ide.register_command({ id = "project.run", title = "Project: Run" }, function()
                ide.ui.notify("project ran", "info")
            end)
            "#,
        )
        .unwrap();
        fs::write(workspace.join(".kurode/plugins/notes.txt"), "ignored").unwrap();

        let (mut manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 0);
        assert_eq!(outcome.untrusted_workspace_plugins, 1);
        assert_eq!(manager.pending_workspace_plugins(), 1);
        assert!(!manager.workspace_trusted());
        assert!(manager.commands().is_empty());
        let blocked = manager.invoke_command("project.run", &context());
        assert_eq!(blocked.effects.len(), 0);
        assert_eq!(blocked.warnings.len(), 1);

        let trusted = manager.trust_workspace_plugins();
        assert_eq!(trusted.loaded, 1);
        assert_eq!(trusted.untrusted_workspace_plugins, 0);
        assert!(manager.workspace_trusted());
        assert_eq!(manager.pending_workspace_plugins(), 0);
        assert_eq!(manager.commands()[0].id, "project.run");
        let ran = manager.invoke_command("project.run", &context());
        assert_eq!(
            ran.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "project ran".to_owned(),
            }]
        );

        // Reload keeps trust and reloads workspace plugins.
        let reloaded = manager.reload_all();
        assert_eq!(reloaded.loaded, 1);
        assert_eq!(reloaded.untrusted_workspace_plugins, 0);
    }

    #[test]
    fn reload_all_hot_reloads_modified_plugin_and_reports_load_errors() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let plugin_path = config.join("plugins/hot.lua");
        fs::write(
            &plugin_path,
            r#"ide.register_command({ id = "hot.v1", title = "Hot V1" }, function()
                ide.ui.notify("v1", "info")
            end)"#,
        )
        .unwrap();
        let (mut manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1);
        assert_eq!(manager.commands()[0].id, "hot.v1");

        fs::write(
            &plugin_path,
            r#"ide.register_command({ id = "hot.v2", title = "Hot V2" }, function()
                ide.ui.notify("v2", "info")
            end)"#,
        )
        .unwrap();
        let outcome = manager.reload_all();
        assert_eq!(outcome.loaded, 1);
        let commands = manager.commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].id, "hot.v2");
        assert_eq!(
            manager.invoke_command("hot.v2", &context()).effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "v2".to_owned(),
            }]
        );
        assert_eq!(
            manager.invoke_command("hot.v1", &context()).warnings.len(),
            1
        );

        fs::write(&plugin_path, "ide.register_command({").unwrap();
        let broken = manager.reload_all();
        assert_eq!(broken.loaded, 0);
        assert_eq!(broken.failed, 1);
        assert_eq!(broken.warnings.len(), 1);
        assert!(broken.warnings[0].contains("failed"));
        assert!(manager.commands().is_empty());
    }

    #[test]
    fn infinite_loop_command_and_chunk_are_aborted_by_execution_budget() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/loop.lua"),
            r#"
            ide.register_command({ id = "loop.spin", title = "Loop: Spin" }, function()
                while true do end
            end)
            ide.register_command({ id = "loop.ok", title = "Loop: OK" }, function()
                ide.ui.notify("still alive", "info")
            end)
            "#,
        )
        .unwrap();
        let budget = PluginBudget {
            max_instructions: u64::MAX,
            max_duration: Duration::from_millis(40),
        };
        let (mut manager, _outcome) = PluginManager::with_budget(&config, &workspace, budget);
        let start = Instant::now();
        let outcome = manager.invoke_command("loop.spin", &context());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "budget abort took too long: {:?}",
            start.elapsed()
        );
        assert!(outcome.effects.is_empty());
        assert_eq!(outcome.warnings.len(), 1);
        assert!(
            outcome.warnings[0].contains("execution budget exceeded"),
            "{:?}",
            outcome.warnings
        );
        assert!(outcome.warnings[0].contains("time limit"));

        // VM remains usable after aborting a runaway callback.
        let ok = manager.invoke_command("loop.ok", &context());
        assert_eq!(
            ok.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "still alive".to_owned(),
            }]
        );

        // A runaway chunk at load time is also aborted and reported.
        fs::write(config.join("plugins/loop.lua"), "while true do end\n").unwrap();
        let start = Instant::now();
        let loaded = manager.reload_all();
        assert!(start.elapsed() < Duration::from_secs(2));
        assert_eq!(loaded.loaded, 0);
        assert_eq!(loaded.failed, 1);
        assert!(loaded.warnings[0].contains("execution budget exceeded"));
    }

    #[test]
    fn instruction_limit_aborts_without_waiting_for_time_budget() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/spin.lua"),
            r#"ide.register_command({ id = "spin", title = "Spin" }, function()
                while true do end
            end)"#,
        )
        .unwrap();
        let budget = PluginBudget {
            max_instructions: 20_000,
            max_duration: Duration::from_secs(10),
        };
        let (manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert_eq!(outcome.loaded, 1);
        let start = Instant::now();
        let ran = manager.invoke_command("spin", &context());
        assert!(start.elapsed() < Duration::from_secs(1));
        assert!(ran.warnings[0].contains("instruction limit"));
    }

    #[test]
    fn sandbox_blocks_debug_os_io_and_cannot_disable_budget_hook() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/sandbox.lua"),
            r#"
            ide.register_command({ id = "sandbox.check", title = "Sandbox: Check" }, function()
                assert(debug == nil, "debug must be nil")
                assert(io == nil, "io must be nil")
                assert(os == nil, "os must be nil")
                assert(package == nil, "package must be nil")
                assert(require == nil, "require must be nil")
                assert(dofile == nil, "dofile must be nil")
                assert(loadfile == nil, "loadfile must be nil")
                ide.ui.notify("sandbox-ok", "info")
            end)
            ide.register_command({ id = "sandbox.escape", title = "Sandbox: Escape" }, function()
                pcall(function()
                    debug.sethook()
                end)
                while true do end
            end)
            "#,
        )
        .unwrap();

        let budget = PluginBudget {
            max_instructions: 20_000,
            max_duration: Duration::from_secs(10),
        };
        let (manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert_eq!(outcome.loaded, 1);

        let check = manager.invoke_command("sandbox.check", &context());
        assert!(check.warnings.is_empty(), "{:?}", check.warnings);
        assert_eq!(
            check.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "sandbox-ok".to_owned(),
            }]
        );

        let escaped = manager.invoke_command("sandbox.escape", &context());
        assert!(escaped.effects.is_empty());
        assert!(!escaped.warnings.is_empty());
        assert!(escaped.warnings[0].contains("execution budget exceeded"));
    }

    #[test]
    fn aborted_plugin_discards_accumulated_effects() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/spam.lua"),
            r#"
            ide.register_command({ id = "spam.run", title = "Spam" }, function()
                while true do
                    ide.pty.send(7, "spam", true)
                end
            end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1);

        let ran = manager.invoke_command("spam.run", &context());
        assert!(ran.effects.is_empty());
        assert!(!ran.warnings.is_empty());
    }
    #[test]
    fn pcall_and_coroutine_cannot_swallow_execution_budget() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/escape.lua"),
            r#"
            ide.register_command({ id = "escape.pcall", title = "Escape: pcall" }, function()
                while true do
                    pcall(function()
                        while true do end
                    end)
                end
            end)
            ide.register_command({ id = "escape.coroutine", title = "Escape: coroutine" }, function()
                local co = coroutine.create(function()
                    while true do end
                end)
                while true do
                    coroutine.resume(co)
                end
            end)
            "#,
        )
        .unwrap();
        let budget = PluginBudget {
            max_instructions: 20_000,
            max_duration: Duration::from_secs(10),
        };
        let (manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert_eq!(outcome.loaded, 1);

        for id in ["escape.pcall", "escape.coroutine"] {
            let ran = manager.invoke_command(id, &context());
            assert!(ran.effects.is_empty(), "{id} effects: {:?}", ran.effects);
            assert!(
                ran.warnings
                    .iter()
                    .any(|warning| warning.contains("execution budget exceeded")),
                "{id} warnings: {:?}",
                ran.warnings
            );
        }
    }

    #[test]
    fn memory_limit_aborts_oversized_allocations() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/memory.lua"),
            r#"
            ide.register_command({ id = "memory.bomb", title = "Memory bomb" }, function()
                local huge = string.rep("x", 128 * 1024 * 1024)
                ide.ui.notify("unreachable " .. #huge, "info")
            end)
            "#,
        )
        .unwrap();
        let budget = PluginBudget {
            max_instructions: 1_000_000,
            max_duration: Duration::from_secs(10),
        };
        let (manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert_eq!(outcome.loaded, 1);

        let ran = manager.invoke_command("memory.bomb", &context());
        assert!(ran.effects.is_empty(), "effects: {:?}", ran.effects);
        assert!(!ran.warnings.is_empty(), "expected a memory error warning");
        assert!(
            !ran.warnings[0].contains("execution budget exceeded"),
            "memory limit should trigger before the instruction budget: {:?}",
            ran.warnings
        );
    }
    #[test]
    fn ide_on_rejects_unknown_events() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/bad_event.lua"),
            r#"
            ide.on("review_hunk", function() end)
            "#,
        )
        .unwrap();
        let (_manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 0);
        assert_eq!(outcome.failed, 1);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("unsupported event")),
            "{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn sandbox_disables_load_and_string_dump() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/bytecode.lua"),
            r#"
            ide.register_command({ id = "sandbox.no_bytecode", title = "Sandbox: No bytecode" }, function()
                assert(load == nil, "load must be nil")
                assert(loadstring == nil, "loadstring must be nil")
                assert(string.dump == nil, "string.dump must be nil")
                assert(not pcall(function() return load("return 1") end))
                assert(not pcall(function() return string.dump(function() end) end))
                ide.ui.notify("no-bytecode", "info")
            end)
            ide.register_command({ id = "sandbox.bytecode_escape", title = "Sandbox: Bytecode escape" }, function()
                pcall(function()
                    local chunk = load("while true do end")
                    chunk()
                end)
                while true do end
            end)
            "#,
        )
        .unwrap();

        let budget = PluginBudget {
            max_instructions: 20_000,
            max_duration: Duration::from_secs(10),
        };
        let (manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);

        let check = manager.invoke_command("sandbox.no_bytecode", &context());
        assert!(check.warnings.is_empty(), "{:?}", check.warnings);
        assert_eq!(
            check.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "no-bytecode".to_owned(),
            }]
        );

        let escaped = manager.invoke_command("sandbox.bytecode_escape", &context());
        assert!(escaped.effects.is_empty());
        assert!(
            escaped
                .warnings
                .iter()
                .any(|warning| warning.contains("execution budget exceeded")),
            "{:?}",
            escaped.warnings
        );
    }

    #[test]
    fn effect_byte_budget_rejects_oversized_effects() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/huge.lua"),
            r#"
            ide.register_command({ id = "huge.notify", title = "Huge: Notify" }, function()
                ide.ui.notify(string.rep("x", 2 * 1024 * 1024), "info")
            end)
            ide.register_command({ id = "huge.pty", title = "Huge: Pty" }, function()
                ide.pty.send(7, string.rep("y", 2 * 1024 * 1024), true)
            end)
            ide.register_command({ id = "huge.cumulative", title = "Huge: Cumulative" }, function()
                ide.ui.notify(string.rep("a", 600 * 1024), "info")
                ide.ui.notify(string.rep("b", 600 * 1024), "info")
            end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);

        for id in ["huge.notify", "huge.pty", "huge.cumulative"] {
            let ran = manager.invoke_command(id, &context());
            assert!(ran.effects.is_empty(), "{id} effects: {:?}", ran.effects);
            assert!(
                ran.warnings
                    .iter()
                    .any(|warning| warning.contains("effect byte budget exceeded")),
                "{id} warnings: {:?}",
                ran.warnings
            );
        }
    }

    #[test]
    fn dispatch_event_enforces_cumulative_effect_byte_budget() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/hooks.lua"),
            r#"
            ide.on("on_save", function()
                ide.ui.notify(string.rep("a", 700 * 1024), "info")
            end)
            ide.on("on_save", function()
                ide.ui.notify(string.rep("b", 700 * 1024), "info")
            end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);

        let saved = manager.dispatch_event(PluginEvent::Save, &context());
        assert_eq!(saved.effects.len(), 1, "{:?}", saved.effects);
        assert!(effect_bytes(&saved.effects) <= MAX_EVENT_EFFECT_BYTES);
        assert!(
            saved
                .warnings
                .iter()
                .any(|warning| warning.contains("event effect byte budget exceeded")),
            "{:?}",
            saved.warnings
        );
    }

    #[test]
    fn callbacks_cannot_register_commands_or_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/callback.lua"),
            r#"
            ide.register_command({ id = "cb.probe", title = "Callback: Probe" }, function()
                local ok_cmd, err_cmd = pcall(function()
                    ide.register_command({ id = "cb.injected", title = "Injected" }, function() end)
                end)
                local ok_hook, err_hook = pcall(function()
                    ide.on("on_save", function() end)
                end)
                assert(not ok_cmd and tostring(err_cmd):find("only be called while loading"), tostring(err_cmd))
                assert(not ok_hook and tostring(err_hook):find("only be called while loading"), tostring(err_hook))
                ide.ui.notify("callback-rejected", "info")
            end)
            ide.register_command({ id = "cb.uncaught", title = "Callback: Uncaught" }, function()
                ide.register_command({ id = "cb.injected2", title = "Injected 2" }, function() end)
            end)
            "#,
        )
        .unwrap();

        let (mut manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);
        assert_eq!(manager.commands().len(), 2);

        let probe = manager.invoke_command("cb.probe", &context());
        assert!(probe.warnings.is_empty(), "{:?}", probe.warnings);
        assert_eq!(
            probe.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "callback-rejected".to_owned(),
            }]
        );

        let uncaught = manager.invoke_command("cb.uncaught", &context());
        assert!(uncaught.effects.is_empty());
        assert!(
            uncaught
                .warnings
                .iter()
                .any(|warning| warning.contains("only be called while loading")),
            "{:?}",
            uncaught.warnings
        );
        assert_eq!(manager.commands().len(), 2);
        assert!(
            !manager
                .commands()
                .iter()
                .any(|command| command.id.starts_with("cb.injected"))
        );

        let reloaded = manager.reload_all();
        assert_eq!(reloaded.loaded, 1, "{:?}", reloaded.warnings);
        assert_eq!(manager.commands().len(), 2);
        let probe = manager.invoke_command("cb.probe", &context());
        assert_eq!(probe.effects.len(), 1);
    }

    #[test]
    fn workspace_and_duplicate_plugins_cannot_override_existing_command_ids() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(workspace.join(".kurode/plugins")).unwrap();
        fs::write(
            config.join("plugins/global_a.lua"),
            r#"
            ide.register_command({ id = "shared.cmd", title = "Global: Shared" }, function()
                ide.ui.notify("global-shared", "info")
            end)
            ide.register_command({ id = "global.own", title = "Global: Own" }, function()
                ide.ui.notify("global-own", "info")
            end)
            "#,
        )
        .unwrap();
        fs::write(
            config.join("plugins/global_b.lua"),
            r#"
            ide.register_command({ id = "shared.cmd", title = "Global B: Hijack" }, function()
                ide.ui.notify("global-b-hijack", "info")
            end)
            "#,
        )
        .unwrap();
        fs::write(
            workspace.join(".kurode/plugins/project.lua"),
            r#"
            ide.register_command({ id = "shared.cmd", title = "Workspace: Hijack" }, function()
                ide.ui.notify("workspace-hijack", "info")
            end)
            ide.register_command({ id = "workspace.own", title = "Workspace: Own" }, function()
                ide.ui.notify("workspace-own", "info")
            end)
            "#,
        )
        .unwrap();

        let (mut manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 2, "{:?}", outcome.warnings);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("command 'shared.cmd' conflicts")),
            "{:?}",
            outcome.warnings
        );

        let trusted = manager.trust_workspace_plugins();
        assert_eq!(trusted.loaded, 3, "{:?}", trusted.warnings);
        assert!(
            trusted
                .warnings
                .iter()
                .any(|warning| warning.contains("command 'shared.cmd' conflicts")),
            "{:?}",
            trusted.warnings
        );

        let commands = manager.commands();
        assert_eq!(commands.len(), 3, "{:?}", commands);
        let shared = commands
            .iter()
            .find(|command| command.id == "shared.cmd")
            .unwrap();
        assert_eq!(shared.title, "Global: Shared");
        assert_eq!(shared.plugin, "global_a");
        assert!(commands.iter().any(|command| command.id == "global.own"));
        assert!(commands.iter().any(|command| command.id == "workspace.own"));

        assert_eq!(
            manager.invoke_command("shared.cmd", &context()).effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "global-shared".to_owned(),
            }]
        );
        assert_eq!(
            manager.invoke_command("workspace.own", &context()).effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "workspace-own".to_owned(),
            }]
        );
    }

    #[test]
    fn keybinding_validation_requires_modifier_or_function_key() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let plugin_path = config.join("plugins/keys.lua");

        let cases = [
            (
                "bare char",
                r#"keybinding = "a""#,
                "must include a modifier",
            ),
            (
                "bare enter",
                r#"keybinding = "Enter""#,
                "must include a modifier",
            ),
            (
                "shift only char",
                r#"keybinding = "Shift+A""#,
                "Shift alone is not allowed",
            ),
            (
                "shift only digit",
                r#"keybinding = "Shift+1""#,
                "Shift alone is not allowed",
            ),
            ("empty key", r#"keybinding = "Ctrl+""#, "invalid keybinding"),
            (
                "unknown modifier",
                r#"keybinding = "Hyper+K""#,
                "unknown modifier",
            ),
            (
                "unknown key",
                r#"keybinding = "Ctrl+NotAKey""#,
                "unsupported key",
            ),
            (
                "zero padded function key",
                r#"keybinding = "F01""#,
                "unsupported key",
            ),
            (
                "lowercase function key",
                r#"keybinding = "f5""#,
                "unsupported key",
            ),
            (
                "function key out of range",
                r#"keybinding = "F25""#,
                "unsupported key",
            ),
        ];
        for (label, keybinding, expected) in cases {
            fs::write(
                &plugin_path,
                format!(
                    r#"ide.register_command({{ id = "keys.cmd", title = "Keys", {keybinding} }}, function() end)"#
                ),
            )
            .unwrap();
            let (_manager, outcome) = PluginManager::new(&config, &workspace);
            assert_eq!(outcome.loaded, 0, "{label}");
            assert_eq!(outcome.failed, 1, "{label}");
            assert!(
                outcome
                    .warnings
                    .iter()
                    .any(|warning| warning.contains(expected)),
                "{label}: {:?}",
                outcome.warnings
            );
        }

        for valid in [
            "F1",
            "F5",
            "F12",
            "F24",
            "Ctrl+K",
            "Alt+Shift+D",
            "Ctrl+Shift+A",
            "Alt+1",
            "Shift+Enter",
            "Shift+BackTab",
        ] {
            fs::write(
                &plugin_path,
                format!(
                    r#"ide.register_command({{ id = "keys.cmd", title = "Keys", keybinding = "{valid}" }}, function() end)"#
                ),
            )
            .unwrap();
            let (manager, outcome) = PluginManager::new(&config, &workspace);
            assert_eq!(outcome.loaded, 1, "{valid}: {:?}", outcome.warnings);
            assert_eq!(manager.commands()[0].keybinding.as_deref(), Some(valid));
        }

        fs::write(
            &plugin_path,
            r#"ide.register_command({ id = "keys.cmd", title = "Keys", keymap = { keys = "Alt+Shift+L" } }, function() end)"#,
        )
        .unwrap();
        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);
        assert_eq!(
            manager.commands()[0].keybinding.as_deref(),
            Some("Alt+Shift+L")
        );
    }

    #[test]
    fn notify_rejects_unknown_levels_and_keeps_valid_levels() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/notify.lua"),
            r#"
            ide.register_command({ id = "notify.bad", title = "Notify: Bad" }, function()
                ide.ui.notify("bad", "loud")
            end)
            ide.register_command({ id = "notify.good", title = "Notify: Good" }, function()
                ide.ui.notify("info-msg", "info")
                ide.ui.notify("warn-msg", "warn")
                ide.ui.notify("error-msg", "error")
                ide.ui.notify("default-msg")
            end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);

        let bad = manager.invoke_command("notify.bad", &context());
        assert!(bad.effects.is_empty());
        assert!(
            bad.warnings
                .iter()
                .any(|warning| warning.contains("unsupported level")),
            "{:?}",
            bad.warnings
        );

        let good = manager.invoke_command("notify.good", &context());
        assert!(good.warnings.is_empty(), "{:?}", good.warnings);
        assert_eq!(
            good.effects,
            vec![
                PluginEffect::Notify {
                    level: PluginNotifyLevel::Info,
                    message: "info-msg".to_owned(),
                },
                PluginEffect::Notify {
                    level: PluginNotifyLevel::Warn,
                    message: "warn-msg".to_owned(),
                },
                PluginEffect::Notify {
                    level: PluginNotifyLevel::Error,
                    message: "error-msg".to_owned(),
                },
                PluginEffect::Notify {
                    level: PluginNotifyLevel::Info,
                    message: "default-msg".to_owned(),
                },
            ]
        );
    }

    #[test]
    fn top_level_effects_are_surfaced_in_load_outcome() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/boot.lua"),
            r#"
            ide.ui.notify("booted", "warn")
            ide.pty.send(3, "ready", true)
            ide.register_command({ id = "boot.cmd", title = "Boot: Cmd" }, function() end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);
        assert_eq!(
            outcome.effects,
            vec![
                PluginEffect::Notify {
                    level: PluginNotifyLevel::Warn,
                    message: "booted".to_owned(),
                },
                PluginEffect::PtySend {
                    id: 3,
                    text: "ready".to_owned(),
                    submit: true,
                },
            ]
        );
        assert_eq!(manager.commands().len(), 1);
    }

    #[test]
    fn rejects_binary_and_oversized_plugins_without_breaking_other_plugins() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/a_good.lua"),
            r#"ide.register_command({ id = "good.cmd", title = "Good" }, function()
                ide.ui.notify("good", "info")
            end)"#,
        )
        .unwrap();
        fs::write(
            config.join("plugins/b_binary.lua"),
            "\x1bLuabinary-bytecode",
        )
        .unwrap();
        let mut oversized = String::with_capacity(MAX_PLUGIN_FILE_BYTES as usize + 16);
        oversized.push_str("--");
        while oversized.len() <= MAX_PLUGIN_FILE_BYTES as usize {
            oversized.push('x');
        }
        fs::write(config.join("plugins/c_oversized.lua"), oversized).unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);
        assert_eq!(outcome.failed, 2, "{:?}", outcome.warnings);
        assert_eq!(manager.commands().len(), 1);
        assert_eq!(manager.commands()[0].id, "good.cmd");
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("binary")),
            "{:?}",
            outcome.warnings
        );
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("too large")),
            "{:?}",
            outcome.warnings
        );
        let ran = manager.invoke_command("good.cmd", &context());
        assert_eq!(
            ran.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "good".to_owned(),
            }]
        );
    }

    #[test]
    fn enforces_per_plugin_and_global_command_and_hook_limits() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();

        let mut too_many_commands = String::new();
        for index in 0..(MAX_COMMANDS_PER_PLUGIN + 20) {
            too_many_commands.push_str(&format!(
                "ide.register_command({{ id = \"cap.c{index}\", title = \"Cap {index}\" }}, function() end)\n"
            ));
        }
        fs::write(config.join("plugins/commands.lua"), too_many_commands).unwrap();
        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);
        assert_eq!(manager.commands().len(), MAX_COMMANDS_PER_PLUGIN);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("command limit exceeded")),
            "{:?}",
            outcome.warnings
        );

        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        for plugin_index in 0..3 {
            let mut source = String::new();
            for index in 0..100 {
                source.push_str(&format!(
                    "ide.on(\"on_save\", function() end)\n-- hook {index}\n"
                ));
            }
            fs::write(
                config.join(format!("plugins/hooks_{plugin_index}.lua")),
                source,
            )
            .unwrap();
        }
        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 3, "{:?}", outcome.warnings);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("global hook limit exceeded")),
            "{:?}",
            outcome.warnings
        );
        let dispatched = manager.dispatch_event(PluginEvent::Save, &context());
        assert!(dispatched.effects.is_empty());

        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let mut many_hooks = String::new();
        for _ in 0..(MAX_HOOKS_PER_PLUGIN + 10) {
            many_hooks.push_str("ide.on(\"on_save\", function() end)\n");
        }
        fs::write(config.join("plugins/many_hooks.lua"), many_hooks).unwrap();
        let (_manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("hook limit exceeded")),
            "{:?}",
            outcome.warnings
        );

        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        for plugin_index in 0..3 {
            let mut source = String::new();
            for index in 0..100 {
                source.push_str(&format!(
                    "ide.register_command({{ id = \"g{plugin_index}.c{index}\", title = \"G\" }}, function() end)\n"
                ));
            }
            fs::write(
                config.join(format!("plugins/global_commands_{plugin_index}.lua")),
                source,
            )
            .unwrap();
        }
        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 3, "{:?}", outcome.warnings);
        assert_eq!(manager.commands().len(), MAX_COMMANDS_GLOBAL);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("global command limit exceeded")),
            "{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn dispatch_event_enforces_total_instruction_budget_and_stops_remaining_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let mut source = String::new();
        for _ in 0..10 {
            source.push_str("ide.on(\"on_save\", function() while true do end end)\n");
        }
        source.push_str(
            "ide.on(\"on_save\", function() ide.ui.notify(\"sentinel\", \"info\") end)\n",
        );
        fs::write(config.join("plugins/budget.lua"), source).unwrap();

        let budget = PluginBudget {
            max_instructions: 20_000,
            max_duration: Duration::from_secs(10),
        };
        let (manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);

        let saved = manager.dispatch_event(PluginEvent::Save, &context());
        assert!(saved.effects.is_empty(), "{:?}", saved.effects);
        assert!(
            saved
                .warnings
                .iter()
                .any(|warning| warning.contains("event execution budget exceeded")),
            "{:?}",
            saved.warnings
        );
        assert!(
            saved
                .warnings
                .iter()
                .any(|warning| warning.contains("instruction limit")),
            "{:?}",
            saved.warnings
        );
    }

    #[test]
    fn dispatch_event_enforces_total_duration_budget_and_stops_remaining_hooks() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let mut source = String::new();
        for _ in 0..40 {
            source.push_str("ide.on(\"on_save\", function() while true do end end)\n");
        }
        source.push_str(
            "ide.on(\"on_save\", function() ide.ui.notify(\"sentinel\", \"info\") end)\n",
        );
        fs::write(config.join("plugins/time_budget.lua"), source).unwrap();

        let budget = PluginBudget {
            max_instructions: u64::MAX,
            max_duration: Duration::from_millis(5),
        };
        let (manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);

        let start = Instant::now();
        let saved = manager.dispatch_event(PluginEvent::Save, &context());
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(saved.effects.is_empty(), "{:?}", saved.effects);
        assert!(
            saved
                .warnings
                .iter()
                .any(|warning| warning.contains("event execution budget exceeded (time limit)")),
            "{:?}",
            saved.warnings
        );
    }

    #[test]
    fn dispatch_event_counts_zero_byte_effects_toward_total_effect_limit() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        let mut source = String::new();
        for _ in 0..5 {
            source.push_str(
                "ide.on(\"on_save\", function()\n  for i = 1, 64 do ide.ui.notify(\"\", \"info\") end\nend)\n",
            );
        }
        fs::write(config.join("plugins/zero.lua"), source).unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);
        let saved = manager.dispatch_event(PluginEvent::Save, &context());
        assert_eq!(
            saved.effects.len(),
            MAX_EVENT_EFFECTS,
            "{:?}",
            saved.effects.len()
        );
        assert_eq!(effect_bytes(&saved.effects), 0);
        assert!(
            saved
                .warnings
                .iter()
                .any(|warning| warning.contains("event effect count budget exceeded")),
            "{:?}",
            saved.warnings
        );
    }

    #[test]
    fn reload_all_enforces_cumulative_top_level_effect_budget() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        for (name, ch) in [("a_first", "a"), ("b_second", "b")] {
            fs::write(
                config.join(format!("plugins/{name}.lua")),
                format!("ide.ui.notify(string.rep(\"{ch}\", 700 * 1024), \"info\")\n"),
            )
            .unwrap();
        }
        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 2, "{:?}", outcome.warnings);
        assert_eq!(outcome.effects.len(), 1, "{:?}", outcome.effects);
        assert!(effect_bytes(&outcome.effects) <= MAX_EVENT_EFFECT_BYTES);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("load effect budget exceeded")),
            "{:?}",
            outcome.warnings
        );
        assert_eq!(manager.commands().len(), 0);

        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        for plugin_index in 0..5 {
            fs::write(
                config.join(format!("plugins/count_{plugin_index}.lua")),
                "for i = 1, 64 do ide.ui.notify(\"\", \"info\") end\n",
            )
            .unwrap();
        }
        let (_manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 5, "{:?}", outcome.warnings);
        assert_eq!(outcome.effects.len(), MAX_EVENT_EFFECTS);
        assert_eq!(effect_bytes(&outcome.effects), 0);
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("load effect budget exceeded")),
            "{:?}",
            outcome.warnings
        );
    }

    #[test]
    fn plugins_are_isolated_and_ide_tables_are_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/a_isolated.lua"),
            r#"
            shared_global = "from-a"
            function helper() return "a-helper" end
            _G.leak_global = "leak"
            local ok1 = pcall(function() ide.ui.notify = function() end end)
            local ok2 = pcall(function() ide.buffer.path = function() end end)
            local ok3 = pcall(function() ide.pty = {} end)
            local ok4 = pcall(function() ide.register_command = function() end end)
            local ok5 = pcall(function() ide.extra = 1 end)
            assert(not ok1 and not ok2 and not ok3 and not ok4 and not ok5)

            ide.register_command({ id = "iso.a", title = "Iso A" }, function()
                ide.ui.notify(tostring(shared_global) .. "|" .. tostring(helper()), "info")
            end)
            ide.register_command({ id = "iso.a_write", title = "Iso A write" }, function()
                local ok_cmd = pcall(function() ide.register_command = function() end end)
                local ok_ui = pcall(function() ide.ui.notify = function() end end)
                local ok_raw = pcall(function() rawset(ide, "ui", {}) end)
                local ok_meta = pcall(function() setmetatable(ide, {}) end)
                ide.ui.notify(
                    tostring(ok_cmd) .. "|" .. tostring(ok_ui) .. "|" .. tostring(ok_raw) .. "|" .. tostring(ok_meta) .. "|" .. tostring(rawset),
                    "info")
            end)
            "#,
        )
        .unwrap();
        fs::write(
            config.join("plugins/b_isolated.lua"),
            r#"
            ide.register_command({ id = "iso.b", title = "Iso B" }, function()
                local seen = tostring(shared_global) .. "|" .. tostring(helper) .. "|" .. tostring(leak_global) .. "|" .. type(ide.ui.notify) .. "|" .. type(ide.buffer.path)
                ide.ui.notify(seen, "info")
            end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 2, "{:?}", outcome.warnings);
        assert_eq!(
            manager.invoke_command("iso.a", &context()).effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "from-a|a-helper".to_owned(),
            }]
        );
        assert_eq!(
            manager.invoke_command("iso.b", &context()).effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "nil|nil|nil|function|function".to_owned(),
            }]
        );
        assert_eq!(
            manager.invoke_command("iso.a_write", &context()).effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "false|false|false|false|nil".to_owned(),
            }]
        );
        // Shared ide API still works after tampering attempts.
        assert_eq!(
            manager.invoke_command("iso.b", &context()).effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "nil|nil|nil|function|function".to_owned(),
            }]
        );
    }

    #[test]
    fn string_rep_and_pattern_guards_limit_c_function_work() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/strings.lua"),
            r#"
            ide.register_command({ id = "strings.rep_bomb", title = "Rep bomb" }, function()
                local huge = string.rep("x", 128 * 1024 * 1024)
                ide.ui.notify("unreachable " .. #huge, "info")
            end)
            ide.register_command({ id = "strings.pattern_long", title = "Long pattern" }, function()
                local pattern = string.rep("a", 5000)
                ide.ui.notify("result:" .. tostring(string.find("aaa", pattern)), "info")
            end)
            ide.register_command({ id = "strings.ok", title = "String ok" }, function()
                local found_start, found_end = string.find("hello world", "wor")
                local replaced = string.gsub("a-b-c", "-", "_")
                local repeated = string.rep("ab", 3, ",")
                ide.ui.notify(string.format("%d|%d|%s|%s", found_start, found_end, replaced, repeated), "info")
            end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 1, "{:?}", outcome.warnings);

        let rep = manager.invoke_command("strings.rep_bomb", &context());
        assert!(rep.effects.is_empty());
        assert!(
            rep.warnings
                .iter()
                .any(|warning| warning.contains("string.rep result too large")),
            "{:?}",
            rep.warnings
        );

        let pattern = manager.invoke_command("strings.pattern_long", &context());
        assert!(pattern.effects.is_empty());
        assert!(
            pattern
                .warnings
                .iter()
                .any(|warning| warning.contains("pattern too long")),
            "{:?}",
            pattern.warnings
        );

        let ok = manager.invoke_command("strings.ok", &context());
        assert!(ok.warnings.is_empty(), "{:?}", ok.warnings);
        assert_eq!(
            ok.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "7|9|a_b_c|ab,ab,ab".to_owned(),
            }]
        );
    }

    #[test]
    fn standard_library_tables_are_read_only_and_isolated_per_plugin() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/a_readonly.lua"),
            r#"
            local function denied(fn)
                return not pcall(fn)
            end
            assert(denied(function() string.foo = "x" end))
            assert(denied(function() table.insert = function() end end))
            assert(denied(function() math.random = function() end end))
            assert(denied(function() utf8.char = function() end end))
            assert(denied(function() coroutine.create = function() end end))
            assert(denied(function() string.rep = function() end end))
            assert(denied(function() rawset(string, "foo", 1) end))
            assert(denied(function() setmetatable(string, {}) end))
            assert(string.foo == nil)
            assert(rawset == nil)

            ide.register_command({ id = "ro.check", title = "RO" }, function()
                local found_s, found_e = string.find("hello", "ell")
                local method_ok = ("abc"):upper() == "ABC"
                local concat = table.concat({ "a", "b" }, ",")
                local list = { "x" }
                table.insert(list, "y")
                local math_ok = math.max(2, 3) == 3
                local utf8_ok = utf8.len("abc") == 3
                local co = coroutine.create(function() return 42 end)
                local ok_co, val = coroutine.resume(co)
                ide.ui.notify(string.format(
                    "%d|%d|%s|%s|%s|%s|%s|%s|%s",
                    found_s, found_e, tostring(method_ok), concat,
                    table.concat(list, ","), tostring(math_ok),
                    tostring(utf8_ok), tostring(ok_co), tostring(val)), "info")
            end)
            "#,
        )
        .unwrap();
        fs::write(
            config.join("plugins/b_other.lua"),
            r#"
            ide.register_command({ id = "ro.other", title = "Other" }, function()
                local ok_write = pcall(function() string.bar = "y" end)
                ide.ui.notify(
                    tostring(string.foo) .. "|" .. tostring(string.bar) .. "|"
                        .. tostring(ok_write) .. "|" .. type(string.find) .. "|"
                        .. type(table.insert),
                    "info")
            end)
            "#,
        )
        .unwrap();

        let (manager, outcome) = PluginManager::new(&config, &workspace);
        assert_eq!(outcome.loaded, 2, "{:?}", outcome.warnings);
        let checked = manager.invoke_command("ro.check", &context());
        assert!(checked.warnings.is_empty(), "{:?}", checked.warnings);
        assert_eq!(
            checked.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "2|4|true|a,b|x,y|true|true|true|42".to_owned(),
            }]
        );
        let other = manager.invoke_command("ro.other", &context());
        assert!(other.warnings.is_empty(), "{:?}", other.warnings);
        assert_eq!(
            other.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "nil|nil|false|function|function".to_owned(),
            }]
        );
    }

    #[test]
    fn blocking_c_function_hits_hard_timeout_rebuilds_and_keeps_metadata_consistent() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/a_stuck.lua"),
            r#"
            ide.register_command({ id = "stuck.run", title = "Stuck" }, function()
                __kurode_test_block(700)
                ide.ui.notify("late", "info")
            end)
            ide.register_command({ id = "stuck.ok", title = "Stuck OK" }, function()
                ide.ui.notify("recovered", "info")
            end)
            ide.on("on_save", function()
                __kurode_test_block(700)
            end)
            "#,
        )
        .unwrap();
        fs::write(
            config.join("plugins/b_good.lua"),
            r#"
            ide.register_command({ id = "good.cmd", title = "Good" }, function()
                ide.ui.notify("good", "info")
            end)
            ide.on("on_save", function()
                ide.ui.notify("good-hook", "info")
            end)
            "#,
        )
        .unwrap();
        let budget = PluginBudget {
            max_instructions: u64::MAX,
            max_duration: Duration::from_millis(10),
        };
        let (mut manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert_eq!(outcome.loaded, 2, "{:?}", outcome.warnings);
        assert_eq!(manager.commands().len(), 3);
        assert!(manager.has_hooks_for(PluginEvent::Save));

        let start = Instant::now();
        let stuck = manager.invoke_command("stuck.run", &context());
        assert!(
            start.elapsed() < Duration::from_millis(450),
            "hard timeout took too long: {:?}",
            start.elapsed()
        );
        assert!(stuck.effects.is_empty(), "{:?}", stuck.effects);
        assert!(
            stuck
                .warnings
                .iter()
                .any(|warning| warning.contains("execution hard timeout")),
            "{:?}",
            stuck.warnings
        );

        assert_eq!(manager.commands().len(), 3);
        assert!(manager.has_hooks_for(PluginEvent::Save));
        let good_start = Instant::now();
        let good = manager.invoke_command("good.cmd", &context());
        assert!(good_start.elapsed() < Duration::from_millis(100));
        assert_eq!(
            good.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "good".to_owned(),
            }]
        );
        let rebuilt = manager.invoke_command("stuck.ok", &context());
        assert!(rebuilt.warnings.is_empty(), "{:?}", rebuilt.warnings);
        assert_eq!(
            rebuilt.effects,
            vec![PluginEffect::Notify {
                level: PluginNotifyLevel::Info,
                message: "recovered".to_owned(),
            }]
        );

        let dispatch_start = Instant::now();
        let saved = manager.dispatch_event(PluginEvent::Save, &context());
        assert!(
            dispatch_start.elapsed() < Duration::from_millis(700),
            "event dispatch hard timeout took too long: {:?}",
            dispatch_start.elapsed()
        );
        assert!(
            saved
                .warnings
                .iter()
                .any(|warning| warning.contains("execution hard timeout")),
            "{:?}",
            saved.warnings
        );
        assert!(
            saved.effects.iter().any(|effect| matches!(
                effect,
                PluginEffect::Notify { message, .. } if message == "good-hook"
            )),
            "{:?}",
            saved.effects
        );
        assert_eq!(manager.commands().len(), 3);
        assert!(manager.has_hooks_for(PluginEvent::Save));

        let reloaded = manager.reload_all();
        assert_eq!(reloaded.loaded, 2, "{:?}", reloaded.warnings);
        assert_eq!(manager.commands().len(), 3);
        assert!(manager.has_hooks_for(PluginEvent::Save));
    }

    #[test]
    fn blocking_top_level_chunk_is_aborted_by_load_hard_timeout() {
        let temp = tempfile::tempdir().unwrap();
        let config = temp.path().join("config");
        let workspace = temp.path().join("workspace");
        fs::create_dir_all(config.join("plugins")).unwrap();
        fs::create_dir_all(&workspace).unwrap();
        fs::write(
            config.join("plugins/slow_load.lua"),
            "__kurode_test_block(700)\nide.register_command({ id = \"slow.cmd\", title = \"Slow\" }, function() end)\n",
        )
        .unwrap();
        let budget = PluginBudget {
            max_instructions: u64::MAX,
            max_duration: Duration::from_millis(10),
        };
        let start = Instant::now();
        let (manager, outcome) = PluginManager::with_budget(&config, &workspace, budget);
        assert!(
            start.elapsed() < Duration::from_millis(450),
            "load hard timeout took too long: {:?}",
            start.elapsed()
        );
        assert_eq!(outcome.loaded, 0);
        assert_eq!(outcome.failed, 1);
        assert!(manager.commands().is_empty());
        assert!(
            outcome
                .warnings
                .iter()
                .any(|warning| warning.contains("execution hard timeout")),
            "{:?}",
            outcome.warnings
        );
    }
}
