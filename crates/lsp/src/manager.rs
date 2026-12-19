//! Lazily started, root-scoped JSON-RPC language server manager.
//!
//! The UI thread only enqueues commands on crossbeam channels; one supervisor
//! thread per server owns process I/O and one reader thread parses incoming
//! frames. All observable results are delivered through `UnboundedSender<LspEvent>`.

use std::collections::HashMap;
use std::io::BufReader;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crossbeam_channel::{
    Receiver as CrossReceiver, RecvTimeoutError, Sender as CrossSender, unbounded,
};
use kurode_config::{LanguageConfig, LanguagesConfig};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;

use crate::protocol::{notification, read_message, request};
use crate::transport::{
    MockHandler, ResolvedServerCommand, ServerGuard, ServerTransport, TimedWriter, WriterControl,
    resolve_server_command, spawn_mock, spawn_process,
};
use crate::types::{
    CodeActionItem, CompletionResult, DocumentSymbol, FormattingOptions, LspDiagnostic, LspHover,
    LspLocation, LspPosition, LspRange, LspServerState, LspStatus, LspTextEdit, NavigationKind,
    PrepareRenameResult, SignatureHelp, WorkspaceEdit, WorkspaceSymbol, diagnostic_to_json,
    lsp_language_id, parse_code_action_result, parse_completion_result, parse_definition_result,
    parse_document_symbol_result, parse_hover_result, parse_prepare_rename_result,
    parse_publish_diagnostics, parse_references_result, parse_signature_help_result,
    parse_text_edits_result, parse_workspace_edit_checked, parse_workspace_symbols_result,
};
use crate::uri::{normalize_path_key, path_to_file_uri};

/// Monotonic request identifier used to correlate definition/hover responses.
pub type RequestId = u64;

const INITIALIZE_REQUEST_ID: u64 = 0;
/// Legal JSON-RPC id within common i32/i64 server ranges, reserved for the
/// graceful `shutdown` handshake.
const SHUTDOWN_REQUEST_ID: u64 = i32::MAX as u64;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const REQUEST_SWEEP_INTERVAL: Duration = Duration::from_millis(250);
const WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_CONFIGURATION_ITEMS: usize = 4096;

/// Events emitted by language server workers to the main event loop.
#[derive(Debug, Clone)]
pub enum LspEvent {
    ServerState {
        language: String,
        server: String,
        root: PathBuf,
        state: LspServerState,
        message: Option<String>,
        /// Generation of the supervisor instance that emitted this event.
        instance: u64,
    },
    Diagnostics {
        path: PathBuf,
        diagnostics: Vec<LspDiagnostic>,
    },
    DefinitionResult {
        request_id: RequestId,
        locations: Vec<LspLocation>,
    },
    NavigationResult {
        request_id: RequestId,
        kind: NavigationKind,
        locations: Vec<LspLocation>,
    },
    HoverResult {
        request_id: RequestId,
        hover: Option<LspHover>,
    },
    CompletionResult {
        request_id: RequestId,
        result: CompletionResult,
    },
    SignatureHelpResult {
        request_id: RequestId,
        help: Option<SignatureHelp>,
    },
    PrepareRenameResult {
        request_id: RequestId,
        result: Option<PrepareRenameResult>,
    },
    RenameResult {
        request_id: RequestId,
        edit: Option<WorkspaceEdit>,
    },
    CodeActionResult {
        request_id: RequestId,
        actions: Vec<CodeActionItem>,
    },
    FormattingResult {
        request_id: RequestId,
        edits: Vec<LspTextEdit>,
    },
    RangeFormattingResult {
        request_id: RequestId,
        edits: Vec<LspTextEdit>,
    },
    DocumentSymbolsResult {
        request_id: RequestId,
        symbols: Vec<DocumentSymbol>,
    },
    WorkspaceSymbolsResult {
        request_id: RequestId,
        symbols: Vec<WorkspaceSymbol>,
    },
    ReferencesResult {
        request_id: RequestId,
        locations: Vec<LspLocation>,
    },
    RequestError {
        request_id: RequestId,
        message: String,
    },
}

