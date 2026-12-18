//! Async JSON-RPC language server client for Kurode.
//!
//! Language servers are started lazily per (language, workspace root), spoken
//! to over `Content-Length` framed stdio, and report everything back to the
//! main event loop via [`LspEvent`] channels.

pub mod manager;
pub mod mock;
pub mod position;
pub mod protocol;
pub mod transport;
pub mod types;
pub mod uri;

pub use manager::{LspEvent, LspManager, RequestId, find_root_for_path};
pub use position::{char_col_to_utf16_col, lsp_position_col, utf16_col_to_char_col};
pub use types::{
    CodeActionItem, CompletionItem, CompletionKind, CompletionResult, CompletionTextEdit,
    DiagnosticSeverity, LspDiagnostic, LspHover, LspLocation, LspPosition, LspRange,
    LspServerState, LspStatus, LspTextEdit, PrepareRenameResult, SignatureHelp,
    SignatureInformation, SignatureParameter, TextDocumentEdit, WorkspaceEdit, WorkspaceEditError,
    diagnostic_to_json, lsp_language_id, parse_code_action_result, parse_completion_result,
    parse_definition_result, parse_diagnostic, parse_hover_result, parse_prepare_rename_result,
    parse_publish_diagnostics, parse_signature_help_result, parse_workspace_edit,
    parse_workspace_edit_checked, strip_snippet_placeholders,
};
pub use uri::{file_uri_to_path, normalize_path_key, path_to_file_uri};

/// Re-exported helper types for building mock servers in tests.
pub use mock::{MockHandler, MockServerConn};