impl LspEvent {
    /// Correlation id for response/error events, if any.
    pub fn request_id(&self) -> Option<RequestId> {
        match self {
            Self::DefinitionResult { request_id, .. }
            | Self::NavigationResult { request_id, .. }
            | Self::HoverResult { request_id, .. }
            | Self::CompletionResult { request_id, .. }
            | Self::SignatureHelpResult { request_id, .. }
            | Self::PrepareRenameResult { request_id, .. }
            | Self::RenameResult { request_id, .. }
            | Self::CodeActionResult { request_id, .. }
            | Self::FormattingResult { request_id, .. }
            | Self::RangeFormattingResult { request_id, .. }
            | Self::DocumentSymbolsResult { request_id, .. }
            | Self::WorkspaceSymbolsResult { request_id, .. }
            | Self::ReferencesResult { request_id, .. }
            | Self::RequestError { request_id, .. } => Some(*request_id),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ServerKey {
    language: String,
    root_key: PathBuf,
}

struct ServerEntry {
    language: String,
    server: String,
    state: LspServerState,
    tx: Option<CrossSender<ServerCommand>>,
    writer: WriterControl,
    instance: u64,
}

struct OpenDocument {
    uri: String,
    language: String,
    language_id: String,
    server_key: ServerKey,
    version: i32,
    last_hash: u64,
    last_len: usize,
}

enum ServerCommand {
    Open {
        uri: String,
        language_id: String,
        version: i32,
        text: String,
    },
    Change {
        uri: String,
        version: i32,
        text: String,
    },
    Save {
        uri: String,
        text: String,
    },
    Close {
        uri: String,
    },
    Definition {
        id: RequestId,
        uri: String,
        position: LspPosition,
    },
    Declaration {
        id: RequestId,
        uri: String,
        position: LspPosition,
    },
    Implementation {
        id: RequestId,
        uri: String,
        position: LspPosition,
    },
    TypeDefinition {
        id: RequestId,
        uri: String,
        position: LspPosition,
    },
    Hover {
        id: RequestId,
        uri: String,
        position: LspPosition,
    },
    Completion {
        id: RequestId,
        uri: String,
        position: LspPosition,
        trigger_character: Option<String>,
    },
    SignatureHelp {
        id: RequestId,
        uri: String,
        position: LspPosition,
    },
    PrepareRename {
        id: RequestId,
        uri: String,
        position: LspPosition,
    },
    Rename {
        id: RequestId,
        uri: String,
        position: LspPosition,
        new_name: String,
    },
    CodeAction {
        id: RequestId,
        uri: String,
        range: LspRange,
        diagnostics: Vec<LspDiagnostic>,
    },
    Formatting {
        id: RequestId,
        uri: String,
        options: FormattingOptions,
    },
    RangeFormatting {
        id: RequestId,
        uri: String,
        range: LspRange,
        options: FormattingOptions,
    },
    DocumentSymbol {
        id: RequestId,
        uri: String,
    },
    WorkspaceSymbol {
        id: RequestId,
        query: String,
    },
    References {
        id: RequestId,
        uri: String,
        position: LspPosition,
        include_declaration: bool,
    },
    Cancel {
        id: RequestId,
    },
    Shutdown {
        ack: Option<CrossSender<()>>,
        grace: Duration,
    },
}

enum LaunchSpec {
    Process(ResolvedServerCommand),
    Mock(MockHandler),
    #[cfg(test)]
    TestTransport(Arc<dyn Fn() -> ServerTransport + Send + Sync>),
}

/// Owns lazy language server instances and open-document versions.
pub struct LspManager {
    workspace_root: PathBuf,
    languages: LanguagesConfig,
    events: UnboundedSender<LspEvent>,
    servers: HashMap<ServerKey, ServerEntry>,
    documents: HashMap<PathBuf, OpenDocument>,
    mocks: HashMap<String, MockHandler>,
    next_request_id: RequestId,
    next_instance: u64,
    request_servers: HashMap<RequestId, ServerKey>,
    instance_gates: HashMap<ServerKey, Arc<AtomicU64>>,
    request_timeout: Duration,
    #[cfg(test)]
    test_transports: HashMap<String, Arc<dyn Fn() -> ServerTransport + Send + Sync>>,
}

impl LspManager {
    pub fn new(
        workspace_root: PathBuf,
        languages: LanguagesConfig,
        events: UnboundedSender<LspEvent>,
    ) -> Self {
        Self {
            workspace_root,
            languages,
            events,
            servers: HashMap::new(),
            documents: HashMap::new(),
            mocks: HashMap::new(),
            next_request_id: 1,
            next_instance: 1,
            request_servers: HashMap::new(),
            instance_gates: HashMap::new(),
            request_timeout: REQUEST_TIMEOUT,
            #[cfg(test)]
            test_transports: HashMap::new(),
        }
    }

    pub fn languages(&self) -> &LanguagesConfig {
        &self.languages
    }

    /// Whether the file's language has any configured LSP server.
    pub fn supports_path(&self, path: &Path) -> bool {
        self.languages
            .language_for_path(path)
            .is_some_and(|(_, language)| !language.lsp_candidates().is_empty())
    }

    /// Register an in-memory mock server for a configured command name.
    /// Intended for tests; uses the real framing and supervisor pipeline.
    pub fn register_mock_server(&mut self, cmd: &str, handler: MockHandler) {
        self.mocks.insert(cmd.trim().to_ascii_lowercase(), handler);
    }

    #[cfg(test)]
    fn register_test_transport(
        &mut self,
        cmd: &str,
        factory: Arc<dyn Fn() -> ServerTransport + Send + Sync>,
    ) {
        self.test_transports
            .insert(cmd.trim().to_ascii_lowercase(), factory);
    }

    /// Start tracking a newly opened document and lazily start its server.
    pub fn document_opened(&mut self, path: &Path, text: &str) {
        self.document_opened_with_language_id(path, text, None);
    }

    /// Start tracking a newly opened document with an optional `languageId`
    /// override for the `didOpen` notification.
    pub fn document_opened_with_language_id(
        &mut self,
        path: &Path,
        text: &str,
        language_id_override: Option<&str>,
    ) {
        let path = self.absolute_path(path);
        let doc_key = normalize_path_key(&path);
        if self.documents.contains_key(&doc_key) {
            return;
        }
        let Some((language_name, language)) = self
            .languages
            .language_for_path(&path)
            .map(|(name, config)| (name.to_owned(), config.clone()))
        else {
            return;
        };
        if language.lsp_candidates().is_empty() {
            return;
        }
        let root = find_root_for_path(&path, &language.root_markers, &self.workspace_root);
        let Some(server_key) = self.ensure_server(&language_name, &language, &root) else {
            return;
        };
        let uri = path_to_file_uri(&path);
        let language_id = language_id_override
            .map(str::to_owned)
            .unwrap_or_else(|| lsp_language_id(&language_name, &path, &language.language_ids));
        let (hash, len) = hash_text(text);
        let version = 1;
        if let Some(entry) = self.servers.get(&server_key)
            && let Some(tx) = entry.tx.as_ref()
        {
            let _ = tx.send(ServerCommand::Open {
                uri: uri.clone(),
                language_id: language_id.clone(),
                version,
                text: text.to_owned(),
            });
        }
        self.documents.insert(
            doc_key,
            OpenDocument {
                uri,
                language: language_name,
                language_id,
                server_key,
                version,
                last_hash: hash,
                last_len: len,
            },
        );
    }

    /// Send `didChange` with an incremented version when the text changed.
    pub fn document_changed(&mut self, path: &Path, text: &str) {
        let path = self.absolute_path(path);
        let doc_key = normalize_path_key(&path);
        if !self.documents.contains_key(&doc_key) {
            self.document_opened(&path, text);
            return;
        }
        let (hash, len) = hash_text(text);
        let Some(doc) = self.documents.get_mut(&doc_key) else {
            return;
        };
        if doc.last_hash == hash && doc.last_len == len {
            return;
        }
        doc.version = doc.version.wrapping_add(1).max(1);
        doc.last_hash = hash;
        doc.last_len = len;
        let uri = doc.uri.clone();
        let version = doc.version;
        let server_key = doc.server_key.clone();
        if let Some(tx) = self
            .servers
            .get(&server_key)
            .and_then(|entry| entry.tx.as_ref())
        {
            let _ = tx.send(ServerCommand::Change {
                uri,
                version,
                text: text.to_owned(),
            });
        }
    }

    /// Send `didSave` (flushing a pending `didChange` first when needed).
    pub fn document_saved(&mut self, path: &Path, text: &str) {
        let path = self.absolute_path(path);
        let doc_key = normalize_path_key(&path);
        if !self.documents.contains_key(&doc_key) {
            self.document_opened(&path, text);
        } else {
            self.document_changed(&path, text);
        }
        let Some(doc) = self.documents.get(&doc_key) else {
            return;
        };
        let uri = doc.uri.clone();
        let server_key = doc.server_key.clone();
        if let Some(tx) = self
            .servers
            .get(&server_key)
            .and_then(|entry| entry.tx.as_ref())
        {
            let _ = tx.send(ServerCommand::Save {
                uri,
                text: text.to_owned(),
            });
        }
    }

    /// Current document version tracked for `didChange`/`didOpen`, if any.
    pub fn document_version(&self, path: &Path) -> Option<i32> {
        let path = self.absolute_path(path);
        self.documents
            .get(&normalize_path_key(&path))
            .map(|doc| doc.version)
    }

    /// Send `didClose` for a document that no editor tab holds anymore.
    pub fn document_closed(&mut self, path: &Path) {
        let path = self.absolute_path(path);
        let doc_key = normalize_path_key(&path);
        let Some(doc) = self.documents.remove(&doc_key) else {
            return;
        };
        if let Some(tx) = self
            .servers
            .get(&doc.server_key)
            .and_then(|entry| entry.tx.as_ref())
        {
            let _ = tx.send(ServerCommand::Close { uri: doc.uri });
        }
    }

    /// Request `textDocument/definition`. Returns the correlation id when sent.
    pub fn definition(&mut self, path: &Path, position: LspPosition) -> Option<RequestId> {
        let path = self.absolutize(path);
        let key = normalize_path_key(&path);
        let (uri, tx, server_key) = {
            let doc = self.documents.get(&key)?;
            let tx = self.servers.get(&doc.server_key)?.tx.clone()?;
            (doc.uri.clone(), tx, doc.server_key.clone())
        };
        let id = self.next_request_id();
        tx.send(ServerCommand::Definition { id, uri, position })
            .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `textDocument/declaration`. Returns the correlation id when sent.
    pub fn declaration(&mut self, path: &Path, position: LspPosition) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::Declaration { id, uri, position })
            .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `textDocument/implementation`. Returns the correlation id when sent.
    pub fn implementation(&mut self, path: &Path, position: LspPosition) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::Implementation { id, uri, position })
            .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `textDocument/typeDefinition`. Returns the correlation id when sent.
    pub fn type_definition(&mut self, path: &Path, position: LspPosition) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::TypeDefinition { id, uri, position })
            .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `textDocument/hover`. Returns the correlation id when sent.
    pub fn hover(&mut self, path: &Path, position: LspPosition) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::Hover { id, uri, position }).ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `textDocument/completion` at `position`.
    pub fn completion(
        &mut self,
        path: &Path,
        position: LspPosition,
        trigger_character: Option<&str>,
    ) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::Completion {
            id,
            uri,
            position,
            trigger_character: trigger_character.map(str::to_owned),
        })
        .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `textDocument/signatureHelp` at `position`.
    pub fn signature_help(&mut self, path: &Path, position: LspPosition) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::SignatureHelp { id, uri, position })
            .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request optional `textDocument/prepareRename` validation metadata.
    pub fn prepare_rename(&mut self, path: &Path, position: LspPosition) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::PrepareRename { id, uri, position })
            .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `textDocument/rename` returning a `WorkspaceEdit`.
    pub fn rename(
        &mut self,
        path: &Path,
        position: LspPosition,
        new_name: &str,
    ) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::Rename {
            id,
            uri,
            position,
            new_name: new_name.to_owned(),
        })
        .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `textDocument/codeAction` for `range` and its diagnostics.
    pub fn code_actions(
        &mut self,
        path: &Path,
        range: LspRange,
        diagnostics: &[LspDiagnostic],
    ) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::CodeAction {
            id,
            uri,
            range,
            diagnostics: diagnostics.to_vec(),
        })
        .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request full-document formatting.
    pub fn formatting(&mut self, path: &Path, options: FormattingOptions) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::Formatting { id, uri, options })
            .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request formatting constrained to `range`.
    pub fn range_formatting(
        &mut self,
        path: &Path,
        range: LspRange,
        options: FormattingOptions,
    ) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::RangeFormatting {
            id,
            uri,
            range,
            options,
        })
        .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request hierarchical document symbols for an open document.
    pub fn document_symbols(&mut self, path: &Path) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::DocumentSymbol { id, uri }).ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    /// Request `workspace/symbol` from every managed server that has a live
    /// command channel, ordered with Ready servers first and then by
    /// `(language, root)` for deterministic results. Returns the correlation
    /// id for each dispatched request; servers without a channel or whose
    /// channel is closed are skipped.
    pub fn workspace_symbols(&mut self, query: &str) -> Vec<RequestId> {
        let mut targets: Vec<(bool, ServerKey, CrossSender<ServerCommand>)> = self
            .servers
            .iter()
            .filter_map(|(key, entry)| {
                let tx = entry.tx.clone()?;
                Some((entry.state == LspServerState::Ready, key.clone(), tx))
            })
            .collect();
        targets.sort_by(|left, right| {
            right
                .0
                .cmp(&left.0)
                .then_with(|| left.1.language.cmp(&right.1.language))
                .then_with(|| left.1.root_key.cmp(&right.1.root_key))
        });
        let mut ids = Vec::new();
        for (_, server_key, tx) in targets {
            let id = self.next_request_id();
            if tx
                .send(ServerCommand::WorkspaceSymbol {
                    id,
                    query: query.to_owned(),
                })
                .is_ok()
            {
                self.request_servers.insert(id, server_key);
                ids.push(id);
            }
        }
        ids
    }

    /// Request references at a document position.
    pub fn references(
        &mut self,
        path: &Path,
        position: LspPosition,
        include_declaration: bool,
    ) -> Option<RequestId> {
        let path = self.absolutize(path);
        let (uri, tx, server_key) = self.request_endpoint(&path)?;
        let id = self.next_request_id();
        tx.send(ServerCommand::References {
            id,
            uri,
            position,
            include_declaration,
        })
        .ok()?;
        self.request_servers.insert(id, server_key);
        Some(id)
    }

    fn request_endpoint(
        &self,
        path: &Path,
    ) -> Option<(String, CrossSender<ServerCommand>, ServerKey)> {
        let doc = self.documents.get(&normalize_path_key(path))?;
        let tx = self.servers.get(&doc.server_key)?.tx.clone()?;
        Some((doc.uri.clone(), tx, doc.server_key.clone()))
    }

    /// Forget routing state for a request once its response/error arrived.
    pub fn complete_request(&mut self, id: RequestId) {
        self.request_servers.remove(&id);
    }

    /// Ask the responsible server to cancel an in-flight request.
    pub fn cancel_request(&mut self, id: RequestId) {
        if let Some(server_key) = self.request_servers.remove(&id)
            && let Some(tx) = self
                .servers
                .get(&server_key)
                .and_then(|entry| entry.tx.as_ref())
        {
            let _ = tx.send(ServerCommand::Cancel { id });
        }
    }

    /// Status of the server serving `path`, if the file's language has LSP
    /// configuration and has been synced at least once.
    pub fn status_for_path(&self, path: &Path) -> Option<LspStatus> {
        let path = self.absolutize(path);
        let doc = self.documents.get(&normalize_path_key(&path))?;
        let entry = self.servers.get(&doc.server_key)?;
        if entry.language != doc.language {
            return None;
        }
        Some(LspStatus {
            language: entry.language.clone(),
            server: entry.server.clone(),
            state: entry.state,
        })
    }

    /// Apply a lifecycle event emitted by a supervisor to internal state.
    pub fn apply_event(&mut self, event: &LspEvent) {
        if let LspEvent::ServerState {
            language,
            root,
            state,
            instance,
            ..
        } = event
        {
            let key = ServerKey {
                language: language.clone(),
                root_key: normalize_path_key(root),
            };
            let mut went_offline = false;
            if let Some(entry) = self.servers.get_mut(&key)
                && entry.instance == *instance
            {
                entry.state = *state;
                if *state == LspServerState::Offline {
                    entry.tx = None;
                    went_offline = true;
                }
            }
            if went_offline {
                self.request_servers.retain(|_, route| route != &key);
            }
        }
    }

    /// Gracefully shut down every running server (`shutdown` + `exit`) and
    /// wait up to `timeout` for workers to acknowledge before force-killing.
    pub fn shutdown_blocking(&mut self, timeout: Duration) {
        let started = Instant::now();
        let mut pending_acks = Vec::new();
        for (key, entry) in self.servers.iter_mut() {
            if let Some(gate) = self.instance_gates.get(key) {
                gate.store(0, Ordering::SeqCst);
            }
            // Discard queued ordinary frames and release a waiting write so
            // the supervisor can observe `Shutdown` within the budget.
            entry.writer.interrupt_pending();
            if let Some(tx) = entry.tx.take() {
                let (ack_tx, ack_rx) = crossbeam_channel::bounded(1);
                if tx
                    .send(ServerCommand::Shutdown {
                        ack: Some(ack_tx),
                        grace: timeout,
                    })
                    .is_ok()
                {
                    pending_acks.push((entry.writer.clone(), ack_rx));
                }
            }
            entry.state = LspServerState::Offline;
        }
        // `perform_shutdown` keeps its shutdown/exit writes and process
        // termination within `grace`; leave only scheduling/teardown slack.
        let ack_deadline = started + timeout + Duration::from_millis(100);
        let mut unanswered = Vec::new();
        for (writer, ack_rx) in pending_acks {
            let remaining = ack_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                writer.abort();
                unanswered.push((writer, ack_rx));
                continue;
            }
            match ack_rx.recv_timeout(remaining) {
                Ok(()) | Err(RecvTimeoutError::Disconnected) => {}
                Err(RecvTimeoutError::Timeout) => {
                    // Force any still-blocked write to fail, then give the
                    // supervisor a short window to kill the process tree.
                    writer.abort();
                    unanswered.push((writer, ack_rx));
                }
            }
        }
        if !unanswered.is_empty() {
            let abort_deadline = Instant::now() + Duration::from_millis(150);
            for (writer, ack_rx) in unanswered {
                let remaining = abort_deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero()
                    || matches!(
                        ack_rx.recv_timeout(remaining),
                        Err(RecvTimeoutError::Timeout)
                    )
                {
                    writer.abort();
                }
            }
        }
    }

    /// Restart the language server responsible for `path` (if supported) and
    /// re-open every matching open document on the fresh instance.
    pub fn restart_for_path(
        &mut self,
        path: &Path,
        open_docs: &[(PathBuf, String)],
    ) -> Option<LspStatus> {
        let path = self.absolute_path(path);
        let (language_name, language) = self
            .languages
            .language_for_path(&path)
            .map(|(name, config)| (name.to_owned(), config.clone()))?;
        if language.lsp_candidates().is_empty() {
            return None;
        }
        let root = find_root_for_path(&path, &language.root_markers, &self.workspace_root);
        let server_key = ServerKey {
            language: language_name.clone(),
            root_key: normalize_path_key(&root),
        };
        let stale_requests: Vec<RequestId> = self
            .request_servers
            .iter()
            .filter(|(_, route)| *route == &server_key)
            .map(|(id, _)| *id)
            .collect();
        for id in stale_requests {
            self.request_servers.remove(&id);
            let _ = self.events.send(LspEvent::RequestError {
                request_id: id,
                message: "language server restarted".to_owned(),
            });
        }
        // Invalidate the previous instance's event gate before shutting it down
        // so late diagnostics/results cannot reach the UI after restart.
        if let Some(gate) = self.instance_gates.get(&server_key) {
            gate.store(0, Ordering::SeqCst);
        }
        if let Some(mut old_entry) = self.servers.remove(&server_key) {
            // Drop queued frames and release any waiting write first so the
            // old supervisor can process shutdown promptly in the background.
            old_entry.writer.interrupt_pending();
            if let Some(tx) = old_entry.tx.take() {
                // Do not block the UI thread waiting for the old supervisor's
                // shutdown handshake: its instance gate is already invalidated,
                // and the old supervisor exits asynchronously in the background.
                let _ = tx.send(ServerCommand::Shutdown {
                    ack: None,
                    grace: Duration::from_millis(250),
                });
            }
        }
        let stored_language_ids: HashMap<PathBuf, String> = self
            .documents
            .iter()
            .filter(|(_, doc)| doc.server_key == server_key)
            .map(|(path_key, doc)| (path_key.clone(), doc.language_id.clone()))
            .collect();
        self.documents.retain(|_, doc| doc.server_key != server_key);

        let mut matching_docs = Vec::new();
        for (doc_path, text) in open_docs {
            let doc_abs = self.absolute_path(doc_path);
            let Some((doc_lang, doc_cfg)) = self.languages.language_for_path(&doc_abs) else {
                continue;
            };
            if doc_cfg.lsp_candidates().is_empty() {
                continue;
            }
            let doc_root =
                find_root_for_path(&doc_abs, &doc_cfg.root_markers, &self.workspace_root);
            let doc_key = ServerKey {
                language: doc_lang.to_owned(),
                root_key: normalize_path_key(&doc_root),
            };
            if doc_key == server_key {
                matching_docs.push((doc_abs, text.as_str()));
            }
        }
        for (doc_abs, text) in matching_docs {
            let stored_language_id = stored_language_ids.get(&normalize_path_key(&doc_abs));
            self.document_opened_with_language_id(
                &doc_abs,
                text,
                stored_language_id.map(String::as_str),
            );
        }
        self.ensure_server(&language_name, &language, &root);
        self.status_for_path(&path)
    }

    fn next_request_id(&mut self) -> RequestId {
        let id = self.next_request_id;
        self.next_request_id = self.next_request_id.wrapping_add(1);
        if self.next_request_id == INITIALIZE_REQUEST_ID
            || self.next_request_id == SHUTDOWN_REQUEST_ID
        {
            self.next_request_id = 1;
        }
        id
    }

    fn absolute_path(&self, path: &Path) -> PathBuf {
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            self.workspace_root.join(path)
        }
    }

    fn absolutize(&self, path: &Path) -> PathBuf {
        self.absolute_path(path)
    }

    fn ensure_server(
        &mut self,
        language_name: &str,
        language: &LanguageConfig,
        root: &Path,
    ) -> Option<ServerKey> {
        let root_key = normalize_path_key(root);
        let key = ServerKey {
            language: language_name.to_owned(),
            root_key: root_key.clone(),
        };
        if self.servers.contains_key(&key) {
            return Some(key);
        }
        let candidates = language.lsp_candidates();
        if candidates.is_empty() {
            return None;
        }
        let display_name = |cmd: &str| {
            Path::new(cmd)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or(cmd)
                .to_owned()
        };
        let mut launch: Option<(String, LaunchSpec)> = None;
        for candidate in &candidates {
            if let Some(handler) = self
                .mocks
                .get(&candidate.cmd.trim().to_ascii_lowercase())
                .cloned()
            {
                launch = Some((display_name(&candidate.cmd), LaunchSpec::Mock(handler)));
                break;
            }
            #[cfg(test)]
            if let Some(factory) = self
                .test_transports
                .get(&candidate.cmd.trim().to_ascii_lowercase())
                .cloned()
            {
                launch = Some((
                    display_name(&candidate.cmd),
                    LaunchSpec::TestTransport(factory),
                ));
                break;
            }
            if let Some(resolved) = resolve_server_command(&candidate.cmd, &candidate.args) {
                launch = Some((display_name(&candidate.cmd), LaunchSpec::Process(resolved)));
                break;
            }
        }
        let instance = self.next_instance;
        self.next_instance = self.next_instance.wrapping_add(1).max(1);
        let Some((server, spec)) = launch else {
            let server = display_name(&candidates[0].cmd);
            self.servers.insert(
                key.clone(),
                ServerEntry {
                    language: language_name.to_owned(),
                    server: server.clone(),
                    state: LspServerState::Offline,
                    tx: None,
                    writer: WriterControl::new(),
                    instance,
                },
            );
            let _ = self.events.send(LspEvent::ServerState {
                language: language_name.to_owned(),
                server,
                root: root.to_path_buf(),
                state: LspServerState::Offline,
                message: Some("language server binary not found".to_owned()),
                instance,
            });
            return Some(key);
        };

        let gate = self
            .instance_gates
            .entry(key.clone())
            .or_insert_with(|| Arc::new(AtomicU64::new(0)))
            .clone();
        gate.store(instance, Ordering::SeqCst);
        let writer_control = WriterControl::new();
        let (cmd_tx, cmd_rx) = unbounded::<ServerCommand>();
        self.servers.insert(
            key.clone(),
            ServerEntry {
                language: language_name.to_owned(),
                server: server.clone(),
                state: LspServerState::Starting,
                tx: Some(cmd_tx),
                writer: writer_control.clone(),
                instance,
            },
        );
        let config = SupervisorConfig {
            language: language_name.to_owned(),
            server,
            root: root.to_path_buf(),
            spec,
            commands: cmd_rx,
            events: self.events.clone(),
            instance,
            gate,
            request_timeout: self.request_timeout,
            writer_control,
        };
        thread::spawn(move || run_supervisor(config));
        Some(key)
    }
}

impl Drop for LspManager {
    fn drop(&mut self) {
        // Dropping command senders causes supervisors to terminate their
        // process trees. Explicit shutdown goes through `shutdown_blocking`.
    }
}

fn hash_text(text: &str) -> (u64, usize) {
    let mut hash = 0xcbf29ce484222325_u64;
    for byte in text.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    (hash, text.len())
}

/// Walk upward from the file's directory looking for any root marker. Falls
/// back to `workspace_root` when no marker is found.
pub fn find_root_for_path(file: &Path, markers: &[String], workspace_root: &Path) -> PathBuf {
    let absolute_file = if file.is_absolute() {
        file.to_path_buf()
    } else {
        workspace_root.join(file)
    };
    let workspace_key = normalize_path_key(workspace_root);
    let inside_workspace = normalize_path_key(&absolute_file).starts_with(&workspace_key);
    if !markers.is_empty() {
        let mut current = absolute_file.parent();
        while let Some(directory) = current {
            let dir_key = normalize_path_key(directory);
            if inside_workspace && !dir_key.starts_with(&workspace_key) {
                break;
            }
            if markers.iter().any(|marker| directory.join(marker).exists()) {
                return directory.to_path_buf();
            }
            if inside_workspace && dir_key == workspace_key {
                break;
            }
            current = directory.parent();
        }
    }
    if inside_workspace {
        workspace_root.to_path_buf()
    } else {
        absolute_file
            .parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| workspace_root.to_path_buf())
    }
}

struct SupervisorConfig {
    language: String,
    server: String,
    root: PathBuf,
    spec: LaunchSpec,
    commands: CrossReceiver<ServerCommand>,
    events: UnboundedSender<LspEvent>,
    instance: u64,
    gate: Arc<AtomicU64>,
    request_timeout: Duration,
    writer_control: WriterControl,
}

#[derive(Debug, Clone, Copy)]
struct PendingRequest {
    method: PendingMethod,
    sent_at: Instant,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingMethod {
    Definition,
    Declaration,
    Implementation,
    TypeDefinition,
    Hover,
    Completion,
    SignatureHelp,
    PrepareRename,
    Rename,
    CodeAction,
    Formatting,
    RangeFormatting,
    DocumentSymbol,
    WorkspaceSymbol,
    References,
}

fn emit_event(config: &SupervisorConfig, event: LspEvent) {
    if config.gate.load(Ordering::SeqCst) == config.instance {
        let _ = config.events.send(event);
    }
}

fn send_state(
    events: &UnboundedSender<LspEvent>,
    config: &SupervisorConfig,
    state: LspServerState,
    message: Option<String>,
) {
    let _ = events;
    emit_event(
        config,
        LspEvent::ServerState {
            language: config.language.clone(),
            server: config.server.clone(),
            root: config.root.clone(),
            state,
            message,
            instance: config.instance,
        },
    );
}

fn emit_navigation_result(
    config: &SupervisorConfig,
    request_id: RequestId,
    kind: NavigationKind,
    result: &Value,
) {
    let locations = parse_definition_result(result);
    emit_event(
        config,
        LspEvent::NavigationResult {
            request_id,
            kind,
            locations,
        },
    );
}

/// Client capabilities shared by the live `initialize` request and the
/// public `initialize_params` helper.
fn client_capabilities() -> Value {
    json!({
        "textDocument": {
            "synchronization": {
                "dynamicRegistration": false,
                "willSave": false,
                "willSaveWaitUntil": false,
                "didSave": true
            },
            "publishDiagnostics": {"relatedInformation": false, "versionSupport": false},
            "definition": {"linkSupport": true},
            "declaration": {"linkSupport": true},
            "implementation": {"linkSupport": true},
            "typeDefinition": {"linkSupport": true},
            "documentSymbol": {"hierarchicalDocumentSymbolSupport": true},
            "formatting": {},
            "rangeFormatting": {},
            "references": {},
            "hover": {"contentFormat": ["markdown", "plaintext"]},
            "completion": {
                "contextSupport": true,
                "completionItem": {
                    "snippetSupport": true,
                    "documentationFormat": ["markdown", "plaintext"],
                    "insertReplaceSupport": true
                }
            },
            "signatureHelp": {
                "signatureInformation": {
                    "documentationFormat": ["markdown", "plaintext"],
                    "parameterInformation": {"labelOffsetSupport": true}
                }
            },
            "rename": {"prepareSupport": true, "prepareSupportDefaultBehavior": 1},
            "codeAction": {
                "codeActionLiteralSupport": {
                    "codeActionKind": {
                        "valueSet": [
                            "quickfix",
                            "refactor",
                            "refactor.extract",
                            "refactor.inline",
                            "refactor.rewrite",
                            "source",
                            "source.organizeImports"
                        ]
                    }
                },
                "isPreferredSupport": true
            }
        },
        "workspace": {
            "applyEdit": false,
            "configuration": false,
            "workspaceFolders": false,
            "workspaceEdit": {"documentChanges": true},
            "symbol": {}
        }
    })
}

fn error_message(value: &Value) -> String {
    match value.get("message").and_then(Value::as_str) {
        Some(message) => message.to_owned(),
        None => value.to_string(),
    }
}

fn run_supervisor(config: SupervisorConfig) {
    let transport: ServerTransport = match &config.spec {
        LaunchSpec::Process(resolved) => match spawn_process(resolved, &config.root) {
            Ok(transport) => transport,
            Err(error) => {
                send_state(
                    &config.events,
                    &config,
                    LspServerState::Offline,
                    Some(format!("failed to start {}: {error}", config.server)),
                );
                return;
            }
        },
        LaunchSpec::Mock(handler) => spawn_mock(handler.clone()),
        #[cfg(test)]
        LaunchSpec::TestTransport(factory) => factory(),
    };
    let ServerTransport {
        writer,
        reader,
        mut guard,
    } = transport;
    let (incoming_tx, incoming_rx) = unbounded::<Value>();
    let spawn_reader = thread::Builder::new()
        .name(format!("kurode-lsp-read-{}", config.language))
        .spawn(move || {
            let mut reader = BufReader::new(reader);
            while let Ok(Some(value)) = read_message(&mut reader) {
                if incoming_tx.send(value).is_err() {
                    break;
                }
            }
        });
    if let Err(error) = spawn_reader {
        send_state(
            &config.events,
            &config,
            LspServerState::Offline,
            Some(format!("failed to spawn LSP reader: {error}")),
        );
        guard.terminate(Duration::from_millis(100));
        return;
    }
    let mut writer: Option<TimedWriter> =
        match TimedWriter::new_with_control(writer, config.writer_control.clone()) {
            Ok(writer) => Some(writer),
            Err(error) => {
                send_state(
                    &config.events,
                    &config,
                    LspServerState::Offline,
                    Some(format!("failed to start LSP writer: {error}")),
                );
                guard.terminate(Duration::from_millis(100));
                return;
            }
        };

    let root_uri = path_to_file_uri(&config.root);
    let root_name = config
        .root
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| config.root.to_string_lossy().into_owned());
    let initialize = request(
        INITIALIZE_REQUEST_ID,
        "initialize",
        json!({
            "processId": std::process::id(),
            "clientInfo": {"name": "Kurode", "version": env!("CARGO_PKG_VERSION")},
            "rootUri": root_uri,
            "rootPath": config.root.to_string_lossy(),
            "workspaceFolders": [{"uri": root_uri, "name": root_name}],
            "capabilities": client_capabilities(),
        }),
    );
    if let Some(w) = writer.as_mut()
        && w.write_value(&initialize, WRITE_TIMEOUT).is_err()
    {
        send_state(
            &config.events,
            &config,
            LspServerState::Offline,
            Some("failed to write initialize request".to_owned()),
        );
        close_writer(&mut writer);
        guard.terminate(Duration::from_millis(100));
        return;
    }
    let initialize_started = Instant::now();

    let mut pending: HashMap<RequestId, PendingRequest> = HashMap::new();
    let mut buffered: Vec<ServerCommand> = Vec::new();
    let mut ready = false;
    let tick = crossbeam_channel::tick(REQUEST_SWEEP_INTERVAL);
    while !ready {
        crossbeam_channel::select! {
            recv(tick) -> _ => {
                expire_pending_requests(&mut pending, &config, &mut writer);
                if initialize_started.elapsed() >= config.request_timeout {
                    let message = "language server initialize timed out";
                    fail_buffered_requests(buffered.drain(..), &config, message);
                    fail_pending_requests(&mut pending, &config, message);
                    send_state(
                        &config.events,
                        &config,
                        LspServerState::Offline,
                        Some(message.to_owned()),
                    );
                    close_writer(&mut writer);
                    guard.terminate(Duration::from_millis(100));
                    return;
                }
            }
            recv(config.commands) -> command => {
                match command {
                    Ok(ServerCommand::Shutdown { ack, grace }) => {
                        fail_buffered_requests(buffered.drain(..), &config, "language server shut down");
                        perform_shutdown(
                            &mut writer,
                            &incoming_rx,
                            guard.as_mut(),
                            &mut pending,
                            grace,
                            &config,
                        );
                        let _ = ack.map(|ack| ack.send(()));
                        return;
                    }
                    Ok(command) => buffered.push(command),
                    Err(_) => {
                        fail_buffered_requests(buffered.drain(..), &config, "language server stopped");
                        perform_shutdown(
                            &mut writer,
                            &incoming_rx,
                            guard.as_mut(),
                            &mut pending,
                            Duration::from_millis(100),
                            &config,
                        );
                        return;
                    }
                }
            }
            recv(incoming_rx) -> message => {
                match message {
                    Ok(value) => {
                        if value.get("method").is_none()
                            && value.get("id").and_then(Value::as_u64) == Some(INITIALIZE_REQUEST_ID)
                        {
                            if let Some(error) = value.get("error") {
                                let message = format!("initialize failed: {}", error_message(error));
                                fail_buffered_requests(buffered.drain(..), &config, &message);
                                send_state(
                                    &config.events,
                                    &config,
                                    LspServerState::Offline,
                                    Some(message),
                                );
                                close_writer(&mut writer);
                                guard.terminate(Duration::from_millis(150));
                                return;
                            }
                            if let Some(w) = writer.as_mut()
                                && w.write_value(
                                    &notification("initialized", json!({})),
                                    WRITE_TIMEOUT,
                                )
                                .is_err()
                            {
                                let message = "failed to write initialized notification";
                                fail_buffered_requests(buffered.drain(..), &config, message);
                                send_state(
                                    &config.events,
                                    &config,
                                    LspServerState::Offline,
                                    Some(message.to_owned()),
                                );
                                close_writer(&mut writer);
                                guard.terminate(Duration::from_millis(100));
                                return;
                            }
                            ready = true;
                            send_state(&config.events, &config, LspServerState::Ready, None);
                        } else if let Some(w) = writer.as_mut()
                            && handle_incoming(
                                &value,
                                &config,
                                w,
                                &mut pending,
                                WRITE_TIMEOUT,
                            )
                            .is_err()
                        {
                            let message = "failed to write to language server";
                            fail_buffered_requests(buffered.drain(..), &config, message);
                            fail_pending_requests(&mut pending, &config, message);
                            send_state(
                                &config.events,
                                &config,
                                LspServerState::Offline,
                                Some(message.to_owned()),
                            );
                            close_writer(&mut writer);
                            guard.terminate(Duration::from_millis(100));
                            return;
                        }
                    }
                    Err(_) => {
                        let message = "language server closed stdout";
                        fail_buffered_requests(buffered.drain(..), &config, message);
                        fail_pending_requests(&mut pending, &config, message);
                        send_state(
                            &config.events,
                            &config,
                            LspServerState::Offline,
                            Some(message.to_owned()),
                        );
                        close_writer(&mut writer);
                        guard.terminate(Duration::from_millis(100));
                        return;
                    }
                }
            }
        }
    }

    let mut buffered = buffered.into_iter();
    while let Some(command) = buffered.next() {
        if handle_command(command, &mut writer, &mut pending, &config).is_err() {
            let message = "failed to write to language server";
            fail_buffered_requests(std::iter::from_fn(|| buffered.next()), &config, message);
            fail_pending_requests(&mut pending, &config, message);
            send_state(
                &config.events,
                &config,
                LspServerState::Offline,
                Some(message.to_owned()),
            );
            close_writer(&mut writer);
            guard.terminate(Duration::from_millis(100));
            return;
        }
    }

    loop {
        crossbeam_channel::select! {
            recv(tick) -> _ => {
                expire_pending_requests(&mut pending, &config, &mut writer);
            }
            recv(config.commands) -> command => {
                match command {
                    Ok(ServerCommand::Shutdown { ack, grace }) => {
                        perform_shutdown(
                            &mut writer,
                            &incoming_rx,
                            guard.as_mut(),
                            &mut pending,
                            grace,
                            &config,
                        );
                        if let Some(ack) = ack {
                            let _ = ack.send(());
                        }
                        return;
                    }
                    Ok(command) => {
                        if handle_command(command, &mut writer, &mut pending, &config).is_err() {
                            let message = "failed to write to language server";
                            fail_pending_requests(&mut pending, &config, message);
                            send_state(
                                &config.events,
                                &config,
                                LspServerState::Offline,
                                Some(message.to_owned()),
                            );
                            close_writer(&mut writer);
                            guard.terminate(Duration::from_millis(100));
                            return;
                        }
                    }
                    Err(_) => {
                        perform_shutdown(
                            &mut writer,
                            &incoming_rx,
                            guard.as_mut(),
                            &mut pending,
                            Duration::from_millis(200),
                            &config,
                        );
                        return;
                    }
                }
            }
            recv(incoming_rx) -> message => {
                match message {
                    Ok(value) => {
                        if let Some(w) = writer.as_mut()
                            && handle_incoming(
                                &value,
                                &config,
                                w,
                                &mut pending,
                                WRITE_TIMEOUT,
                            )
                            .is_err()
                        {
                            let message = "failed to write to language server";
                            fail_pending_requests(&mut pending, &config, message);
                            send_state(
                                &config.events,
                                &config,
                                LspServerState::Offline,
                                Some(message.to_owned()),
                            );
                            close_writer(&mut writer);
                            guard.terminate(Duration::from_millis(100));
                            return;
                        }
                    }
                    Err(_) => {
                        let message = "language server exited";
                        fail_pending_requests(&mut pending, &config, message);
                        send_state(
                            &config.events,
                            &config,
                            LspServerState::Offline,
                            Some(message.to_owned()),
                        );
                        close_writer(&mut writer);
                        guard.terminate(Duration::from_millis(100));
                        return;
                    }
                }
            }
        }
    }
}

impl ServerCommand {
    fn request_id(&self) -> Option<RequestId> {
        match self {
            Self::Definition { id, .. }
            | Self::Declaration { id, .. }
            | Self::Implementation { id, .. }
            | Self::TypeDefinition { id, .. }
            | Self::Hover { id, .. }
            | Self::Completion { id, .. }
            | Self::SignatureHelp { id, .. }
            | Self::PrepareRename { id, .. }
            | Self::Rename { id, .. }
            | Self::CodeAction { id, .. }
            | Self::Formatting { id, .. }
            | Self::RangeFormatting { id, .. }
            | Self::DocumentSymbol { id, .. }
            | Self::WorkspaceSymbol { id, .. }
            | Self::References { id, .. } => Some(*id),
            _ => None,
        }
    }
}

fn close_writer(writer: &mut Option<TimedWriter>) {
    if let Some(mut writer) = writer.take() {
        writer.close(Duration::from_millis(50));
    }
}

fn fail_pending_requests(
    pending: &mut HashMap<RequestId, PendingRequest>,
    config: &SupervisorConfig,
    message: &str,
) {
    for (request_id, _) in pending.drain() {
        emit_event(
            config,
            LspEvent::RequestError {
                request_id,
                message: message.to_owned(),
            },
        );
    }
}

fn fail_buffered_requests<I>(commands: I, config: &SupervisorConfig, message: &str)
where
    I: IntoIterator<Item = ServerCommand>,
{
    for command in commands {
        if let Some(request_id) = command.request_id() {
            emit_event(
                config,
                LspEvent::RequestError {
                    request_id,
                    message: message.to_owned(),
                },
            );
        }
    }
}

fn expire_pending_requests(
    pending: &mut HashMap<RequestId, PendingRequest>,
    config: &SupervisorConfig,
    writer: &mut Option<TimedWriter>,
) {
    let now = Instant::now();
    let expired: Vec<RequestId> = pending
        .iter()
        .filter(|(_, request)| now.duration_since(request.sent_at) >= config.request_timeout)
        .map(|(id, _)| *id)
        .collect();
    for id in expired {
        if pending.remove(&id).is_none() {
            continue;
        }
        if let Some(w) = writer.as_mut() {
            let _ = w.write_value(
                &notification("$/cancelRequest", json!({"id": id})),
                WRITE_TIMEOUT,
            );
        }
        emit_event(
            config,
            LspEvent::RequestError {
                request_id: id,
                message: "language server request timed out".to_owned(),
            },
        );
    }
}

fn handle_command(
    command: ServerCommand,
    writer: &mut Option<TimedWriter>,
    pending: &mut HashMap<RequestId, PendingRequest>,
    _config: &SupervisorConfig,
) -> std::io::Result<()> {
    let Some(w) = writer.as_mut() else {
        return Err(std::io::Error::new(
            std::io::ErrorKind::BrokenPipe,
            "language server stdin closed",
        ));
    };
    let mut send = |value: &Value| w.write_value(value, WRITE_TIMEOUT);
    match command {
        ServerCommand::Open {
            uri,
            language_id,
            version,
            text,
        } => send(&notification(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": language_id,
                    "version": version,
                    "text": text
                }
            }),
        )),
        ServerCommand::Change { uri, version, text } => send(&notification(
            "textDocument/didChange",
            json!({
                "textDocument": {"uri": uri, "version": version},
                "contentChanges": [{"text": text}]
            }),
        )),
        ServerCommand::Save { uri, text } => send(&notification(
            "textDocument/didSave",
            json!({"textDocument": {"uri": uri}, "text": text}),
        )),
        ServerCommand::Close { uri } => send(&notification(
            "textDocument/didClose",
            json!({"textDocument": {"uri": uri}}),
        )),
        ServerCommand::Definition { id, uri, position } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::Definition,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/definition",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character}
                }),
            ))
        }
        ServerCommand::Declaration { id, uri, position } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::Declaration,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/declaration",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character}
                }),
            ))
        }
        ServerCommand::Implementation { id, uri, position } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::Implementation,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/implementation",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character}
                }),
            ))
        }
        ServerCommand::TypeDefinition { id, uri, position } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::TypeDefinition,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/typeDefinition",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character}
                }),
            ))
        }
        ServerCommand::Hover { id, uri, position } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::Hover,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/hover",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character}
                }),
            ))
        }
        ServerCommand::Completion {
            id,
            uri,
            position,
            trigger_character,
        } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::Completion,
                    sent_at: Instant::now(),
                },
            );
            let context = match trigger_character {
                Some(character) => json!({"triggerKind": 2, "triggerCharacter": character}),
                None => json!({"triggerKind": 1}),
            };
            send(&request(
                id,
                "textDocument/completion",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character},
                    "context": context
                }),
            ))
        }
        ServerCommand::SignatureHelp { id, uri, position } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::SignatureHelp,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/signatureHelp",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character}
                }),
            ))
        }
        ServerCommand::PrepareRename { id, uri, position } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::PrepareRename,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/prepareRename",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character}
                }),
            ))
        }
        ServerCommand::Rename {
            id,
            uri,
            position,
            new_name,
        } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::Rename,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/rename",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character},
                    "newName": new_name
                }),
            ))
        }
        ServerCommand::CodeAction {
            id,
            uri,
            range,
            diagnostics,
        } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::CodeAction,
                    sent_at: Instant::now(),
                },
            );
            let diagnostics: Vec<Value> = diagnostics.iter().map(diagnostic_to_json).collect();
            send(&request(
                id,
                "textDocument/codeAction",
                json!({
                    "textDocument": {"uri": uri},
                    "range": {
                        "start": {"line": range.start.line, "character": range.start.character},
                        "end": {"line": range.end.line, "character": range.end.character}
                    },
                    "context": {
                        "diagnostics": diagnostics,
                        "triggerKind": 1
                    }
                }),
            ))
        }
        ServerCommand::Formatting { id, uri, options } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::Formatting,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/formatting",
                json!({"textDocument": {"uri": uri}, "options": options.to_json()}),
            ))
        }
        ServerCommand::RangeFormatting {
            id,
            uri,
            range,
            options,
        } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::RangeFormatting,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/rangeFormatting",
                json!({
                    "textDocument": {"uri": uri},
                    "range": {"start": {"line": range.start.line, "character": range.start.character}, "end": {"line": range.end.line, "character": range.end.character}},
                    "options": options.to_json()
                }),
            ))
        }
        ServerCommand::DocumentSymbol { id, uri } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::DocumentSymbol,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/documentSymbol",
                json!({"textDocument": {"uri": uri}}),
            ))
        }
        ServerCommand::WorkspaceSymbol { id, query } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::WorkspaceSymbol,
                    sent_at: Instant::now(),
                },
            );
            send(&request(id, "workspace/symbol", json!({"query": query})))
        }
        ServerCommand::References {
            id,
            uri,
            position,
            include_declaration,
        } => {
            pending.insert(
                id,
                PendingRequest {
                    method: PendingMethod::References,
                    sent_at: Instant::now(),
                },
            );
            send(&request(
                id,
                "textDocument/references",
                json!({
                    "textDocument": {"uri": uri},
                    "position": {"line": position.line, "character": position.character},
                    "context": {"includeDeclaration": include_declaration}
                }),
            ))
        }
        ServerCommand::Cancel { id } => {
            if pending.remove(&id).is_none() {
                return Ok(());
            }
            send(&notification("$/cancelRequest", json!({"id": id})))
        }
        ServerCommand::Shutdown { .. } => Ok(()),
    }
}

fn handle_incoming(
    value: &Value,
    config: &SupervisorConfig,
    writer: &mut TimedWriter,
    pending: &mut HashMap<RequestId, PendingRequest>,
    write_timeout: Duration,
) -> std::io::Result<()> {
    if let Some(method) = value.get("method").and_then(Value::as_str) {
        if method == "textDocument/publishDiagnostics"
            && let Some(params) = value.get("params")
            && let Some((path, diagnostics)) = parse_publish_diagnostics(params)
        {
            emit_event(config, LspEvent::Diagnostics { path, diagnostics });
        }
        if let Some(id) = value.get("id") {
            respond_to_server_request(
                method,
                id,
                value.get("params"),
                writer,
                config,
                write_timeout,
            )?;
        }
        return Ok(());
    }
    let Some(id) = value.get("id").and_then(Value::as_u64) else {
        return Ok(());
    };
    if id == SHUTDOWN_REQUEST_ID {
        return Ok(());
    }
    let Some(request) = pending.remove(&id) else {
        return Ok(());
    };
    let kind = request.method;
    if let Some(error) = value.get("error") {
        emit_event(
            config,
            LspEvent::RequestError {
                request_id: id,
                message: error_message(error),
            },
        );
        return Ok(());
    }
    let result = value.get("result").cloned().unwrap_or(Value::Null);
    match kind {
        PendingMethod::Definition => {
            let locations = parse_definition_result(&result);
            emit_event(
                config,
                LspEvent::DefinitionResult {
                    request_id: id,
                    locations,
                },
            );
        }
        PendingMethod::Declaration => {
            emit_navigation_result(config, id, NavigationKind::Declaration, &result);
        }
        PendingMethod::Implementation => {
            emit_navigation_result(config, id, NavigationKind::Implementation, &result);
        }
        PendingMethod::TypeDefinition => {
            emit_navigation_result(config, id, NavigationKind::TypeDefinition, &result);
        }
        PendingMethod::Hover => {
            let hover = parse_hover_result(&result);
            emit_event(
                config,
                LspEvent::HoverResult {
                    request_id: id,
                    hover,
                },
            );
        }
        PendingMethod::Completion => {
            let completion = parse_completion_result(&result);
            emit_event(
                config,
                LspEvent::CompletionResult {
                    request_id: id,
                    result: completion,
                },
            );
        }
        PendingMethod::SignatureHelp => {
            let help = parse_signature_help_result(&result);
            emit_event(
                config,
                LspEvent::SignatureHelpResult {
                    request_id: id,
                    help,
                },
            );
        }
        PendingMethod::PrepareRename => {
            let prepared = parse_prepare_rename_result(&result);
            emit_event(
                config,
                LspEvent::PrepareRenameResult {
                    request_id: id,
                    result: prepared,
                },
            );
        }
        PendingMethod::Rename => {
            if result.is_null() {
                emit_event(
                    config,
                    LspEvent::RenameResult {
                        request_id: id,
                        edit: None,
                    },
                );
            } else {
                match parse_workspace_edit_checked(&result) {
                    Ok(edit) => emit_event(
                        config,
                        LspEvent::RenameResult {
                            request_id: id,
                            edit: Some(edit),
                        },
                    ),
                    Err(error) => emit_event(
                        config,
                        LspEvent::RequestError {
                            request_id: id,
                            message: format!("invalid workspace edit: {error}"),
                        },
                    ),
                }
            }
        }
        PendingMethod::CodeAction => {
            let actions = parse_code_action_result(&result);
            emit_event(
                config,
                LspEvent::CodeActionResult {
                    request_id: id,
                    actions,
                },
            );
        }
        PendingMethod::Formatting => {
            let edits = parse_text_edits_result(&result);
            emit_event(
                config,
                LspEvent::FormattingResult {
                    request_id: id,
                    edits,
                },
            );
        }
        PendingMethod::RangeFormatting => {
            let edits = parse_text_edits_result(&result);
            emit_event(
                config,
                LspEvent::RangeFormattingResult {
                    request_id: id,
                    edits,
                },
            );
        }
        PendingMethod::DocumentSymbol => {
            let symbols = parse_document_symbol_result(&result);
            emit_event(
                config,
                LspEvent::DocumentSymbolsResult {
                    request_id: id,
                    symbols,
                },
            );
        }
        PendingMethod::WorkspaceSymbol => {
            let symbols = parse_workspace_symbols_result(&result);
            emit_event(
                config,
                LspEvent::WorkspaceSymbolsResult {
                    request_id: id,
                    symbols,
                },
            );
        }
        PendingMethod::References => {
            let locations = parse_references_result(&result);
            emit_event(
                config,
                LspEvent::ReferencesResult {
                    request_id: id,
                    locations,
                },
            );
        }
    }
    Ok(())
}

fn respond_to_server_request(
    method: &str,
    id: &Value,
    params: Option<&Value>,
    writer: &mut TimedWriter,
    config: &SupervisorConfig,
    write_timeout: Duration,
) -> std::io::Result<()> {
    let response = match method {
        "workspace/configuration" => {
            let count = params
                .and_then(|params| params.get("items"))
                .and_then(Value::as_array)
                .map(Vec::len)
                .unwrap_or(0)
                .min(MAX_CONFIGURATION_ITEMS);
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": vec![Value::Null; count],
            })
        }
        "client/registerCapability"
        | "client/unregisterCapability"
        | "window/workDoneProgress/create"
        | "window/showMessageRequest"
        | "workspace/workspaceFolders" => {
            json!({"jsonrpc": "2.0", "id": id, "result": Value::Null})
        }
        "workspace/applyEdit" => {
            json!({"jsonrpc": "2.0", "id": id, "result": {"applied": false}})
        }
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": format!("method not supported: {method}"),
            },
        }),
    };
    let _ = config;
    writer.write_control_value(&response, write_timeout)
}

fn perform_shutdown(
    writer: &mut Option<TimedWriter>,
    incoming: &CrossReceiver<Value>,
    guard: &mut dyn ServerGuard,
    pending: &mut HashMap<RequestId, PendingRequest>,
    grace: Duration,
    config: &SupervisorConfig,
) {
    let deadline = Instant::now() + grace;
    let remaining = || deadline.saturating_duration_since(Instant::now());
    if let Some(w) = writer.as_ref() {
        w.begin_shutdown();
    }

    let mut force_terminate = false;
    let mut shutdown_sent = false;
    if let Some(w) = writer.as_mut() {
        let timeout = remaining().min(WRITE_TIMEOUT);
        if timeout.is_zero() {
            force_terminate = true;
        } else {
            match w.write_control_value(
                &request(SHUTDOWN_REQUEST_ID, "shutdown", Value::Null),
                timeout,
            ) {
                Ok(()) => shutdown_sent = true,
                Err(_) => force_terminate = true,
            }
        }
    }

    if shutdown_sent && !force_terminate {
        // Reserve the tail of the grace period for the `exit` notification so
        // an unresponsive server still sees it inside the overall deadline.
        let reserve = (grace / 4).min(Duration::from_millis(50)).min(remaining());
        let response_deadline = Instant::now() + remaining().saturating_sub(reserve);
        loop {
            let wait = response_deadline.saturating_duration_since(Instant::now());
            if wait.is_zero() {
                break;
            }
            match incoming.recv_timeout(wait) {
                Ok(value) => {
                    if value.get("method").is_none()
                        && value.get("id").and_then(Value::as_u64) == Some(SHUTDOWN_REQUEST_ID)
                    {
                        break;
                    }
                    if let Some(w) = writer.as_mut() {
                        let write_timeout = response_deadline
                            .saturating_duration_since(Instant::now())
                            .min(WRITE_TIMEOUT);
                        if write_timeout.is_zero()
                            || handle_incoming(&value, config, w, pending, write_timeout).is_err()
                        {
                            break;
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) | Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    }

    if !force_terminate && let Some(w) = writer.as_mut() {
        let timeout = remaining().min(WRITE_TIMEOUT);
        if timeout.is_zero()
            || w.write_control_value(&notification("exit", Value::Null), timeout)
                .is_err()
        {
            force_terminate = true;
        }
    }

    if force_terminate {
        // Kill first so the child's end of stdin closes and unblocks any
        // writer-thread write; never spend extra budget on close/exit waits.
        if let Some(w) = writer.as_ref() {
            w.abort();
        }
        guard.terminate(Duration::ZERO);
        if let Some(w) = writer.take() {
            w.abort();
        }
    } else {
        if let Some(mut w) = writer.take() {
            let close_timeout = remaining().min(Duration::from_millis(50));
            w.close(close_timeout);
        }
        let terminate_grace = remaining().min(Duration::from_millis(300));
        guard.terminate(terminate_grace);
    }
    fail_pending_requests(pending, config, "language server shut down");
    send_state(&config.events, config, LspServerState::Offline, None);
}

/// Build an initial `initialize` request for tests or diagnostics.
pub fn initialize_params(root: &Path) -> Value {
    json!({
        "processId": Value::Null,
        "rootUri": path_to_file_uri(root),
        "capabilities": client_capabilities(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use serde_json::json;

    use crate::protocol::response;
    use crate::types::DiagnosticSeverity;
    use tokio::sync::mpsc::unbounded_channel;

    fn rust_mock_languages() -> LanguagesConfig {
        LanguagesConfig::parse(
            r#"
            [languages.rust]
            extensions = ["rs"]
            root_markers = ["Cargo.toml"]
            lsp = { cmd = "mock-lsp", args = [] }

            [languages.python]
            extensions = ["py"]
            root_markers = ["pyproject.toml"]
            lsp = { cmd = "mock-py", args = [] }
            "#,
        )
        .unwrap()
    }

    fn cpp_mock_languages() -> LanguagesConfig {
        LanguagesConfig::parse(
            r#"
            [languages.cpp]
            extensions = ["h", "cpp"]
            root_markers = ["compile_commands.json"]
            lsp = { cmd = "mock-cpp", args = [] }

            [languages.cpp.language_ids]
            h = "cpp"
            "#,
        )
        .unwrap()
    }

    fn wait_log<F>(log: &Arc<Mutex<Vec<Value>>>, predicate: F) -> Vec<Value>
    where
        F: Fn(&[Value]) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let logged = log.lock().unwrap().clone();
            if predicate(&logged) {
                return logged;
            }
            assert!(Instant::now() < deadline, "timed out waiting for LSP log");
            thread::sleep(Duration::from_millis(10));
        }
    }

    fn did_open_language_id<'a>(logged: &'a [Value], uri: &str) -> Option<&'a str> {
        logged.iter().find_map(|entry| {
            if entry.get("method").and_then(Value::as_str) != Some("textDocument/didOpen") {
                return None;
            }
            let document = &entry["params"]["textDocument"];
            (document["uri"].as_str() == Some(uri))
                .then(|| document["languageId"].as_str())
                .flatten()
        })
    }

    fn wait_event<F>(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<LspEvent>,
        mut predicate: F,
    ) -> LspEvent
    where
        F: FnMut(&LspEvent) -> bool,
    {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            match rx.try_recv() {
                Ok(event) if predicate(&event) => return event,
                Ok(_) => {}
                Err(_) => {
                    assert!(Instant::now() < deadline, "timed out waiting for LSP event");
                    thread::sleep(Duration::from_millis(10));
                }
            }
        }
    }

    fn mock_server(
        log: Arc<Mutex<Vec<Value>>>,
        diagnostics_payload: Value,
        definition_result: Value,
        hover_result: Value,
    ) -> MockHandler {
        Arc::new(move |conn: crate::transport::MockServerConn| {
            let mut opened = false;
            while let Some(message) = conn.recv() {
                if let Ok(mut guard) = log.lock() {
                    guard.push(message.clone());
                }
                let method = message.get("method").and_then(Value::as_str).unwrap_or("");
                let id = message.get("id").cloned();
                match method {
                    "initialize" => {
                        if let Some(id) = id {
                            conn.send(response(
                                id,
                                json!({
                                    "capabilities": {
                                        "textDocumentSync": 1,
                                        "definitionProvider": true,
                                        "hoverProvider": true
                                    }
                                }),
                            ));
                        }
                    }
                    "initialized" => {}
                    "textDocument/didOpen" => {
                        if !opened {
                            opened = true;
                            conn.send(notification(
                                "textDocument/publishDiagnostics",
                                diagnostics_payload.clone(),
                            ));
                        }
                    }
                    "textDocument/definition" => {
                        if let Some(id) = id {
                            conn.send(response(id, definition_result.clone()));
                        }
                    }
                    "textDocument/hover" => {
                        if let Some(id) = id {
                            conn.send(response(id, hover_result.clone()));
                        }
                    }
                    "shutdown" => {
                        if let Some(id) = id {
                            conn.send(response(id, Value::Null));
                        }
                    }
                    "exit" => return,
                    _ => {}
                }
            }
        })
    }

    #[test]
    fn manager_lazy_starts_syncs_docs_and_handles_diagnostics_definition_hover_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let diagnostics_path = path_to_file_uri(&file);
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            mock_server(
                log.clone(),
                json!({
                    "uri": diagnostics_path,
                    "diagnostics": [{
                        "range": {"start": {"line": 0, "character": 3}, "end": {"line": 0, "character": 7}},
                        "severity": 1,
                        "message": "mock error"
                    }]
                }),
                json!({
                    "uri": path_to_file_uri(&root.join("src/other.rs")),
                    "range": {"start": {"line": 4, "character": 2}, "end": {"line": 4, "character": 5}}
                }),
                json!({"contents": {"kind": "markdown", "value": "fn main()"}}),
            ),
        );

        // No server is started before a Rust file is opened.
        assert!(manager.servers.is_empty());
        manager.document_opened(&file, "fn main() {}\n");
        assert_eq!(manager.servers.len(), 1);
        let status = manager.status_for_path(&file).unwrap();
        assert_eq!(status.server, "mock-lsp");
        assert_eq!(status.language, "rust");
        assert!(matches!(
            status.state,
            LspServerState::Starting | LspServerState::Ready
        ));

        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let diag_event = wait_event(&mut events_rx, |event| {
            matches!(event, LspEvent::Diagnostics { .. })
        });
        match diag_event {
            LspEvent::Diagnostics { path, diagnostics } => {
                assert_eq!(normalize_path_key(&path), normalize_path_key(&file));
                assert_eq!(diagnostics.len(), 1);
                assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
                assert_eq!(diagnostics[0].message, "mock error");
            }
            _ => unreachable!(),
        }
        let current_instance = manager
            .servers
            .values()
            .next()
            .map(|entry| entry.instance)
            .expect("server entry");
        manager.apply_event(&LspEvent::ServerState {
            language: "rust".to_owned(),
            server: "mock-lsp".to_owned(),
            root: root.clone(),
            state: LspServerState::Ready,
            message: None,
            instance: current_instance,
        });
        assert_eq!(
            manager.status_for_path(&file).unwrap().state,
            LspServerState::Ready
        );

        // didOpen was sent with version 1 and full text; didChange bumps version.
        manager.document_changed(&file, "fn main() { println!(\"hi\"); }\n");
        manager.document_changed(&file, "fn main() { println!(\"hi\"); }\n");
        manager.document_saved(&file, "fn main() { println!(\"hi\"); }\n");

        let definition_id = manager
            .definition(
                &file,
                LspPosition {
                    line: 0,
                    character: 3,
                },
            )
            .expect("definition request sent");
        let definition_event = wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::DefinitionResult { request_id, .. } if *request_id == definition_id
            )
        });
        match definition_event {
            LspEvent::DefinitionResult { locations, .. } => {
                assert_eq!(locations.len(), 1);
                assert!(locations[0].path.ends_with("other.rs"));
                assert_eq!(locations[0].range.start.line, 4);
            }
            _ => unreachable!(),
        }

        let hover_id = manager
            .hover(
                &file,
                LspPosition {
                    line: 0,
                    character: 4,
                },
            )
            .expect("hover request sent");
        let hover_event = wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::HoverResult { request_id, .. } if *request_id == hover_id
            )
        });
        match hover_event {
            LspEvent::HoverResult { hover, .. } => {
                assert_eq!(hover.unwrap().contents, "fn main()");
            }
            _ => unreachable!(),
        }

        manager.document_closed(&file);
        assert!(manager.status_for_path(&file).is_none());
        manager.shutdown_blocking(Duration::from_millis(800));

        let logged = log.lock().unwrap().clone();
        let methods: Vec<&str> = logged
            .iter()
            .filter_map(|entry| entry.get("method").and_then(Value::as_str))
            .collect();
        let did_open = logged
            .iter()
            .find(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didOpen")
            })
            .unwrap();
        assert_eq!(did_open["params"]["textDocument"]["version"], 1);
        assert_eq!(did_open["params"]["textDocument"]["languageId"], "rust");
        assert_eq!(did_open["params"]["textDocument"]["text"], "fn main() {}\n");

        let changes: Vec<&Value> = logged
            .iter()
            .filter(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didChange")
            })
            .collect();
        assert_eq!(changes.len(), 1, "duplicate identical change is skipped");
        assert_eq!(changes[0]["params"]["textDocument"]["version"], 2);
        assert_eq!(
            changes[0]["params"]["contentChanges"][0]["text"],
            "fn main() { println!(\"hi\"); }\n"
        );
        assert!(methods.contains(&"textDocument/didSave"));
        assert!(methods.contains(&"textDocument/didClose"));
        assert!(methods.contains(&"shutdown"));
        assert!(methods.contains(&"exit"));
        assert!(methods.contains(&"textDocument/definition"));
        assert!(methods.contains(&"textDocument/hover"));

        let initialize = logged
            .iter()
            .find(|entry| entry.get("method").and_then(Value::as_str) == Some("initialize"))
            .expect("initialize request logged");
        let capabilities = &initialize["params"]["capabilities"];
        assert_eq!(
            capabilities["textDocument"]["documentSymbol"]["hierarchicalDocumentSymbolSupport"],
            true
        );
        assert_eq!(capabilities["textDocument"]["formatting"], json!({}));
        assert_eq!(capabilities["textDocument"]["rangeFormatting"], json!({}));
        assert_eq!(capabilities["textDocument"]["references"], json!({}));
        assert_eq!(
            capabilities["textDocument"]["definition"]["linkSupport"],
            true
        );
        assert_eq!(
            capabilities["textDocument"]["declaration"]["linkSupport"],
            true
        );
        assert_eq!(
            capabilities["textDocument"]["implementation"]["linkSupport"],
            true
        );
        assert_eq!(
            capabilities["textDocument"]["typeDefinition"]["linkSupport"],
            true
        );
        assert_eq!(capabilities["workspace"]["symbol"], json!({}));
        let params = initialize_params(&root);
        assert_eq!(
            params["capabilities"], *capabilities,
            "initialize_params must share client_capabilities with the live request"
        );
    }

    #[test]
    fn reuses_servers_per_root_and_language_and_detects_nested_roots() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("workspace");
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(root.join("src/b.rs"), "fn b() {}\n").unwrap();
        std::fs::create_dir_all(root.join("nested/src")).unwrap();
        std::fs::write(root.join("nested/Cargo.toml"), "[package]\nname = \"b\"\n").unwrap();
        std::fs::write(root.join("nested/src/lib.rs"), "pub fn c() {}\n").unwrap();

        let (events_tx, _events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        let log = Arc::new(Mutex::new(Vec::new()));
        manager.register_mock_server(
            "mock-lsp",
            mock_server(
                log.clone(),
                json!({"uri": "file:///none", "diagnostics": []}),
                Value::Null,
                Value::Null,
            ),
        );

        manager.document_opened(&root.join("src/a.rs"), "fn a() {}\n");
        manager.document_opened(&root.join("src/b.rs"), "fn b() {}\n");
        assert_eq!(
            manager.servers.len(),
            1,
            "same root + language reuses one server"
        );
        manager.document_opened(&root.join("nested/src/lib.rs"), "pub fn c() {}\n");
        assert_eq!(
            manager.servers.len(),
            2,
            "nested Cargo.toml starts a root-scoped server"
        );
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn missing_binary_marks_offline_without_spawning_and_is_retry_free() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"a\"\n").unwrap();
        std::fs::write(root.join("main.rs"), "fn main() {}\n").unwrap();
        let languages = LanguagesConfig::parse(
            r#"
            [languages.rust]
            lsp = { cmd = "kurode-definitely-missing-lsp-binary-xyz", args = [] }
            "#,
        )
        .unwrap();
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), languages, events_tx);
        manager.document_opened(&root.join("main.rs"), "fn main() {}\n");
        assert_eq!(manager.servers.len(), 1);
        let status = manager.status_for_path(&root.join("main.rs")).unwrap();
        assert_eq!(status.state, LspServerState::Offline);
        assert_eq!(status.server, "kurode-definitely-missing-lsp-binary-xyz");
        let event = wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Offline,
                    ..
                }
            )
        });
        match event {
            LspEvent::ServerState {
                root: event_root, ..
            } => {
                assert_eq!(normalize_path_key(&event_root), normalize_path_key(&root));
            }
            _ => unreachable!(),
        }
        // Requests against an offline server are dropped quietly.
        assert!(
            manager
                .hover(
                    &root.join("main.rs"),
                    LspPosition {
                        line: 0,
                        character: 0
                    }
                )
                .is_none()
        );
    }

    #[test]
    fn python_falls_back_to_second_candidate_and_tracks_shutdown_flag() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::create_dir_all(root.join("pkg")).unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname=\"demo\"\n").unwrap();
        let file = root.join("pkg/app.py");
        std::fs::write(&file, "print('hello')\n").unwrap();
        let languages = LanguagesConfig::parse(
            r#"
            [languages.python]
            lsp = { cmd = "kurode-missing-basedpyright-xyz", args = ["--stdio"] }
            fallbacks = [{ cmd = "mock-py", args = ["--stdio"] }]
            "#,
        )
        .unwrap();
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), languages, events_tx);
        let shutdown_seen = Arc::new(AtomicBool::new(false));
        let flag = shutdown_seen.clone();
        manager.register_mock_server(
            "mock-py",
            Arc::new(move |conn| {
                while let Some(message) = conn.recv() {
                    let method = message.get("method").and_then(Value::as_str).unwrap_or("");
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "shutdown" => {
                            flag.store(true, Ordering::Relaxed);
                            if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );
        manager.document_opened(&file, "print('hello')\n");
        let status = manager.status_for_path(&file).unwrap();
        assert_eq!(status.server, "mock-py");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        manager.shutdown_blocking(Duration::from_millis(800));
        assert!(shutdown_seen.load(Ordering::Relaxed));
    }

    #[test]
    fn find_root_stops_at_workspace_boundary() {
        let temp = tempfile::tempdir().unwrap();
        let outer = temp.path();
        std::fs::write(outer.join("package.json"), "{\"name\":\"outer\"}\n").unwrap();
        let workspace = outer.join("workspace");
        std::fs::create_dir_all(workspace.join("src")).unwrap();
        let file = workspace.join("src/index.ts");
        std::fs::write(&file, "export const x = 1;\n").unwrap();

        let root = find_root_for_path(
            &file,
            &["package.json".to_owned(), "tsconfig.json".to_owned()],
            &workspace,
        );
        assert_eq!(normalize_path_key(&root), normalize_path_key(&workspace));
    }

    #[test]
    fn restart_for_path_restarts_server_and_reopens_documents() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            mock_server(
                log.clone(),
                json!({"uri": "file:///none", "diagnostics": []}),
                Value::Null,
                Value::Null,
            ),
        );

        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });

        let docs = vec![(file.clone(), "fn main() { let _x = 1; }\n".to_owned())];
        let status = manager.restart_for_path(&file, &docs).unwrap();
        assert_eq!(status.server, "mock-lsp");

        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        manager.shutdown_blocking(Duration::from_millis(800));

        let logged = log.lock().unwrap().clone();
        let inits: Vec<&Value> = logged
            .iter()
            .filter(|entry| entry.get("method").and_then(Value::as_str) == Some("initialize"))
            .collect();
        assert_eq!(inits.len(), 2, "expected fresh initialize on restart");
        assert_eq!(inits[0]["params"]["processId"], std::process::id());
        let did_opens = logged
            .iter()
            .filter(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/didOpen")
            })
            .count();
        assert_eq!(did_opens, 2, "expected didOpen re-sent after restart");
    }

    #[test]
    fn document_opened_with_language_id_overrides_and_defaults_to_mapping() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let default_file = root.join("plain.h");
        let override_file = root.join("forced.h");
        std::fs::write(
            &default_file,
            "int f();
",
        )
        .unwrap();
        std::fs::write(
            &override_file,
            "int g();
",
        )
        .unwrap();

        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, _events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), cpp_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-cpp",
            mock_server(
                log.clone(),
                json!({"uri": "file:///none", "diagnostics": []}),
                Value::Null,
                Value::Null,
            ),
        );

        let default_uri = path_to_file_uri(&default_file);
        manager.document_opened(
            &default_file,
            "int f();
",
        );
        let logged = wait_log(&log, |logged| {
            did_open_language_id(logged, &default_uri).is_some()
        });
        assert_eq!(
            did_open_language_id(&logged, &default_uri),
            Some("cpp"),
            "default .h didOpen keeps the configured mapping"
        );

        let override_uri = path_to_file_uri(&override_file);
        manager.document_opened_with_language_id(
            &override_file,
            "int g();
",
            Some("c"),
        );
        let logged = wait_log(&log, |logged| {
            did_open_language_id(logged, &override_uri).is_some()
        });
        assert_eq!(
            did_open_language_id(&logged, &override_uri),
            Some("c"),
            "explicit languageId override is sent in didOpen"
        );

        manager.shutdown_blocking(Duration::from_millis(800));
    }

    #[test]
    fn restart_for_path_preserves_language_id_override() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let file = root.join("header.h");
        let untracked = root.join("untracked.h");
        std::fs::write(
            &file,
            "int f();
",
        )
        .unwrap();
        std::fs::write(
            &untracked,
            "int g();
",
        )
        .unwrap();

        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, _events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), cpp_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-cpp",
            mock_server(
                log.clone(),
                json!({"uri": "file:///none", "diagnostics": []}),
                Value::Null,
                Value::Null,
            ),
        );

        let uri = path_to_file_uri(&file);
        manager.document_opened_with_language_id(
            &file,
            "int f();
",
            Some("c"),
        );
        wait_log(&log, |logged| did_open_language_id(logged, &uri).is_some());

        let docs = vec![
            (
                file.clone(),
                "int f() { return 1; }
"
                .to_owned(),
            ),
            (
                untracked.clone(),
                "int g() { return 2; }
"
                .to_owned(),
            ),
        ];
        manager.restart_for_path(&file, &docs).unwrap();

        let untracked_uri = path_to_file_uri(&untracked);
        let logged = wait_log(&log, |logged| {
            let opens = logged
                .iter()
                .filter(|entry| {
                    entry.get("method").and_then(Value::as_str) == Some("textDocument/didOpen")
                })
                .count();
            opens >= 3 && did_open_language_id(logged, &untracked_uri).is_some()
        });
        let reopened_ids: Vec<&str> = logged
            .iter()
            .filter_map(|entry| {
                if entry.get("method").and_then(Value::as_str) != Some("textDocument/didOpen") {
                    return None;
                }
                let document = &entry["params"]["textDocument"];
                (document["uri"].as_str() == Some(uri.as_str()))
                    .then(|| document["languageId"].as_str())
                    .flatten()
            })
            .collect();
        assert_eq!(reopened_ids, vec!["c", "c"]);
        assert_eq!(
            did_open_language_id(&logged, &untracked_uri),
            Some("cpp"),
            "documents without a stored languageId fall back to the default mapping"
        );

        manager.shutdown_blocking(Duration::from_millis(800));
    }

    #[test]
    fn request_timeout_and_cancel_notification_work() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]
name = \"demo\"
",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(
            &file,
            "fn main() {}
",
        )
        .unwrap();

        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let log_clone = log.clone();
        let handler: MockHandler = Arc::new(move |conn: crate::transport::MockServerConn| {
            while let Some(message) = conn.recv() {
                if let Ok(mut guard) = log_clone.lock() {
                    guard.push(message.clone());
                }
                let method = message.get("method").and_then(Value::as_str).unwrap_or("");
                let id = message.get("id").cloned();
                match method {
                    "initialize" => {
                        if let Some(id) = id {
                            conn.send(response(
                                id,
                                json!({
                                    "capabilities": {
                                        "textDocumentSync": 1,
                                        "definitionProvider": true,
                                        "hoverProvider": true
                                    }
                                }),
                            ));
                        }
                    }
                    "shutdown" => {
                        if let Some(id) = id {
                            conn.send(response(id, Value::Null));
                        }
                    }
                    "exit" => return,
                    // definition/hover are deliberately never answered.
                    _ => {}
                }
            }
        });

        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.request_timeout = Duration::from_millis(150);
        manager.register_mock_server("mock-lsp", handler);
        manager.document_opened(
            &file,
            "fn main() {}
",
        );
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });

        let position = LspPosition {
            line: 0,
            character: 3,
        };
        let hover_id = manager.hover(&file, position).expect("hover sent");
        match wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::RequestError { request_id, .. } if *request_id == hover_id
            )
        }) {
            LspEvent::RequestError { message, .. } => {
                assert!(message.contains("timed out"), "{message}");
            }
            _ => unreachable!(),
        }
        manager.complete_request(hover_id);

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let cancelled = log.lock().unwrap().iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("$/cancelRequest")
                    && entry["params"]["id"].as_u64() == Some(hover_id)
            });
            if cancelled {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timeout cancel notification not sent"
            );
            thread::sleep(Duration::from_millis(10));
        }

        let definition_id = manager
            .definition(&file, position)
            .expect("definition sent");
        manager.cancel_request(definition_id);
        manager.cancel_request(definition_id);
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let cancelled = log.lock().unwrap().iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("$/cancelRequest")
                    && entry["params"]["id"].as_u64() == Some(definition_id)
            });
            if cancelled {
                break;
            }
            assert!(Instant::now() < deadline, "cancel notification not sent");
            thread::sleep(Duration::from_millis(10));
        }
        thread::sleep(Duration::from_millis(80));
        let logged = log.lock().unwrap().clone();
        let cancel_count = |id: RequestId| {
            logged
                .iter()
                .filter(|entry| {
                    entry.get("method").and_then(Value::as_str) == Some("$/cancelRequest")
                        && entry["params"]["id"].as_u64() == Some(id)
                })
                .count()
        };
        assert_eq!(cancel_count(hover_id), 1, "timeout cancels exactly once");
        assert_eq!(
            cancel_count(definition_id),
            1,
            "duplicate cancel_request sends one notification"
        );
        manager.shutdown_blocking(Duration::from_millis(800));
    }

    #[test]
    fn stale_offline_event_from_previous_instance_is_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(
            root.join("Cargo.toml"),
            "[package]
name = \"demo\"
",
        )
        .unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(
            &file,
            "fn main() {}
",
        )
        .unwrap();
        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            mock_server(
                log,
                json!({"uri": "file:///none", "diagnostics": []}),
                Value::Null,
                Value::Null,
            ),
        );
        manager.document_opened(
            &file,
            "fn main() {}
",
        );
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let old_instance = manager.servers.values().next().expect("old entry").instance;

        let docs = vec![(
            file.clone(),
            "fn main() { let _x = 1; }
"
            .to_owned(),
        )];
        manager.restart_for_path(&file, &docs).unwrap();
        let new_instance = manager.servers.values().next().expect("new entry").instance;
        assert_ne!(old_instance, new_instance);

        // The previous supervisor's Offline arrives after restart; it must
        // not tear down the freshly spawned server.
        manager.apply_event(&LspEvent::ServerState {
            language: "rust".to_owned(),
            server: "mock-lsp".to_owned(),
            root: root.clone(),
            state: LspServerState::Offline,
            message: None,
            instance: old_instance,
        });
        let entry = manager.servers.values().next().expect("new entry");
        assert_eq!(entry.instance, new_instance);
        assert_ne!(entry.state, LspServerState::Offline);
        assert!(
            entry.tx.is_some(),
            "new server command channel must survive"
        );

        // Events from the current instance are still honored.
        manager.apply_event(&LspEvent::ServerState {
            language: "rust".to_owned(),
            server: "mock-lsp".to_owned(),
            root: root.clone(),
            state: LspServerState::Offline,
            message: None,
            instance: new_instance,
        });
        let entry = manager.servers.values().next().expect("new entry");
        assert_eq!(entry.state, LspServerState::Offline);
        assert!(entry.tx.is_none());
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn manager_requests_completion_signature_rename_and_code_actions() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() { foo(); }\n").unwrap();
        let uri = path_to_file_uri(&file);
        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_log = log.clone();
        let handler_uri = uri.clone();

        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn| {
                while let Some(message) = conn.recv() {
                    if let Ok(mut guard) = handler_log.lock() {
                        guard.push(message.clone());
                    }
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!({
                                        "capabilities": {
                                            "completionProvider": {},
                                            "signatureHelpProvider": {},
                                            "renameProvider": {"prepareProvider": true},
                                            "codeActionProvider": true
                                        }
                                    }),
                                ));
                            }
                        }
                        "textDocument/completion" => {
                            if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!({
                                        "isIncomplete": true,
                                        "items": [
                                            {
                                                "label": "alpha",
                                                "kind": 3,
                                                "insertText": "alpha(${1:x})",
                                                "insertTextFormat": 2
                                            },
                                            {"label": "beta", "kind": 6}
                                        ]
                                    }),
                                ));
                            }
                        }
                        "textDocument/signatureHelp" => {
                            if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!({
                                        "signatures": [{
                                            "label": "fn f(a: i32, b: i32)",
                                            "parameters": [{"label": "a: i32"}, {"label": "b: i32"}]
                                        }],
                                        "activeSignature": 0,
                                        "activeParameter": 1
                                    }),
                                ));
                            }
                        }
                        "textDocument/prepareRename" => {
                            if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!({
                                        "range": {
                                            "start": {"line": 0, "character": 12},
                                            "end": {"line": 0, "character": 15}
                                        },
                                        "placeholder": "foo"
                                    }),
                                ));
                            }
                        }
                        "textDocument/rename" => {
                            if let Some(id) = id {
                                let mut changes = serde_json::Map::new();
                                changes.insert(
                                    handler_uri.clone(),
                                    json!([{
                                        "range": {
                                            "start": {"line": 0, "character": 12},
                                            "end": {"line": 0, "character": 15}
                                        },
                                        "newText": "bar"
                                    }]),
                                );
                                conn.send(response(id, json!({"changes": changes})));
                            }
                        }
                        "textDocument/codeAction" => {
                            if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!([{
                                        "title": "Fix it",
                                        "kind": "quickfix",
                                        "isPreferred": true,
                                        "edit": {
                                            "documentChanges": [{
                                                "textDocument": {"uri": handler_uri.clone()},
                                                "edits": [{
                                                    "range": {
                                                        "start": {"line": 0, "character": 12},
                                                        "end": {"line": 0, "character": 15}
                                                    },
                                                    "newText": "fixed"
                                                }]
                                            }]
                                        }
                                    }]),
                                ));
                            }
                        }
                        "shutdown" => {
                            if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );

        manager.document_opened(&file, "fn main() { foo(); }\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });

        let position = LspPosition {
            line: 0,
            character: 12,
        };
        let completion_id = manager
            .completion(&file, position, Some("."))
            .expect("completion sent");
        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::CompletionResult { request_id, .. } if *request_id == completion_id),
        ) {
            LspEvent::CompletionResult { result, .. } => {
                assert!(result.is_incomplete);
                assert_eq!(result.items.len(), 2);
                assert_eq!(result.items[0].label, "alpha");
                assert_eq!(result.items[1].kind, crate::types::CompletionKind::Variable);
            }
            _ => unreachable!(),
        }

        let signature_id = manager
            .signature_help(&file, position)
            .expect("signature help sent");
        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::SignatureHelpResult { request_id, .. } if *request_id == signature_id),
        ) {
            LspEvent::SignatureHelpResult { help, .. } => {
                let help = help.unwrap();
                assert_eq!(help.active_parameter, Some(1));
                assert_eq!(help.signatures[0].parameters[1].label, "b: i32");
            }
            _ => unreachable!(),
        }

        let prepare_id = manager
            .prepare_rename(&file, position)
            .expect("prepareRename sent");
        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::PrepareRenameResult { request_id, .. } if *request_id == prepare_id),
        ) {
            LspEvent::PrepareRenameResult { result, .. } => {
                let result = result.unwrap();
                assert_eq!(result.placeholder.as_deref(), Some("foo"));
                assert_eq!(result.range.unwrap().start.character, 12);
            }
            _ => unreachable!(),
        }

        let rename_id = manager.rename(&file, position, "bar").expect("rename sent");
        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::RenameResult { request_id, .. } if *request_id == rename_id),
        ) {
            LspEvent::RenameResult { edit, .. } => {
                let edit = edit.unwrap();
                assert_eq!(edit.edits.len(), 1);
                assert_eq!(edit.edits[0].edits[0].new_text, "bar");
            }
            _ => unreachable!(),
        }

        let actions_id = manager
            .code_actions(
                &file,
                LspRange {
                    start: position,
                    end: LspPosition {
                        line: 0,
                        character: 15,
                    },
                },
                &[LspDiagnostic {
                    range: LspRange {
                        start: position,
                        end: LspPosition {
                            line: 0,
                            character: 15,
                        },
                    },
                    severity: DiagnosticSeverity::Error,
                    message: "unknown foo".to_owned(),
                    source: Some("rustc".to_owned()),
                    code: None,
                }],
            )
            .expect("code action sent");
        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::CodeActionResult { request_id, .. } if *request_id == actions_id),
        ) {
            LspEvent::CodeActionResult { actions, .. } => {
                assert_eq!(actions.len(), 1);
                assert_eq!(actions[0].title, "Fix it");
                assert_eq!(actions[0].kind.as_deref(), Some("quickfix"));
                assert!(actions[0].is_preferred);
                assert!(actions[0].edit.is_some());
            }
            _ => unreachable!(),
        }

        let entries = log.lock().unwrap().clone();
        let completion = entries
            .iter()
            .find(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/completion")
            })
            .unwrap();
        assert_eq!(completion["params"]["context"]["triggerKind"], 2);
        assert_eq!(completion["params"]["context"]["triggerCharacter"], ".");
        let rename = entries
            .iter()
            .find(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/rename")
            })
            .unwrap();
        assert_eq!(rename["params"]["newName"], "bar");
        let action = entries
            .iter()
            .find(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("textDocument/codeAction")
            })
            .unwrap();
        assert_eq!(
            action["params"]["context"]["diagnostics"][0]["message"],
            "unknown foo"
        );
        assert!(entries.iter().any(|entry| {
            entry.get("method").and_then(Value::as_str) == Some("textDocument/prepareRename")
        }));
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn initialize_timeout_marks_offline_and_fails_buffered_requests() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.request_timeout = Duration::from_millis(150);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(
                |conn: crate::transport::MockServerConn| {
                    while conn.recv().is_some() {}
                },
            ),
        );
        manager.document_opened(&file, "fn main() {}\n");
        let hover_id = manager
            .hover(
                &file,
                LspPosition {
                    line: 0,
                    character: 3,
                },
            )
            .expect("hover queued while initializing");

        let error_event = wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::RequestError { request_id, .. } if *request_id == hover_id),
        );
        match error_event {
            LspEvent::RequestError { message, .. } => {
                assert!(message.contains("initialize timed out"), "{message}");
            }
            _ => unreachable!(),
        }
        let offline_event = wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Offline,
                    ..
                }
            )
        });
        match &offline_event {
            LspEvent::ServerState { message, .. } => {
                assert!(
                    message
                        .as_deref()
                        .is_some_and(|message| message.contains("initialize timed out")),
                    "{message:?}"
                );
            }
            _ => unreachable!(),
        }
        manager.apply_event(&offline_event);
        assert_eq!(
            manager.status_for_path(&file).unwrap().state,
            LspServerState::Offline
        );
        manager.complete_request(hover_id);
        assert!(manager.request_servers.is_empty());
    }

    #[test]
    fn server_exit_fails_pending_requests() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(|conn: crate::transport::MockServerConn| {
                while let Some(message) = conn.recv() {
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "textDocument/hover" => return,
                        "shutdown" => {
                            if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });

        let hover_id = manager
            .hover(
                &file,
                LspPosition {
                    line: 0,
                    character: 3,
                },
            )
            .expect("hover sent");
        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::RequestError { request_id, .. } if *request_id == hover_id),
        ) {
            LspEvent::RequestError { message, .. } => {
                assert!(
                    message.contains("exited") || message.contains("closed"),
                    "{message}"
                );
            }
            _ => unreachable!(),
        }
        let offline_event = wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Offline,
                    ..
                }
            )
        });
        manager.apply_event(&offline_event);
        manager.complete_request(hover_id);
        assert_eq!(
            manager.status_for_path(&file).unwrap().state,
            LspServerState::Offline
        );
    }

    #[test]
    fn restart_drops_stale_instance_diagnostics_and_results() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let uri = path_to_file_uri(&file);

        let calls = Arc::new(AtomicUsize::new(0));
        let stale_hover_id: Arc<Mutex<Option<u64>>> = Arc::new(Mutex::new(None));
        let handler_calls = calls.clone();
        let handler_hover_id = stale_hover_id.clone();
        let handler_uri = uri.clone();
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn| {
                let instance = handler_calls.fetch_add(1, Ordering::SeqCst);
                while let Some(message) = conn.recv() {
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "textDocument/didOpen" => {
                            if instance > 0 {
                                conn.send(notification(
                                    "textDocument/publishDiagnostics",
                                    json!({
                                        "uri": handler_uri,
                                        "diagnostics": [{
                                            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                                            "severity": 1,
                                            "message": "fresh"
                                        }]
                                    }),
                                ));
                            }
                        }
                        "textDocument/hover" => {
                            if instance == 0 {
                                if let Some(id) = id {
                                    *handler_hover_id.lock().unwrap() = id.as_u64();
                                }
                            } else if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!({"contents": {"kind": "plaintext", "value": "fresh hover"}}),
                                ));
                            }
                        }
                        "shutdown" => {
                            if instance == 0 {
                                if let Some(id) = handler_hover_id.lock().unwrap().take() {
                                    conn.send(response(
                                        json!(id),
                                        json!({"contents": {"kind": "plaintext", "value": "stale hover"}}),
                                    ));
                                }
                                conn.send(notification(
                                    "textDocument/publishDiagnostics",
                                    json!({
                                        "uri": handler_uri,
                                        "diagnostics": [{
                                            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}},
                                            "severity": 1,
                                            "message": "stale"
                                        }]
                                    }),
                                ));
                            }
                            if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );

        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let stale_request_id = manager
            .hover(
                &file,
                LspPosition {
                    line: 0,
                    character: 3,
                },
            )
            .expect("old hover sent");
        let docs = vec![(file.clone(), "fn main() {}\n".to_owned())];
        manager.restart_for_path(&file, &docs).unwrap();

        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::RequestError { request_id, .. } if *request_id == stale_request_id),
        ) {
            LspEvent::RequestError { message, .. } => {
                assert!(message.contains("restarted"), "{message}");
            }
            _ => unreachable!(),
        }
        wait_event(&mut events_rx, |event| {
            matches!(event, LspEvent::Diagnostics { diagnostics, .. }
                if diagnostics.iter().any(|diagnostic| diagnostic.message == "fresh"))
        });

        thread::sleep(Duration::from_millis(120));
        while let Ok(event) = events_rx.try_recv() {
            match event {
                LspEvent::Diagnostics { diagnostics, .. } => {
                    assert!(
                        diagnostics
                            .iter()
                            .all(|diagnostic| diagnostic.message != "stale"),
                        "stale diagnostics from previous instance leaked"
                    );
                }
                LspEvent::HoverResult { request_id, .. } => {
                    assert_ne!(
                        request_id, stale_request_id,
                        "stale hover result from previous instance leaked"
                    );
                }
                _ => {}
            }
        }
        manager.complete_request(stale_request_id);
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn server_requests_get_shaped_responses_and_shutdown_handles_requests() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_log = log.clone();
        let shutdown_config_ok = Arc::new(AtomicBool::new(false));
        let handler_config_ok = shutdown_config_ok.clone();
        let shutdown_id_ok = Arc::new(AtomicBool::new(false));
        let handler_shutdown_id_ok = shutdown_id_ok.clone();

        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn| {
                let mut waiting_shutdown_config = false;
                let mut shutdown_id: Option<Value> = None;
                while let Some(message) = conn.recv() {
                    if let Ok(mut guard) = handler_log.lock() {
                        guard.push(message.clone());
                    }
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if waiting_shutdown_config && message.get("method").is_none() {
                        if message.get("id").and_then(Value::as_str) == Some("cfg-shutdown") {
                            let result = message
                                .get("result")
                                .and_then(Value::as_array)
                                .cloned()
                                .unwrap_or_default();
                            if result.len() == 3 && result.iter().all(Value::is_null) {
                                handler_config_ok.store(true, Ordering::SeqCst);
                            }
                            waiting_shutdown_config = false;
                            if let Some(id) = shutdown_id.take() {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        continue;
                    }
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "initialized" => {
                            conn.send(json!({
                                "jsonrpc": "2.0",
                                "id": "cfg-1",
                                "method": "workspace/configuration",
                                "params": {"items": [{"section": "a"}, {"section": "b"}]}
                            }));
                            conn.send(json!({
                                "jsonrpc": "2.0",
                                "id": 7,
                                "method": "client/registerCapability",
                                "params": {"registrations": []}
                            }));
                            conn.send(json!({
                                "jsonrpc": "2.0",
                                "id": 8,
                                "method": "window/workDoneProgress/create",
                                "params": {"token": "t"}
                            }));
                            conn.send(json!({
                                "jsonrpc": "2.0",
                                "id": 9,
                                "method": "custom/unknown",
                                "params": {}
                            }));
                        }
                        "shutdown" => {
                            let legal = id
                                .as_ref()
                                .and_then(Value::as_i64)
                                .is_some_and(|value| value >= 0 && value <= i64::from(i32::MAX));
                            if legal {
                                handler_shutdown_id_ok.store(true, Ordering::SeqCst);
                            }
                            shutdown_id = id;
                            conn.send(json!({
                                "jsonrpc": "2.0",
                                "id": "cfg-shutdown",
                                "method": "workspace/configuration",
                                "params": {"items": [{"section": "a"}, {"section": "b"}, {"section": "c"}]}
                            }));
                            waiting_shutdown_config = true;
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let responses = log.lock().unwrap().clone();
            let find = |id: &Value| {
                responses
                    .iter()
                    .find(|entry| entry.get("method").is_none() && entry.get("id") == Some(id))
            };
            let cfg = find(&json!("cfg-1"));
            let register = find(&json!(7));
            let progress = find(&json!(8));
            let unknown = find(&json!(9));
            if let (Some(cfg), Some(register), Some(progress), Some(unknown)) =
                (cfg, register, progress, unknown)
            {
                let cfg_result = cfg.get("result").and_then(Value::as_array).unwrap();
                assert_eq!(cfg_result.len(), 2);
                assert!(cfg_result.iter().all(Value::is_null));
                assert_eq!(register["result"], Value::Null);
                assert_eq!(progress["result"], Value::Null);
                assert_eq!(unknown["error"]["code"], -32601);
                break;
            }
            assert!(
                Instant::now() < deadline,
                "server request responses not received"
            );
            thread::sleep(Duration::from_millis(10));
        }

        manager.shutdown_blocking(Duration::from_millis(800));
        assert!(
            shutdown_id_ok.load(Ordering::SeqCst),
            "shutdown request id must fit in i32"
        );
        assert!(
            shutdown_config_ok.load(Ordering::SeqCst),
            "workspace/configuration during shutdown must be answered"
        );
        let entries = log.lock().unwrap().clone();
        assert!(
            entries
                .iter()
                .any(|entry| entry.get("method").and_then(Value::as_str) == Some("exit"))
        );
    }

    #[test]
    fn cancel_request_skips_finished_requests() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_log = log.clone();
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn| {
                while let Some(message) = conn.recv() {
                    if let Ok(mut guard) = handler_log.lock() {
                        guard.push(message.clone());
                    }
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "textDocument/hover" => {
                            if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!({"contents": {"kind": "plaintext", "value": "done"}}),
                                ));
                            }
                        }
                        "shutdown" => {
                            if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let hover_id = manager
            .hover(
                &file,
                LspPosition {
                    line: 0,
                    character: 3,
                },
            )
            .expect("hover sent");
        wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::HoverResult { request_id, .. } if *request_id == hover_id),
        );
        // Simulate a cancel racing after the response was already handled by
        // the supervisor but before the app called complete_request.
        manager.cancel_request(hover_id);
        thread::sleep(Duration::from_millis(100));
        let entries = log.lock().unwrap().clone();
        assert!(
            !entries.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("$/cancelRequest")
                    && entry["params"]["id"].as_u64() == Some(hover_id)
            }),
            "cancel must not be sent for an already finished request"
        );
        manager.complete_request(hover_id);
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn malformed_rename_result_reports_request_error() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let uri = path_to_file_uri(&file);

        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        let handler_uri = uri.clone();
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn| {
                while let Some(message) = conn.recv() {
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "textDocument/rename" => {
                            if let Some(id) = id {
                                conn.send(response(
                                    id,
                                    json!({
                                        "changes": {
                                            handler_uri.clone(): [{
                                                "range": {
                                                    "start": {"line": 0, "character": 0},
                                                    "end": {"line": 0, "character": 1}
                                                }
                                            }]
                                        }
                                    }),
                                ));
                            }
                        }
                        "shutdown" => {
                            if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let rename_id = manager
            .rename(
                &file,
                LspPosition {
                    line: 0,
                    character: 3,
                },
                "bar",
            )
            .expect("rename sent");
        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::RequestError { request_id, .. } if *request_id == rename_id),
        ) {
            LspEvent::RequestError { message, .. } => {
                assert!(message.contains("invalid workspace edit"), "{message}");
            }
            _ => unreachable!(),
        }
        manager.complete_request(rename_id);
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    struct FailingWriter {
        fail_on: Option<Vec<u8>>,
        writes: Arc<Mutex<Vec<Vec<u8>>>>,
    }

    impl std::io::Write for FailingWriter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Ok(mut guard) = self.writes.lock() {
                guard.push(buf.to_vec());
            }
            if let Some(needle) = &self.fail_on
                && buf
                    .windows(needle.len())
                    .any(|window| window == needle.as_slice())
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected write failure",
                ));
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    struct FailingWriteWrapper {
        inner: Box<dyn std::io::Write + Send>,
        needle: Vec<u8>,
    }

    impl std::io::Write for FailingWriteWrapper {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if buf
                .windows(self.needle.len())
                .any(|window| window == self.needle.as_slice())
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::BrokenPipe,
                    "injected write failure",
                ));
            }
            self.inner.write(buf)
        }

        fn flush(&mut self) -> std::io::Result<()> {
            self.inner.flush()
        }
    }

    struct RecordingGuard {
        terminated: Arc<AtomicBool>,
    }

    impl ServerGuard for RecordingGuard {
        fn terminate(&mut self, _grace: Duration) {
            self.terminated.store(true, Ordering::SeqCst);
        }
    }

    fn supervisor_test_config(
        root: PathBuf,
        spec: LaunchSpec,
        events: UnboundedSender<LspEvent>,
        gate: Arc<AtomicU64>,
        commands: CrossReceiver<ServerCommand>,
    ) -> SupervisorConfig {
        SupervisorConfig {
            language: "rust".to_owned(),
            server: "mock-lsp".to_owned(),
            root,
            spec,
            commands,
            events,
            instance: 1,
            gate,
            request_timeout: Duration::from_secs(2),
            writer_control: WriterControl::new(),
        }
    }

    #[test]
    fn server_request_response_write_failure_marks_offline_and_fails_pending() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let handler_exited = Arc::new(AtomicBool::new(false));
        let handler_exited_flag = handler_exited.clone();
        let handler: MockHandler = Arc::new(move |conn: crate::transport::MockServerConn| {
            while let Some(message) = conn.recv() {
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let id = message.get("id").cloned();
                match method {
                    "initialize" => {
                        if let Some(id) = id {
                            conn.send(response(id, json!({"capabilities": {}})));
                        }
                    }
                    "textDocument/hover" => {
                        conn.send(json!({
                            "jsonrpc": "2.0",
                            "id": 42,
                            "method": "workspace/configuration",
                            "params": {"items": [{"section": "a"}]}
                        }));
                    }
                    "shutdown" => {
                        if let Some(id) = id {
                            conn.send(response(id, Value::Null));
                        }
                    }
                    "exit" => return,
                    _ => {}
                }
            }
            handler_exited_flag.store(true, Ordering::SeqCst);
        });

        let (cmd_tx, cmd_rx) = unbounded::<ServerCommand>();
        let (events_tx, mut events_rx) = unbounded_channel();
        let gate = Arc::new(AtomicU64::new(1));
        let factory: Arc<dyn Fn() -> ServerTransport + Send + Sync> = Arc::new(move || {
            let mut transport = spawn_mock(handler.clone());
            transport.writer = Box::new(FailingWriteWrapper {
                inner: transport.writer,
                needle: b"\"id\":42".to_vec(),
            });
            transport
        });
        let config = supervisor_test_config(
            root,
            LaunchSpec::TestTransport(factory),
            events_tx,
            gate.clone(),
            cmd_rx,
        );
        thread::spawn(move || run_supervisor(config));

        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        cmd_tx
            .send(ServerCommand::Hover {
                id: 99,
                uri: "file:///a.rs".to_owned(),
                position: LspPosition {
                    line: 0,
                    character: 0,
                },
            })
            .unwrap();
        match wait_event(
            &mut events_rx,
            |event| matches!(event, LspEvent::RequestError { request_id, .. } if *request_id == 99),
        ) {
            LspEvent::RequestError { message, .. } => {
                assert!(message.contains("failed to write"), "{message}");
            }
            _ => unreachable!(),
        }
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Offline,
                    ..
                }
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handler_exited.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "mock server should terminate after response write failure"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn perform_shutdown_terminates_when_exit_write_fails() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let writes = Arc::new(Mutex::new(Vec::new()));
        let writer = TimedWriter::new(Box::new(FailingWriter {
            fail_on: Some(b"\"method\":\"exit\"".to_vec()),
            writes: writes.clone(),
        }))
        .unwrap();
        let (_in_tx, in_rx) = unbounded::<Value>();
        let terminated = Arc::new(AtomicBool::new(false));
        let mut guard = RecordingGuard {
            terminated: terminated.clone(),
        };
        let mut pending = HashMap::new();
        pending.insert(
            7,
            PendingRequest {
                method: PendingMethod::Hover,
                sent_at: Instant::now(),
            },
        );
        let (events_tx, mut events_rx) = unbounded_channel();
        let gate = Arc::new(AtomicU64::new(1));
        let (_cmd_tx, cmd_rx) = unbounded::<ServerCommand>();
        let config = supervisor_test_config(
            root,
            LaunchSpec::Mock(Arc::new(|_| {})),
            events_tx,
            gate,
            cmd_rx,
        );
        let started = Instant::now();
        perform_shutdown(
            &mut Some(writer),
            &in_rx,
            &mut guard,
            &mut pending,
            Duration::from_millis(80),
            &config,
        );
        assert!(
            terminated.load(Ordering::SeqCst),
            "guard must terminate even when exit write fails"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "shutdown must respect the grace budget"
        );
        assert!(
            writes.lock().unwrap().iter().any(|frame| frame
                .windows(b"\"method\":\"exit\"".len())
                .any(|w| w == b"\"method\":\"exit\"")),
            "exit notification write must be attempted"
        );
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::RequestError { request_id, .. } if *request_id == 7
            )
        });
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Offline,
                    ..
                }
            )
        });
    }

    #[test]
    fn shutdown_blocking_zeroes_instance_gates_and_bounds_unresponsive_server() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();
        let handler_exited = Arc::new(AtomicBool::new(false));
        let handler_exited_flag = handler_exited.clone();
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn| {
                while let Some(message) = conn.recv() {
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "shutdown" => {
                            // Deliberately ignore the graceful shutdown request.
                        }
                        "exit" => {
                            handler_exited_flag.store(true, Ordering::SeqCst);
                            return;
                        }
                        _ => {}
                    }
                }
                handler_exited_flag.store(true, Ordering::SeqCst);
            }),
        );
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let (key, instance) = {
            let (key, entry) = manager.servers.iter().next().unwrap();
            (key.clone(), entry.instance)
        };
        assert_eq!(
            manager
                .instance_gates
                .get(&key)
                .unwrap()
                .load(Ordering::SeqCst),
            instance
        );
        let started = Instant::now();
        manager.shutdown_blocking(Duration::from_millis(100));
        let elapsed = started.elapsed();
        assert_eq!(
            manager
                .instance_gates
                .get(&key)
                .unwrap()
                .load(Ordering::SeqCst),
            0,
            "instance gate must be invalidated before shutdown"
        );
        assert!(
            elapsed < Duration::from_secs(2),
            "shutdown_blocking exceeded worst-case budget: {elapsed:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while !handler_exited.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "mock server should exit after stdin closes"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn restart_for_path_does_not_block_on_old_server_shutdown() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let spawn_count = Arc::new(AtomicUsize::new(0));
        let handler_spawn_count = spawn_count.clone();
        let old_shutdown_seen = Arc::new(AtomicBool::new(false));
        let handler_old_shutdown_seen = old_shutdown_seen.clone();
        let old_exited = Arc::new(AtomicBool::new(false));
        let handler_old_exited = old_exited.clone();
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn| {
                let instance = handler_spawn_count.fetch_add(1, Ordering::SeqCst) + 1;
                while let Some(message) = conn.recv() {
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "shutdown" => {
                            if instance == 1 {
                                handler_old_shutdown_seen.store(true, Ordering::SeqCst);
                                // Ignore shutdown to simulate a slow old server.
                            } else if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => {
                            if instance == 1 {
                                handler_old_exited.store(true, Ordering::SeqCst);
                            }
                            return;
                        }
                        _ => {}
                    }
                }
                if instance == 1 {
                    handler_old_exited.store(true, Ordering::SeqCst);
                }
            }),
        );
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let docs = vec![(file.clone(), "fn main() {}\n".to_owned())];
        let started = Instant::now();
        let status = manager.restart_for_path(&file, &docs).unwrap();
        let elapsed = started.elapsed();
        assert_eq!(status.server, "mock-lsp");
        assert!(
            elapsed < Duration::from_millis(150),
            "restart_for_path blocked on old server shutdown: {elapsed:?}"
        );
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while !old_shutdown_seen.load(Ordering::SeqCst) || !old_exited.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "old server should receive shutdown and exit asynchronously"
            );
            thread::sleep(Duration::from_millis(10));
        }
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn workspace_configuration_response_caps_item_count() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_log = log.clone();
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn| {
                while let Some(message) = conn.recv() {
                    if let Ok(mut guard) = handler_log.lock() {
                        guard.push(message.clone());
                    }
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    let id = message.get("id").cloned();
                    match method {
                        "initialize" => {
                            if let Some(id) = id {
                                conn.send(response(id, json!({"capabilities": {}})));
                            }
                        }
                        "initialized" => {
                            let items: Vec<Value> = (0..5000)
                                .map(|index| json!({"section": format!("s{index}")}))
                                .collect();
                            conn.send(json!({
                                "jsonrpc": "2.0",
                                "id": "cfg-big",
                                "method": "workspace/configuration",
                                "params": {"items": items}
                            }));
                        }
                        "shutdown" => {
                            if let Some(id) = id {
                                conn.send(response(id, Value::Null));
                            }
                        }
                        "exit" => return,
                        _ => {}
                    }
                }
            }),
        );
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            let entries = log.lock().unwrap().clone();
            if let Some(response) = entries.iter().find(|entry| {
                entry.get("method").is_none() && entry.get("id") == Some(&json!("cfg-big"))
            }) {
                let result = response.get("result").and_then(Value::as_array).unwrap();
                assert_eq!(result.len(), MAX_CONFIGURATION_ITEMS);
                assert!(result.iter().all(Value::is_null));
                break;
            }
            assert!(
                Instant::now() < deadline,
                "workspace/configuration response not received"
            );
            thread::sleep(Duration::from_millis(10));
        }
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn perform_shutdown_force_terminates_when_shutdown_write_times_out() {
        struct NeverWritingWriter {
            entered: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
        }

        impl std::io::Write for NeverWritingWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.entered.store(true, Ordering::SeqCst);
                while !self.release.load(Ordering::SeqCst) {
                    thread::sleep(Duration::from_millis(5));
                }
                Ok(buf.len())
            }

            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let writer = TimedWriter::new(Box::new(NeverWritingWriter {
            entered: entered.clone(),
            release: release.clone(),
        }))
        .unwrap();
        let (_in_tx, in_rx) = unbounded::<Value>();
        let terminated = Arc::new(AtomicBool::new(false));
        let mut guard = RecordingGuard {
            terminated: terminated.clone(),
        };
        let mut pending = HashMap::new();
        pending.insert(
            11,
            PendingRequest {
                method: PendingMethod::Hover,
                sent_at: Instant::now(),
            },
        );
        let (events_tx, mut events_rx) = unbounded_channel();
        let gate = Arc::new(AtomicU64::new(1));
        let (_cmd_tx, cmd_rx) = unbounded::<ServerCommand>();
        let config = supervisor_test_config(
            root,
            LaunchSpec::Mock(Arc::new(|_| {})),
            events_tx,
            gate,
            cmd_rx,
        );
        let started = Instant::now();
        perform_shutdown(
            &mut Some(writer),
            &in_rx,
            &mut guard,
            &mut pending,
            Duration::from_millis(80),
            &config,
        );
        let elapsed = started.elapsed();
        assert!(
            terminated.load(Ordering::SeqCst),
            "guard must terminate immediately when shutdown write times out"
        );
        assert!(
            elapsed < Duration::from_millis(500),
            "shutdown write timeout must not add extra close/exit waits: {elapsed:?}"
        );
        assert!(pending.is_empty());
        release.store(true, Ordering::SeqCst);
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::RequestError { request_id, .. } if *request_id == 11
            )
        });
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Offline,
                    ..
                }
            )
        });
    }

    #[test]
    fn shutdown_blocking_bounds_unresponsive_writer_and_terminates_guard() {
        struct BlockAfterWriter {
            inner: Box<dyn std::io::Write + Send>,
            pass_frames: usize,
            calls: Arc<AtomicUsize>,
            entered: Arc<AtomicBool>,
            release: Arc<AtomicBool>,
            terminated: Arc<AtomicBool>,
        }

        impl std::io::Write for BlockAfterWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                let call = self.calls.fetch_add(1, Ordering::SeqCst) + 1;
                if call > self.pass_frames {
                    self.entered.store(true, Ordering::SeqCst);
                    while !self.release.load(Ordering::SeqCst)
                        && !self.terminated.load(Ordering::SeqCst)
                    {
                        thread::sleep(Duration::from_millis(5));
                    }
                    if self.terminated.load(Ordering::SeqCst)
                        && !self.release.load(Ordering::SeqCst)
                    {
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::BrokenPipe,
                            "simulated process termination closed stdin",
                        ));
                    }
                }
                self.inner.write(buf)
            }

            fn flush(&mut self) -> std::io::Result<()> {
                self.inner.flush()
            }
        }

        struct RecordingServerGuard {
            inner: Box<dyn ServerGuard>,
            terminated: Arc<AtomicBool>,
        }

        impl ServerGuard for RecordingServerGuard {
            fn terminate(&mut self, grace: Duration) {
                self.terminated.store(true, Ordering::SeqCst);
                self.inner.terminate(grace);
            }
        }

        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let calls = Arc::new(AtomicUsize::new(0));
        let entered = Arc::new(AtomicBool::new(false));
        let release = Arc::new(AtomicBool::new(false));
        let terminated = Arc::new(AtomicBool::new(false));
        let factory: Arc<dyn Fn() -> ServerTransport + Send + Sync> = {
            let calls = calls.clone();
            let entered = entered.clone();
            let release = release.clone();
            let terminated = terminated.clone();
            Arc::new(move || {
                let handler: MockHandler = Arc::new(|conn: crate::transport::MockServerConn| {
                    while let Some(message) = conn.recv() {
                        let method = message
                            .get("method")
                            .and_then(Value::as_str)
                            .unwrap_or_default();
                        let id = message.get("id").cloned();
                        match method {
                            "initialize" => {
                                if let Some(id) = id {
                                    conn.send(response(id, json!({"capabilities": {}})));
                                }
                            }
                            "exit" => return,
                            _ => {}
                        }
                    }
                });
                let mut transport = spawn_mock(handler);
                transport.writer = Box::new(BlockAfterWriter {
                    inner: transport.writer,
                    pass_frames: 2,
                    calls: calls.clone(),
                    entered: entered.clone(),
                    release: release.clone(),
                    terminated: terminated.clone(),
                });
                transport.guard = Box::new(RecordingServerGuard {
                    inner: transport.guard,
                    terminated: terminated.clone(),
                });
                transport
            })
        };

        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_test_transport("mock-lsp", factory);
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });
        for index in 0..4 {
            manager.document_changed(
                &file,
                &format!("fn main() {{ let _value_{index} = {index}; }}\n"),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while !entered.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "supervisor never blocked on the unread stdin write"
            );
            thread::sleep(Duration::from_millis(5));
        }

        let started = Instant::now();
        manager.shutdown_blocking(Duration::from_millis(300));
        let elapsed = started.elapsed();
        assert!(
            elapsed < Duration::from_millis(900),
            "shutdown_blocking exceeded its deadline budget: {elapsed:?}"
        );
        let deadline = Instant::now() + Duration::from_secs(1);
        while !terminated.load(Ordering::SeqCst) {
            assert!(
                Instant::now() < deadline,
                "supervisor guard was not terminated"
            );
            thread::sleep(Duration::from_millis(10));
        }
        release.store(true, Ordering::SeqCst);
    }

    #[test]
    fn advanced_requests_send_lsp_params_and_emit_parsed_results() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        let (events_tx, mut events_rx) = unbounded_channel();
        let log = Arc::new(Mutex::new(Vec::new()));
        let handler_log = log.clone();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server("mock-lsp", Arc::new(move |conn| {
            while let Some(message) = conn.recv() {
                if let Ok(mut events) = handler_log.lock() { events.push(message.clone()); }
                let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
                let Some(id) = message.get("id").cloned() else { continue };
                let result = match method {
                    "initialize" => json!({"capabilities": {}}),
                    "textDocument/formatting" | "textDocument/rangeFormatting" => json!([
                        {"range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}, "newText": "formatted"},
                        {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 0}}, "newText": "\\n"}
                    ]),
                    "textDocument/documentSymbol" => json!([{
                        "name": "Outer", "kind": 5,
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 2, "character": 0}},
                        "selectionRange": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 12}},
                        "children": [{"name": "inner", "kind": 12,
                            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}},
                            "selectionRange": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 1}}}]
                    }]),
                    "workspace/symbol" => json!([
                        {"name": "old", "kind": 12, "location": {"uri": path_to_file_uri(Path::new("/tmp/old.rs"))}, "range": {"start": {"line": 3, "character": 0}, "end": {"line": 3, "character": 2}}},
                        null
                    ]),
                    "textDocument/references" => json!([{"uri": path_to_file_uri(Path::new("/tmp/ref.rs")), "range": {"start": {"line": 4, "character": 1}, "end": {"line": 4, "character": 3}}}]),
                    "shutdown" => Value::Null,
                    _ => continue,
                };
                conn.send(response(id, result));
            }
        }));
        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });

        let options = crate::types::FormattingOptions::new(4, true);
        let formatting_id = manager
            .formatting(&file, options.clone())
            .expect("format request");
        let range = LspRange {
            start: LspPosition {
                line: 2,
                character: 1,
            },
            end: LspPosition {
                line: 4,
                character: 0,
            },
        };
        let range_id = manager
            .range_formatting(&file, range, options)
            .expect("range request");
        let symbols_id = manager.document_symbols(&file).expect("symbols request");
        let workspace_ids = manager.workspace_symbols("needle");
        assert_eq!(workspace_ids.len(), 1);
        let workspace_id = workspace_ids[0];
        let references_id = manager
            .references(
                &file,
                LspPosition {
                    line: 5,
                    character: 6,
                },
                false,
            )
            .expect("references request");

        for (id, expected) in [
            (formatting_id, "FormattingResult"),
            (range_id, "RangeFormattingResult"),
            (symbols_id, "DocumentSymbolsResult"),
            (workspace_id, "WorkspaceSymbolsResult"),
            (references_id, "ReferencesResult"),
        ] {
            let event = wait_event(&mut events_rx, |event| event.request_id() == Some(id));
            assert_eq!(event.request_id(), Some(id));
            match (expected, event) {
                ("FormattingResult", LspEvent::FormattingResult { edits, .. })
                | ("RangeFormattingResult", LspEvent::RangeFormattingResult { edits, .. }) => {
                    assert_eq!(edits.len(), 2)
                }
                ("DocumentSymbolsResult", LspEvent::DocumentSymbolsResult { symbols, .. }) => {
                    assert_eq!(symbols[0].children[0].name, "inner")
                }
                ("WorkspaceSymbolsResult", LspEvent::WorkspaceSymbolsResult { symbols, .. }) => {
                    assert_eq!(symbols.len(), 1);
                    assert_eq!(symbols[0].location.range.start.line, 3);
                }
                ("ReferencesResult", LspEvent::ReferencesResult { locations, .. }) => {
                    assert_eq!(locations.len(), 1);
                    assert_eq!(locations[0].range.start.line, 4);
                }
                (kind, other) => panic!("unexpected {kind} event: {other:?}"),
            }
            manager.complete_request(id);
        }
        let requests = log.lock().unwrap().clone();
        let request_for = |method: &str| {
            requests
                .iter()
                .find(|item| item["method"] == method)
                .unwrap()
                .clone()
        };
        assert_eq!(
            request_for("textDocument/formatting")["params"]["options"]["tabSize"],
            4
        );
        assert_eq!(
            request_for("textDocument/formatting")["params"]["options"]["insertSpaces"],
            true
        );
        let range_request = request_for("textDocument/rangeFormatting");
        assert_eq!(range_request["params"]["range"]["start"]["line"], 2);
        assert_eq!(range_request["params"]["options"]["tabSize"], 4);
        assert_eq!(
            request_for("textDocument/documentSymbol")["params"]["textDocument"]["uri"],
            path_to_file_uri(&file)
        );
        assert_eq!(request_for("workspace/symbol")["params"]["query"], "needle");
        let references = request_for("textDocument/references");
        assert_eq!(references["params"]["position"]["character"], 6);
        assert_eq!(references["params"]["context"]["includeDeclaration"], false);
        assert!(manager.request_servers.is_empty());
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn navigation_requests_return_locations_with_kinds_and_clear_pending_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src/main.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let target = root.join("src/other.rs");
        let target_uri = path_to_file_uri(&target);
        let log: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let handler_log = log.clone();
        let handler_target_uri = target_uri.clone();
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            Arc::new(move |conn: crate::transport::MockServerConn| {
                while let Some(message) = conn.recv() {
                    if let Ok(mut entries) = handler_log.lock() {
                        entries.push(message.clone());
                    }
                    let method = message
                        .get("method")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if method == "exit" {
                        return;
                    }
                    let Some(id) = message.get("id").cloned() else {
                        continue;
                    };
                    let result = match method {
                        "initialize" => json!({"capabilities": {}}),
                        "textDocument/declaration" => json!({
                            "uri": handler_target_uri.clone(),
                            "range": {
                                "start": {"line": 1, "character": 2},
                                "end": {"line": 1, "character": 5}
                            }
                        }),
                        "textDocument/implementation" => json!([{
                            "uri": handler_target_uri.clone(),
                            "range": {
                                "start": {"line": 2, "character": 3},
                                "end": {"line": 2, "character": 6}
                            }
                        }]),
                        "textDocument/typeDefinition" => json!([{
                            "targetUri": handler_target_uri.clone(),
                            "targetRange": {
                                "start": {"line": 3, "character": 0},
                                "end": {"line": 3, "character": 4}
                            },
                            "targetSelectionRange": {
                                "start": {"line": 3, "character": 1},
                                "end": {"line": 3, "character": 3}
                            }
                        }]),
                        "shutdown" => Value::Null,
                        _ => continue,
                    };
                    conn.send(response(id, result));
                }
            }),
        );

        manager.document_opened(&file, "fn main() {}\n");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    state: LspServerState::Ready,
                    ..
                }
            )
        });

        let position = LspPosition {
            line: 4,
            character: 2,
        };
        let requests = [
            (
                manager
                    .declaration(&file, position)
                    .expect("declaration sent"),
                NavigationKind::Declaration,
                1u32,
            ),
            (
                manager
                    .implementation(&file, position)
                    .expect("implementation sent"),
                NavigationKind::Implementation,
                2,
            ),
            (
                manager
                    .type_definition(&file, position)
                    .expect("type definition sent"),
                NavigationKind::TypeDefinition,
                3,
            ),
        ];

        for (id, expected_kind, expected_line) in requests {
            assert!(manager.request_servers.contains_key(&id));
            let event = wait_event(&mut events_rx, |event| event.request_id() == Some(id));
            match event {
                LspEvent::NavigationResult {
                    request_id,
                    kind,
                    locations,
                } => {
                    assert_eq!(request_id, id);
                    assert_eq!(kind, expected_kind);
                    assert_eq!(locations.len(), 1);
                    assert_eq!(
                        normalize_path_key(&locations[0].path),
                        normalize_path_key(&target)
                    );
                    assert_eq!(locations[0].range.start.line, expected_line);
                }
                other => panic!("unexpected navigation event: {other:?}"),
            }
            manager.cancel_request(id);
            assert!(!manager.request_servers.contains_key(&id));
        }
        assert!(manager.request_servers.is_empty());
        thread::sleep(Duration::from_millis(100));

        let logged = log.lock().unwrap().clone();
        for method in [
            "textDocument/declaration",
            "textDocument/implementation",
            "textDocument/typeDefinition",
        ] {
            let request = logged
                .iter()
                .find(|entry| entry.get("method").and_then(Value::as_str) == Some(method))
                .unwrap_or_else(|| panic!("missing {method} request"));
            assert_eq!(request["params"]["position"]["line"], position.line);
            assert_eq!(
                request["params"]["position"]["character"],
                position.character
            );
            assert_eq!(
                request["params"]["textDocument"]["uri"],
                path_to_file_uri(&file)
            );
        }
        assert!(
            !logged.iter().any(|entry| {
                entry.get("method").and_then(Value::as_str) == Some("$/cancelRequest")
            }),
            "answered requests must leave pending state so cancel is not forwarded"
        );
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    fn workspace_symbol_mock(
        log: Arc<Mutex<Vec<Value>>>,
        symbol_name: &'static str,
        symbol_uri: String,
    ) -> MockHandler {
        Arc::new(move |conn: crate::transport::MockServerConn| {
            while let Some(message) = conn.recv() {
                if let Ok(mut entries) = log.lock() {
                    entries.push(message.clone());
                }
                let method = message
                    .get("method")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if method == "exit" {
                    return;
                }
                let Some(id) = message.get("id").cloned() else {
                    continue;
                };
                let result = match method {
                    "initialize" => json!({"capabilities": {}}),
                    "workspace/symbol" => json!([{
                        "name": symbol_name,
                        "kind": 12,
                        "location": {"uri": symbol_uri}
                    }]),
                    "shutdown" => Value::Null,
                    _ => continue,
                };
                conn.send(response(id, result));
            }
        })
    }

    #[test]
    fn workspace_symbols_fans_out_to_all_ready_servers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::write(root.join("pyproject.toml"), "[project]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("app")).unwrap();
        let rust_file = root.join("src/main.rs");
        let python_file = root.join("app/main.py");

        let rust_log = Arc::new(Mutex::new(Vec::new()));
        let python_log = Arc::new(Mutex::new(Vec::new()));
        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), rust_mock_languages(), events_tx);
        manager.register_mock_server(
            "mock-lsp",
            workspace_symbol_mock(
                rust_log.clone(),
                "rust_symbol",
                "file:///tmp/rust_symbol.rs".to_owned(),
            ),
        );
        manager.register_mock_server(
            "mock-py",
            workspace_symbol_mock(
                python_log.clone(),
                "python_symbol",
                "file:///tmp/python_symbol.py".to_owned(),
            ),
        );
        manager.document_opened(&rust_file, "fn main() {}\n");
        manager.document_opened(&python_file, "def main():\n    pass\n");

        let deadline = Instant::now() + Duration::from_secs(5);
        let (mut rust_ready, mut python_ready) = (false, false);
        while !(rust_ready && python_ready) {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for ready servers"
            );
            match events_rx.try_recv() {
                Ok(LspEvent::ServerState {
                    language,
                    state: LspServerState::Ready,
                    ..
                }) => match language.as_str() {
                    "rust" => rust_ready = true,
                    "python" => python_ready = true,
                    _ => {}
                },
                Ok(_) => {}
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }

        let ids = manager.workspace_symbols("needle");
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        for id in &ids {
            assert!(manager.request_servers.contains_key(id));
        }

        let deadline = Instant::now() + Duration::from_secs(5);
        let mut results = HashMap::new();
        while results.len() < 2 {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for symbol results"
            );
            match events_rx.try_recv() {
                Ok(LspEvent::WorkspaceSymbolsResult {
                    request_id,
                    symbols,
                }) => {
                    results.insert(request_id, symbols);
                }
                Ok(_) => {}
                Err(_) => thread::sleep(Duration::from_millis(10)),
            }
        }
        let names_for = |results: &HashMap<RequestId, Vec<WorkspaceSymbol>>, id: RequestId| {
            results[&id]
                .iter()
                .map(|symbol| symbol.name.clone())
                .collect::<Vec<_>>()
        };
        let mut all_names = Vec::new();
        for id in &ids {
            all_names.extend(names_for(&results, *id));
        }
        all_names.sort();
        assert_eq!(all_names, vec!["python_symbol", "rust_symbol"]);
        for id in ids {
            manager.complete_request(id);
        }
        assert!(manager.request_servers.is_empty());

        let has_workspace_query = |log: &Arc<Mutex<Vec<Value>>>| {
            log.lock().unwrap().iter().any(|message| {
                message.get("method").and_then(Value::as_str) == Some("workspace/symbol")
                    && message["params"]["query"] == "needle"
            })
        };
        assert!(has_workspace_query(&rust_log));
        assert!(has_workspace_query(&python_log));
        manager.shutdown_blocking(Duration::from_millis(500));
    }

    #[test]
    fn workspace_symbols_skips_offline_and_closed_servers() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().to_path_buf();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let rust_file = root.join("src/main.rs");
        let missing_file = root.join("src/data.missing");
        let languages = LanguagesConfig::parse(
            r#"
            [languages.rust]
            extensions = ["rs"]
            root_markers = ["Cargo.toml"]
            lsp = { cmd = "mock-lsp", args = [] }

            [languages.missing]
            extensions = ["missing"]
            root_markers = ["Cargo.toml"]
            lsp = { cmd = "kurode-missing-lsp-for-test", args = [] }
            "#,
        )
        .unwrap();

        let (events_tx, mut events_rx) = unbounded_channel();
        let mut manager = LspManager::new(root.clone(), languages, events_tx);
        manager.register_mock_server(
            "mock-lsp",
            workspace_symbol_mock(
                Arc::new(Mutex::new(Vec::new())),
                "rust_symbol",
                "file:///tmp/rust_symbol.rs".to_owned(),
            ),
        );
        manager.document_opened(&rust_file, "fn main() {}\n");
        manager.document_opened(&missing_file, "{}");
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    language,
                    state: LspServerState::Ready,
                    ..
                } if language == "rust"
            )
        });
        wait_event(&mut events_rx, |event| {
            matches!(
                event,
                LspEvent::ServerState {
                    language,
                    state: LspServerState::Offline,
                    ..
                } if language == "missing"
            )
        });

        let ids = manager.workspace_symbols("needle");
        assert_eq!(ids.len(), 1);
        manager.complete_request(ids[0]);
        assert!(manager.request_servers.is_empty());

        let rust_key = ServerKey {
            language: "rust".to_owned(),
            root_key: normalize_path_key(&root),
        };
        let original_tx = manager.servers.get_mut(&rust_key).unwrap().tx.take();
        assert!(original_tx.is_some());
        let (closed_tx, closed_rx) = unbounded();
        drop(closed_rx);
        manager.servers.get_mut(&rust_key).unwrap().tx = Some(closed_tx);
        let ids = manager.workspace_symbols("needle");
        assert!(ids.is_empty());
        assert!(manager.request_servers.is_empty());
        manager.servers.get_mut(&rust_key).unwrap().tx = original_tx;
        manager.shutdown_blocking(Duration::from_millis(500));
    }
}
