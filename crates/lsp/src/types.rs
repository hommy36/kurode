//! LSP data types and JSON response parsers.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::uri::{file_uri_to_path, normalize_path_key};

/// LSP UTF-16 position (zero-based line and UTF-16 code-unit column).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct LspPosition {
    pub line: u32,
    pub character: u32,
}

/// LSP range.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub struct LspRange {
    pub start: LspPosition,
    pub end: LspPosition,
}

impl LspRange {
    pub fn line(&self) -> u32 {
        self.start.line
    }
}

/// Diagnostic severity ordered by display priority (lower is more severe).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DiagnosticSeverity {
    Error,
    Warning,
    Information,
    Hint,
}

impl DiagnosticSeverity {
    pub fn from_lsp_number(value: i64) -> Self {
        match value {
            2 => Self::Warning,
            3 => Self::Information,
            4 => Self::Hint,
            _ => Self::Error,
        }
    }

    pub fn as_lua_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Information => "info",
            Self::Hint => "hint",
        }
    }
}

/// One LSP diagnostic normalized from JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspDiagnostic {
    pub range: LspRange,
    pub severity: DiagnosticSeverity,
    pub message: String,
    pub source: Option<String>,
    pub code: Option<String>,
}

/// A resolved cross-file definition target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspLocation {
    pub path: PathBuf,
    pub range: LspRange,
}

/// Which navigation request produced a `NavigationResult` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NavigationKind {
    Declaration,
    Implementation,
    TypeDefinition,
}

/// Parsed hover result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspHover {
    pub contents: String,
    pub range: Option<LspRange>,
}

/// Lifecycle state of a lazily started language server.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LspServerState {
    Starting,
    Ready,
    Offline,
}

/// Status exposed to the UI status bar for the active file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspStatus {
    pub language: String,
    pub server: String,
    pub state: LspServerState,
}

/// Parse a `textDocument/publishDiagnostics` params object.
pub fn parse_publish_diagnostics(params: &Value) -> Option<(PathBuf, Vec<LspDiagnostic>)> {
    let uri = params.get("uri")?.as_str()?;
    let path = file_uri_to_path(uri)?;
    let diagnostics = params
        .get("diagnostics")
        .and_then(Value::as_array)
        .map(|items| items.iter().filter_map(parse_diagnostic).collect())
        .unwrap_or_default();
    Some((path, diagnostics))
}

pub fn parse_diagnostic(value: &Value) -> Option<LspDiagnostic> {
    let range = parse_range(value.get("range")?)?;
    let message = value.get("message")?.as_str()?.to_owned();
    let severity = value
        .get("severity")
        .and_then(Value::as_i64)
        .map(DiagnosticSeverity::from_lsp_number)
        .unwrap_or(DiagnosticSeverity::Error);
    let source = value
        .get("source")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let code = value.get("code").and_then(|code| match code {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        _ => None,
    });
    Some(LspDiagnostic {
        range,
        severity,
        message,
        source,
        code,
    })
}

pub fn parse_range(value: &Value) -> Option<LspRange> {
    let start = parse_position(value.get("start")?)?;
    let end = parse_position(value.get("end")?)?;
    Some(LspRange { start, end })
}

pub fn parse_position(value: &Value) -> Option<LspPosition> {
    Some(LspPosition {
        line: u32::try_from(value.get("line")?.as_u64()?).ok()?,
        character: u32::try_from(value.get("character")?.as_u64()?).ok()?,
    })
}

/// Parse `textDocument/definition` (Location, Location[], LocationLink[] or
/// null) into resolved file locations.
pub fn parse_definition_result(result: &Value) -> Vec<LspLocation> {
    let mut locations = Vec::new();
    match result {
        Value::Array(items) => {
            for item in items {
                if let Some(location) = parse_definition_item(item) {
                    locations.push(location);
                }
            }
        }
        Value::Object(_) => {
            if let Some(location) = parse_definition_item(result) {
                locations.push(location);
            }
        }
        _ => {}
    }
    locations
}

fn parse_definition_item(item: &Value) -> Option<LspLocation> {
    if let Some(target_uri) = item.get("targetUri").and_then(Value::as_str) {
        let path = file_uri_to_path(target_uri)?;
        let range_value = item
            .get("targetSelectionRange")
            .or_else(|| item.get("targetRange"))?;
        let range = parse_range(range_value)?;
        return Some(LspLocation { path, range });
    }
    let uri = item.get("uri").and_then(Value::as_str)?;
    let path = file_uri_to_path(uri)?;
    let range = parse_range(item.get("range")?)?;
    Some(LspLocation { path, range })
}

/// Parse `textDocument/hover` result into text contents and optional range.
pub fn parse_hover_result(result: &Value) -> Option<LspHover> {
    let contents = hover_contents_to_string(result.get("contents")?)?;
    let contents = contents.trim().to_owned();
    if contents.is_empty() {
        return None;
    }
    let range = result.get("range").and_then(parse_range);
    Some(LspHover { contents, range })
}

fn hover_contents_to_string(contents: &Value) -> Option<String> {
    match contents {
        Value::String(text) => Some(text.clone()),
        Value::Object(map) => {
            if let Some(value) = map.get("value").and_then(Value::as_str) {
                return Some(value.to_owned());
            }
            None
        }
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(hover_contents_to_string)
                .filter(|text| !text.trim().is_empty())
                .collect();
            if parts.is_empty() {
                None
            } else {
                Some(parts.join("\n\n"))
            }
        }
        _ => None,
    }
}

/// LSP `languageId` for a configured language key and file path.
pub fn lsp_language_id(
    language_key: &str,
    path: &Path,
    language_ids: &BTreeMap<String, String>,
) -> String {
    let extension = path
        .extension()
        .and_then(|ext| ext.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    if let Some(language_id) = language_ids
        .get(&extension)
        .or_else(|| language_ids.get("*"))
    {
        return language_id.clone();
    }
    match (language_key, extension.as_str()) {
        ("rust", _) => "rust".to_owned(),
        ("python", _) => "python".to_owned(),
        ("typescript", "tsx") => "typescriptreact".to_owned(),
        ("typescript", _) => "typescript".to_owned(),
        ("javascript", "jsx") => "javascriptreact".to_owned(),
        ("javascript", _) => "javascript".to_owned(),
        _ => language_key.to_owned(),
    }
}

fn parse_documentation(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => (!text.is_empty()).then(|| text.clone()),
        Value::Object(map) => map
            .get("value")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .map(str::to_owned),
        _ => None,
    }
}

/// Normalized completion item kind with a short icon glyph and label.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CompletionKind {
    Text,
    Method,
    Function,
    Constructor,
    Field,
    Variable,
    Class,
    Interface,
    Module,
    Property,
    Unit,
    Value,
    Enum,
    Keyword,
    Snippet,
    Color,
    File,
    Reference,
    Folder,
    EnumMember,
    Constant,
    Struct,
    Event,
    Operator,
    TypeParameter,
    #[default]
    Unknown,
}

impl CompletionKind {
    pub fn from_lsp_number(value: i64) -> Self {
        match value {
            1 => Self::Text,
            2 => Self::Method,
            3 => Self::Function,
            4 => Self::Constructor,
            5 => Self::Field,
            6 => Self::Variable,
            7 => Self::Class,
            8 => Self::Interface,
            9 => Self::Module,
            10 => Self::Property,
            11 => Self::Unit,
            12 => Self::Value,
            13 => Self::Enum,
            14 => Self::Keyword,
            15 => Self::Snippet,
            16 => Self::Color,
            17 => Self::File,
            18 => Self::Reference,
            19 => Self::Folder,
            20 => Self::EnumMember,
            21 => Self::Constant,
            22 => Self::Struct,
            23 => Self::Event,
            24 => Self::Operator,
            25 => Self::TypeParameter,
            _ => Self::Unknown,
        }
    }

    pub const fn glyph(self) -> &'static str {
        match self {
            Self::Text => "T",
            Self::Method => "m",
            Self::Function => "ƒ",
            Self::Constructor => "c",
            Self::Field => "f",
            Self::Variable => "v",
            Self::Class => "C",
            Self::Interface => "I",
            Self::Module => "M",
            Self::Property => "p",
            Self::Unit => "U",
            Self::Value => "V",
            Self::Enum => "E",
            Self::Keyword => "k",
            Self::Snippet => "s",
            Self::Color => "#",
            Self::File => "F",
            Self::Reference => "&",
            Self::Folder => "D",
            Self::EnumMember => "e",
            Self::Constant => "K",
            Self::Struct => "S",
            Self::Event => "!",
            Self::Operator => "o",
            Self::TypeParameter => "Tp",
            Self::Unknown => "?",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Method => "method",
            Self::Function => "fn",
            Self::Constructor => "ctor",
            Self::Field => "field",
            Self::Variable => "var",
            Self::Class => "class",
            Self::Interface => "interface",
            Self::Module => "module",
            Self::Property => "prop",
            Self::Unit => "unit",
            Self::Value => "value",
            Self::Enum => "enum",
            Self::Keyword => "keyword",
            Self::Snippet => "snippet",
            Self::Color => "color",
            Self::File => "file",
            Self::Reference => "ref",
            Self::Folder => "folder",
            Self::EnumMember => "enum member",
            Self::Constant => "const",
            Self::Struct => "struct",
            Self::Event => "event",
            Self::Operator => "op",
            Self::TypeParameter => "type param",
            Self::Unknown => "",
        }
    }
}

/// Text edit attached to a completion item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionTextEdit {
    pub range: LspRange,
    pub new_text: String,
}

/// One normalized completion item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub kind: CompletionKind,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    pub insert_text: Option<String>,
    pub text_edit: Option<CompletionTextEdit>,
    pub filter_text: Option<String>,
    pub sort_text: Option<String>,
    pub preselect: bool,
    pub is_snippet: bool,
}

/// Parsed `textDocument/completion` response.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CompletionResult {
    pub items: Vec<CompletionItem>,
    pub is_incomplete: bool,
}

pub fn parse_completion_result(result: &Value) -> CompletionResult {
    let (items_value, is_incomplete) = match result {
        Value::Array(_) => (result, false),
        Value::Object(map) => (
            map.get("items").unwrap_or(&Value::Null),
            map.get("isIncomplete")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        _ => return CompletionResult::default(),
    };
    let items = items_value
        .as_array()
        .map(|items| items.iter().filter_map(parse_completion_item).collect())
        .unwrap_or_default();
    CompletionResult {
        items,
        is_incomplete,
    }
}

fn parse_completion_item(value: &Value) -> Option<CompletionItem> {
    let label = value.get("label")?.as_str()?.to_owned();
    if label.is_empty() {
        return None;
    }
    let kind = value
        .get("kind")
        .and_then(Value::as_i64)
        .map(CompletionKind::from_lsp_number)
        .unwrap_or_default();
    let detail = value
        .get("detail")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    let documentation = value.get("documentation").and_then(parse_documentation);
    let insert_text = value
        .get("insertText")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let text_edit = value.get("textEdit").and_then(parse_completion_text_edit);
    let filter_text = value
        .get("filterText")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let sort_text = value
        .get("sortText")
        .and_then(Value::as_str)
        .map(str::to_owned);
    let preselect = value
        .get("preselect")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_snippet = value
        .get("insertTextFormat")
        .and_then(Value::as_i64)
        .is_some_and(|format| format == 2);
    Some(CompletionItem {
        label,
        kind,
        detail,
        documentation,
        insert_text,
        text_edit,
        filter_text,
        sort_text,
        preselect,
        is_snippet,
    })
}

fn parse_completion_text_edit(value: &Value) -> Option<CompletionTextEdit> {
    let new_text = value.get("newText")?.as_str()?.to_owned();
    let range = if let Some(range) = value.get("range") {
        parse_range(range)?
    } else {
        parse_range(value.get("replace").or_else(|| value.get("insert"))?)?
    };
    Some(CompletionTextEdit { range, new_text })
}

/// Strip simple completion snippet placeholders such as `${1:name}`, `${1}`,
/// `$1` and `$0`, keeping default text inside `${n:...}`.
pub fn strip_snippet_placeholders(text: &str) -> String {
    if !text.contains('$') {
        return text.to_owned();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < chars.len() {
        let ch = chars[index];
        if ch == '\\' && chars.get(index + 1) == Some(&'$') {
            out.push('$');
            index += 2;
            continue;
        }
        if ch == '$' && index + 1 < chars.len() {
            let next = chars[index + 1];
            if next.is_ascii_digit() {
                index += 2;
                while index < chars.len() && chars[index].is_ascii_digit() {
                    index += 1;
                }
                continue;
            }
            if next == '{' {
                let mut depth = 0usize;
                let mut cursor = index + 1;
                let mut head = String::new();
                let mut default_text = String::new();
                let mut in_default = false;
                let mut closed = false;
                while cursor < chars.len() {
                    let current = chars[cursor];
                    if current == '\\' && chars.get(cursor + 1) == Some(&'$') {
                        if in_default {
                            default_text.push('$');
                        } else {
                            head.push('$');
                        }
                        cursor += 2;
                        continue;
                    }
                    if current == '{' {
                        depth += 1;
                        if depth > 1 {
                            if in_default {
                                default_text.push(current);
                            } else {
                                head.push(current);
                            }
                        }
                        cursor += 1;
                        continue;
                    }
                    if current == '}' {
                        depth = depth.saturating_sub(1);
                        if depth == 0 {
                            closed = true;
                            break;
                        }
                        if in_default {
                            default_text.push(current);
                        } else {
                            head.push(current);
                        }
                        cursor += 1;
                        continue;
                    }
                    if depth == 1
                        && !in_default
                        && current == ':'
                        && !head.is_empty()
                        && head.chars().all(|ch| ch.is_ascii_digit())
                    {
                        in_default = true;
                        cursor += 1;
                        continue;
                    }
                    if in_default {
                        default_text.push(current);
                    } else {
                        head.push(current);
                    }
                    cursor += 1;
                }
                if closed {
                    if in_default {
                        out.push_str(&strip_snippet_placeholders(&default_text));
                    }
                    index = cursor + 1;
                    continue;
                }
            }
        }
        out.push(ch);
        index += 1;
    }
    out
}

/// One parameter of a signature help entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureParameter {
    pub label: String,
    pub documentation: Option<String>,
}

/// One callable signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureInformation {
    pub label: String,
    pub documentation: Option<String>,
    pub parameters: Vec<SignatureParameter>,
}

/// Parsed `textDocument/signatureHelp` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureHelp {
    pub signatures: Vec<SignatureInformation>,
    pub active_signature: usize,
    pub active_parameter: Option<usize>,
}

pub fn parse_signature_help_result(result: &Value) -> Option<SignatureHelp> {
    let signatures_value = result.get("signatures")?.as_array()?;
    let mut signatures = Vec::new();
    let mut raw_indices = Vec::new();
    for (raw_index, value) in signatures_value.iter().enumerate() {
        if let Some(signature) = parse_signature_information(value) {
            signatures.push(signature);
            raw_indices.push(raw_index);
        }
    }
    if signatures.is_empty() {
        return None;
    }
    let requested = result
        .get("activeSignature")
        .and_then(Value::as_u64)
        .map(|index| index as usize)
        .unwrap_or(0);
    // Map the raw LSP index through the filtered list so skipped invalid
    // signatures cannot shift activeSignature/activeParameter.
    let active_signature = raw_indices
        .iter()
        .position(|raw| *raw == requested)
        .unwrap_or_else(|| requested.min(signatures.len() - 1));
    let active_raw = raw_indices[active_signature];
    let active_parameter = result
        .get("activeParameter")
        .and_then(Value::as_u64)
        .map(|index| index as usize)
        .or_else(|| {
            signatures_value
                .get(active_raw)
                .and_then(|signature| signature.get("activeParameter"))
                .and_then(Value::as_u64)
                .map(|index| index as usize)
        })
        .filter(|index| *index < signatures[active_signature].parameters.len());
    Some(SignatureHelp {
        signatures,
        active_signature,
        active_parameter,
    })
}

fn parse_signature_information(value: &Value) -> Option<SignatureInformation> {
    let label = value.get("label")?.as_str()?.to_owned();
    let documentation = value.get("documentation").and_then(parse_documentation);
    let parameters = value
        .get("parameters")
        .and_then(Value::as_array)
        .map(|parameters| {
            parameters
                .iter()
                .map(|parameter| {
                    let label = match parameter.get("label") {
                        Some(Value::String(text)) => text.clone(),
                        Some(Value::Array(range)) if range.len() == 2 => {
                            let start = range[0].as_u64().unwrap_or(0) as u32;
                            let end = range[1].as_u64().unwrap_or(0) as u32;
                            utf16_slice(&label, start, end)
                        }
                        _ => String::new(),
                    };
                    SignatureParameter {
                        label,
                        documentation: parameter.get("documentation").and_then(parse_documentation),
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    Some(SignatureInformation {
        label,
        documentation,
        parameters,
    })
}

fn utf16_slice(text: &str, start: u32, end: u32) -> String {
    let mut units = 0u32;
    let mut out = String::new();
    for ch in text.chars() {
        let width = ch.len_utf16() as u32;
        if units >= start && units + width <= end {
            out.push(ch);
        }
        units += width;
        if units >= end {
            break;
        }
    }
    out
}

/// Optional result of `textDocument/prepareRename`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PrepareRenameResult {
    pub range: Option<LspRange>,
    pub placeholder: Option<String>,
}

pub fn parse_prepare_rename_result(result: &Value) -> Option<PrepareRenameResult> {
    let object = result.as_object()?;
    if object.contains_key("defaultBehavior") {
        return Some(PrepareRenameResult::default());
    }
    let range = object.get("range").and_then(parse_range);
    if range.is_none() && object.contains_key("start") {
        return Some(PrepareRenameResult {
            range: parse_range(result),
            placeholder: None,
        });
    }
    let placeholder = object
        .get("placeholder")
        .and_then(Value::as_str)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);
    if range.is_none() && placeholder.is_none() {
        return None;
    }
    Some(PrepareRenameResult { range, placeholder })
}

/// Formatting options sent with document formatting requests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FormattingOptions {
    pub tab_size: u32,
    pub insert_spaces: bool,
    pub trim_trailing_whitespace: Option<bool>,
    pub insert_final_newline: Option<bool>,
}

impl FormattingOptions {
    pub fn new(tab_size: u32, insert_spaces: bool) -> Self {
        Self {
            tab_size,
            insert_spaces,
            trim_trailing_whitespace: None,
            insert_final_newline: None,
        }
    }

    pub fn to_json(&self) -> Value {
        let mut value = json!({"tabSize": self.tab_size, "insertSpaces": self.insert_spaces});
        if let Some(enabled) = self.trim_trailing_whitespace {
            value["trimTrailingWhitespace"] = json!(enabled);
        }
        if let Some(enabled) = self.insert_final_newline {
            value["insertFinalNewline"] = json!(enabled);
        }
        value
    }
}

/// One text edit inside a `WorkspaceEdit` or formatting response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LspTextEdit {
    pub range: LspRange,
    pub new_text: String,
}

pub fn parse_text_edits_result(result: &Value) -> Vec<LspTextEdit> {
    result
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    Some(LspTextEdit {
                        range: parse_range(item.get("range")?)?,
                        new_text: item.get("newText")?.as_str()?.to_owned(),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SymbolKind {
    File,
    Module,
    Namespace,
    Package,
    Class,
    Method,
    Property,
    Field,
    Constructor,
    Enum,
    Interface,
    Function,
    Variable,
    Constant,
    String,
    Number,
    Boolean,
    Array,
    Object,
    Key,
    Null,
    EnumMember,
    Struct,
    Event,
    Operator,
    TypeParameter,
    #[default]
    Unknown,
}

impl SymbolKind {
    pub fn from_lsp_number(value: i64) -> Self {
        match value {
            1 => Self::File,
            2 => Self::Module,
            3 => Self::Namespace,
            4 => Self::Package,
            5 => Self::Class,
            6 => Self::Method,
            7 => Self::Property,
            8 => Self::Field,
            9 => Self::Constructor,
            10 => Self::Enum,
            11 => Self::Interface,
            12 => Self::Function,
            13 => Self::Variable,
            14 => Self::Constant,
            15 => Self::String,
            16 => Self::Number,
            17 => Self::Boolean,
            18 => Self::Array,
            19 => Self::Object,
            20 => Self::Key,
            21 => Self::Null,
            22 => Self::EnumMember,
            23 => Self::Struct,
            24 => Self::Event,
            25 => Self::Operator,
            26 => Self::TypeParameter,
            _ => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSymbol {
    pub name: String,
    pub detail: Option<String>,
    pub kind: SymbolKind,
    pub range: LspRange,
    pub selection_range: LspRange,
    pub children: Vec<DocumentSymbol>,
    pub deprecated: Option<bool>,
}

pub fn parse_document_symbol_result(result: &Value) -> Vec<DocumentSymbol> {
    result
        .as_array()
        .map(|items| items.iter().filter_map(parse_document_symbol).collect())
        .unwrap_or_default()
}

fn parse_document_symbol(value: &Value) -> Option<DocumentSymbol> {
    let name = value.get("name")?.as_str()?.to_owned();
    let kind = value
        .get("kind")
        .and_then(Value::as_i64)
        .map(SymbolKind::from_lsp_number)
        .unwrap_or_default();
    let detail = value
        .get("detail")
        .and_then(Value::as_str)
        .or_else(|| value.get("containerName").and_then(Value::as_str))
        .map(str::to_owned);
    let (range, selection_range, children) = if value.get("location").is_some() {
        let range = parse_range(value.get("location")?.get("range")?)?;
        (range, range, Vec::new())
    } else {
        let range = parse_range(value.get("range")?)?;
        let selection_range = parse_range(value.get("selectionRange")?)?;
        let children = value
            .get("children")
            .and_then(Value::as_array)
            .map(|items| items.iter().filter_map(parse_document_symbol).collect())
            .unwrap_or_default();
        (range, selection_range, children)
    };
    Some(DocumentSymbol {
        name,
        detail,
        kind,
        range,
        selection_range,
        children,
        deprecated: value.get("deprecated").and_then(Value::as_bool),
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSymbol {
    pub name: String,
    pub kind: SymbolKind,
    pub location: LspLocation,
    pub container_name: Option<String>,
}

pub fn parse_workspace_symbols_result(result: &Value) -> Vec<WorkspaceSymbol> {
    result
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let name = item.get("name")?.as_str()?.to_owned();
                    let kind = item
                        .get("kind")
                        .and_then(Value::as_i64)
                        .map(SymbolKind::from_lsp_number)
                        .unwrap_or_default();
                    let loc = item.get("location")?;
                    let uri = loc.get("uri").and_then(Value::as_str)?;
                    let path = file_uri_to_path(uri)?;
                    let range = loc
                        .get("range")
                        .filter(|value| !value.is_null())
                        .and_then(parse_range)
                        .or_else(|| {
                            item.get("range")
                                .filter(|value| !value.is_null())
                                .and_then(parse_range)
                        })
                        .or_else(|| {
                            item.get("fullRange")
                                .filter(|value| !value.is_null())
                                .and_then(parse_range)
                        })
                        .unwrap_or_default();
                    Some(WorkspaceSymbol {
                        name,
                        kind,
                        location: LspLocation { path, range },
                        container_name: item
                            .get("containerName")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn parse_references_result(result: &Value) -> Vec<LspLocation> {
    parse_definition_result(result)
}

/// Edits grouped per file path, sorted in ascending document order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextDocumentEdit {
    pub path: PathBuf,
    pub edits: Vec<LspTextEdit>,
    /// Optional document version from `documentChanges[].textDocument.version`.
    pub version: Option<i64>,
}

/// Normalized `WorkspaceEdit` supporting both `changes` and
/// `documentChanges` (`TextDocumentEdit`) payloads.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct WorkspaceEdit {
    pub edits: Vec<TextDocumentEdit>,
}

impl WorkspaceEdit {
    pub fn edit_count(&self) -> usize {
        self.edits.iter().map(|document| document.edits.len()).sum()
    }
}

/// Reasons a `WorkspaceEdit` payload cannot be safely applied.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkspaceEditError {
    /// The payload was not a JSON object.
    NotAnObject,
    /// A document URI could not be decoded into a local path.
    InvalidUri(String),
    /// A text edit or edit container was structurally malformed.
    MalformedEdit(String),
    /// A resource operation (`create`/`rename`/`delete` file) was present.
    UnsupportedResourceOperation(String),
}

impl std::fmt::Display for WorkspaceEditError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAnObject => write!(formatter, "workspace edit is not an object"),
            Self::InvalidUri(uri) => write!(formatter, "invalid document URI: {uri}"),
            Self::MalformedEdit(message) => {
                write!(formatter, "malformed workspace edit: {message}")
            }
            Self::UnsupportedResourceOperation(operation) => {
                write!(formatter, "unsupported resource operation: {operation}")
            }
        }
    }
}

impl std::error::Error for WorkspaceEditError {}

/// Strictly parse a `WorkspaceEdit`, returning `None` on any error.
pub fn parse_workspace_edit(value: &Value) -> Option<WorkspaceEdit> {
    parse_workspace_edit_checked(value).ok()
}

/// Strictly parse a `WorkspaceEdit`, reporting malformed payloads and
/// unsupported resource operations instead of silently dropping edits.
///
/// Per the LSP specification, `documentChanges` takes precedence over
/// `changes` when both are present.
pub fn parse_workspace_edit_checked(value: &Value) -> Result<WorkspaceEdit, WorkspaceEditError> {
    let object = value.as_object().ok_or(WorkspaceEditError::NotAnObject)?;
    let mut files: BTreeMap<PathBuf, (PathBuf, Vec<LspTextEdit>, Option<i64>)> = BTreeMap::new();

    let mut add_uri_edits = |uri: &str,
                             edits: &Value,
                             version: Option<i64>|
     -> Result<(), WorkspaceEditError> {
        let path =
            file_uri_to_path(uri).ok_or_else(|| WorkspaceEditError::InvalidUri(uri.to_owned()))?;
        let list = edits.as_array().ok_or_else(|| {
            WorkspaceEditError::MalformedEdit(format!("edits for {uri} must be an array"))
        })?;
        let mut parsed = Vec::with_capacity(list.len());
        for edit in list {
            let range = edit.get("range").and_then(parse_range).ok_or_else(|| {
                WorkspaceEditError::MalformedEdit(format!(
                    "edit for {uri} is missing a valid range"
                ))
            })?;
            let new_text = edit
                .get("newText")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    WorkspaceEditError::MalformedEdit(format!("edit for {uri} is missing newText"))
                })?
                .to_owned();
            parsed.push(LspTextEdit { range, new_text });
        }
        if parsed.is_empty() {
            return Ok(());
        }
        let key = normalize_path_key(&path);
        let entry = files
            .entry(key)
            .or_insert_with(|| (path, Vec::new(), version));
        entry.1.extend(parsed);
        if version.is_some() {
            entry.2 = version;
        }
        Ok(())
    };

    let document_changes = object
        .get("documentChanges")
        .filter(|value| !value.is_null());
    if let Some(document_changes_value) = document_changes {
        let document_changes = document_changes_value.as_array().ok_or_else(|| {
            WorkspaceEditError::MalformedEdit("`documentChanges` must be an array".to_owned())
        })?;
        for change in document_changes {
            let change_object = change.as_object().ok_or_else(|| {
                WorkspaceEditError::MalformedEdit(
                    "`documentChanges` entry must be an object".to_owned(),
                )
            })?;
            if let Some(kind) = change_object.get("kind").and_then(Value::as_str) {
                let target = change_object
                    .get("uri")
                    .or_else(|| change_object.get("newUri"))
                    .or_else(|| change_object.get("oldUri"))
                    .and_then(Value::as_str)
                    .unwrap_or("<unknown>");
                return Err(WorkspaceEditError::UnsupportedResourceOperation(format!(
                    "{kind} {target}"
                )));
            }
            let text_document = change_object
                .get("textDocument")
                .and_then(Value::as_object)
                .ok_or_else(|| {
                    WorkspaceEditError::MalformedEdit(
                        "`documentChanges` entry is missing `textDocument`".to_owned(),
                    )
                })?;
            let uri = text_document
                .get("uri")
                .and_then(Value::as_str)
                .ok_or_else(|| {
                    WorkspaceEditError::MalformedEdit(
                        "`documentChanges` textDocument is missing `uri`".to_owned(),
                    )
                })?;
            let version = match text_document.get("version") {
                None | Some(Value::Null) => None,
                Some(value) => Some(value.as_i64().ok_or_else(|| {
                    WorkspaceEditError::MalformedEdit(
                        "`documentChanges` textDocument version must be an integer".to_owned(),
                    )
                })?),
            };
            let edits = change_object.get("edits").ok_or_else(|| {
                WorkspaceEditError::MalformedEdit(format!(
                    "`documentChanges` entry for {uri} is missing `edits`"
                ))
            })?;
            add_uri_edits(uri, edits, version)?;
        }
    } else if let Some(changes_value) = object.get("changes").filter(|value| !value.is_null()) {
        let changes = changes_value.as_object().ok_or_else(|| {
            WorkspaceEditError::MalformedEdit("`changes` must be an object".to_owned())
        })?;
        for (uri, edits) in changes {
            add_uri_edits(uri, edits, None)?;
        }
    }

    let mut edits: Vec<TextDocumentEdit> = files
        .into_values()
        .map(|(path, mut list, version)| {
            list.sort_by_key(|edit| {
                (
                    edit.range.start.line,
                    edit.range.start.character,
                    edit.range.end.line,
                    edit.range.end.character,
                )
            });
            TextDocumentEdit {
                path,
                edits: list,
                version,
            }
        })
        .collect();
    edits.sort_by(|a, b| a.path.cmp(&b.path));
    Ok(WorkspaceEdit { edits })
}

/// One selectable code action returned by `textDocument/codeAction`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeActionItem {
    pub title: String,
    pub kind: Option<String>,
    pub is_preferred: bool,
    pub edit: Option<WorkspaceEdit>,
    pub command: Option<String>,
}

pub fn parse_code_action_result(result: &Value) -> Vec<CodeActionItem> {
    result
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| {
                    let title = item.get("title")?.as_str()?.trim();
                    if title.is_empty() {
                        return None;
                    }
                    let kind = item
                        .get("kind")
                        .and_then(Value::as_str)
                        .filter(|kind| !kind.is_empty())
                        .map(str::to_owned);
                    let is_preferred = item
                        .get("isPreferred")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let edit = match item.get("edit") {
                        None | Some(Value::Null) => None,
                        Some(edit_value) => match parse_workspace_edit_checked(edit_value) {
                            Ok(edit) => Some(edit),
                            Err(_) => return None,
                        },
                    };
                    let command = item.get("command").and_then(|command| match command {
                        Value::String(name) => Some(name.clone()),
                        Value::Object(object) => object
                            .get("command")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        _ => None,
                    });
                    Some(CodeActionItem {
                        title: title.to_owned(),
                        kind,
                        is_preferred,
                        edit,
                        command,
                    })
                })
                .collect()
        })
        .unwrap_or_default()
}

/// Serialize a diagnostic back into LSP JSON (used as codeAction context).
pub fn diagnostic_to_json(diagnostic: &LspDiagnostic) -> Value {
    let severity = match diagnostic.severity {
        DiagnosticSeverity::Error => 1,
        DiagnosticSeverity::Warning => 2,
        DiagnosticSeverity::Information => 3,
        DiagnosticSeverity::Hint => 4,
    };
    let mut object = json!({
        "range": {
            "start": {"line": diagnostic.range.start.line, "character": diagnostic.range.start.character},
            "end": {"line": diagnostic.range.end.line, "character": diagnostic.range.end.character}
        },
        "severity": severity,
        "message": diagnostic.message
    });
    if let Some(source) = &diagnostic.source {
        object["source"] = Value::String(source.clone());
    }
    if let Some(code) = &diagnostic.code {
        object["code"] = Value::String(code.clone());
    }
    object
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::path_to_file_uri;
    use serde_json::json;

    #[test]
    fn parses_diagnostics_with_severity_and_sources() {
        let params = json!({
            "uri": "file:///workspace/src/main.rs",
            "diagnostics": [
                {
                    "range": {"start": {"line": 2, "character": 4}, "end": {"line": 2, "character": 9}},
                    "severity": 1,
                    "source": "rustc",
                    "code": "E0425",
                    "message": "cannot find value `x`"
                },
                {
                    "range": {"start": {"line": 5, "character": 0}, "end": {"line": 5, "character": 1}},
                    "severity": 2,
                    "message": "unused variable"
                }
            ]
        });
        let (path, diagnostics) = parse_publish_diagnostics(&params).unwrap();
        assert!(path.ends_with("main.rs"));
        assert_eq!(diagnostics.len(), 2);
        assert_eq!(diagnostics[0].severity, DiagnosticSeverity::Error);
        assert_eq!(diagnostics[0].source.as_deref(), Some("rustc"));
        assert_eq!(diagnostics[0].code.as_deref(), Some("E0425"));
        assert_eq!(diagnostics[1].severity, DiagnosticSeverity::Warning);
        assert_eq!(diagnostics[1].range.start.line, 5);
    }

    #[test]
    fn parses_definition_location_and_location_links() {
        let location = json!({
            "uri": "file:///workspace/src/lib.rs",
            "range": {"start": {"line": 10, "character": 4}, "end": {"line": 10, "character": 12}}
        });
        let links = json!([
            {
                "targetUri": "file:///workspace/src/other.rs",
                "targetRange": {"start": {"line": 1, "character": 0}, "end": {"line": 3, "character": 0}},
                "targetSelectionRange": {"start": {"line": 2, "character": 5}, "end": {"line": 2, "character": 8}}
            }
        ]);
        let single = parse_definition_result(&location);
        assert_eq!(single.len(), 1);
        assert!(single[0].path.ends_with("lib.rs"));
        assert_eq!(single[0].range.start.line, 10);

        let from_links = parse_definition_result(&links);
        assert_eq!(from_links.len(), 1);
        assert!(from_links[0].path.ends_with("other.rs"));
        assert_eq!(
            from_links[0].range.start,
            LspPosition {
                line: 2,
                character: 5
            }
        );
        assert!(parse_definition_result(&Value::Null).is_empty());
    }

    #[test]
    fn parses_hover_contents_shapes() {
        let markup = json!({
            "contents": {"kind": "markdown", "value": "```rust\nfn foo() -> i32\n```"},
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}}
        });
        let hover = parse_hover_result(&markup).unwrap();
        assert!(hover.contents.contains("fn foo"));
        assert_eq!(hover.range.unwrap().end.character, 3);

        let marked =
            json!({"contents": [{"language": "rust", "value": "let x: i32"}, "Docs here"]});
        let hover = parse_hover_result(&marked).unwrap();
        assert!(hover.contents.contains("let x: i32"));
        assert!(hover.contents.contains("Docs here"));

        assert!(parse_hover_result(&json!({"contents": []})).is_none());
        assert!(parse_hover_result(&Value::Null).is_none());
    }

    #[test]
    fn maps_language_ids_per_file_extension() {
        let empty = BTreeMap::new();
        assert_eq!(
            lsp_language_id("typescript", Path::new("a.tsx"), &empty),
            "typescriptreact"
        );
        assert_eq!(
            lsp_language_id("typescript", Path::new("a.ts"), &empty),
            "typescript"
        );
        assert_eq!(
            lsp_language_id("javascript", Path::new("a.jsx"), &empty),
            "javascriptreact"
        );
        assert_eq!(
            lsp_language_id("javascript", Path::new("a.js"), &empty),
            "javascript"
        );
        assert_eq!(lsp_language_id("rust", Path::new("a.rs"), &empty), "rust");
        assert_eq!(
            lsp_language_id("python", Path::new("a.py"), &empty),
            "python"
        );
        assert_eq!(
            lsp_language_id("cpp", Path::new("a.c"), &empty),
            "cpp",
            "without an extension mapping C falls back to the language key"
        );
        assert_eq!(
            lsp_language_id("custom", Path::new("a.unknown"), &empty),
            "custom"
        );
    }

    #[test]
    fn maps_language_ids_from_extension_mapping_before_fallbacks() {
        let cpp_ids = BTreeMap::from([
            ("*".to_owned(), "cpp".to_owned()),
            ("c".to_owned(), "c".to_owned()),
            ("h".to_owned(), "cpp".to_owned()),
        ]);
        assert_eq!(lsp_language_id("cpp", Path::new("a.c"), &cpp_ids), "c");
        assert_eq!(
            lsp_language_id("cpp", Path::new("a.H"), &cpp_ids),
            "cpp",
            "extension lookup is case-insensitive"
        );
        assert_eq!(lsp_language_id("cpp", Path::new("a.cpp"), &cpp_ids), "cpp");
        assert_eq!(lsp_language_id("cpp", Path::new("a.h"), &cpp_ids), "cpp");

        let custom = BTreeMap::from([
            ("*".to_owned(), "generic".to_owned()),
            ("foo".to_owned(), "custom-foo".to_owned()),
        ]);
        assert_eq!(
            lsp_language_id("custom", Path::new("a.foo"), &custom),
            "custom-foo",
            "exact extension mapping overrides the wildcard"
        );
        assert_eq!(
            lsp_language_id("custom", Path::new("a.bar"), &custom),
            "generic"
        );
        assert_eq!(
            lsp_language_id("rust", Path::new("a.rs"), &custom),
            "generic",
            "configured mappings take precedence over generic fallbacks"
        );
    }

    #[test]
    fn parses_completion_lists_items_text_edits_and_snippets() {
        let list = json!({
            "isIncomplete": true,
            "items": [
                {
                    "label": "println!",
                    "kind": 15,
                    "detail": "macro",
                    "documentation": {"kind": "markdown", "value": "Print to stdout"},
                    "insertText": "println!(${1:format}, ${2:args});$0",
                    "insertTextFormat": 2,
                    "filterText": "println",
                    "sortText": "0a",
                    "preselect": true
                },
                {
                    "label": "push",
                    "kind": 2,
                    "textEdit": {
                        "range": {"start": {"line": 1, "character": 4}, "end": {"line": 1, "character": 8}},
                        "newText": "push(${1:value})"
                    },
                    "insertTextFormat": 2
                },
                {
                    "label": "replace",
                    "kind": 3,
                    "textEdit": {
                        "replace": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
                        "insert": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
                        "newText": "replace()"
                    }
                }
            ]
        });
        let parsed = parse_completion_result(&list);
        assert!(parsed.is_incomplete);
        assert_eq!(parsed.items.len(), 3);
        let first = &parsed.items[0];
        assert_eq!(first.label, "println!");
        assert_eq!(first.kind, CompletionKind::Snippet);
        assert_eq!(first.documentation.as_deref(), Some("Print to stdout"));
        assert_eq!(first.filter_text.as_deref(), Some("println"));
        assert_eq!(first.sort_text.as_deref(), Some("0a"));
        assert!(first.preselect);
        assert!(first.is_snippet);
        assert_eq!(
            strip_snippet_placeholders(first.insert_text.as_deref().unwrap()),
            "println!(format, args);"
        );
        let second = &parsed.items[1];
        assert_eq!(second.kind, CompletionKind::Method);
        let edit = second.text_edit.as_ref().unwrap();
        assert_eq!(edit.range.start.line, 1);
        assert_eq!(strip_snippet_placeholders(&edit.new_text), "push(value)");
        let third = parsed.items[2].text_edit.as_ref().unwrap();
        assert_eq!(third.range.start.character, 0);
        assert_eq!(third.range.end.character, 3, "replace range is preferred");
        assert_eq!(
            strip_snippet_placeholders("call(${1:foo}, ${2});$0"),
            "call(foo, );"
        );
        assert_eq!(strip_snippet_placeholders("cost \\$5 $1"), "cost $5 ");
        assert_eq!(strip_snippet_placeholders("plain text"), "plain text");

        let array = json!([{"label": "only", "kind": 6}]);
        let parsed = parse_completion_result(&array);
        assert_eq!(parsed.items.len(), 1);
        assert!(!parsed.is_incomplete);
        assert_eq!(parsed.items[0].kind, CompletionKind::Variable);
        assert!(parse_completion_result(&Value::Null).items.is_empty());
    }

    #[test]
    fn parses_signature_help_with_label_ranges_and_active_parameter() {
        let value = json!({
            "signatures": [
                {
                    "label": "fn draw(text: &str, x: i32, y: i32)",
                    "documentation": "Draws text",
                    "parameters": [
                        {"label": "text: &str"},
                        {"label": [20, 26]},
                        {"label": [28, 34], "documentation": {"kind": "markdown", "value": "**y**"}}
                    ]
                }
            ],
            "activeSignature": 0,
            "activeParameter": 1
        });
        let help = parse_signature_help_result(&value).unwrap();
        assert_eq!(help.active_signature, 0);
        assert_eq!(help.active_parameter, Some(1));
        let signature = &help.signatures[0];
        assert_eq!(signature.documentation.as_deref(), Some("Draws text"));
        assert_eq!(signature.parameters[0].label, "text: &str");
        assert_eq!(signature.parameters[1].label, "x: i32");
        assert_eq!(signature.parameters[2].label, "y: i32");
        assert_eq!(
            signature.parameters[2].documentation.as_deref(),
            Some("**y**")
        );
        assert!(parse_signature_help_result(&json!({"signatures": []})).is_none());
        assert!(parse_signature_help_result(&Value::Null).is_none());
    }

    #[test]
    fn parses_prepare_rename_and_workspace_edit_shapes() {
        let range = json!({
            "start": {"line": 1, "character": 2},
            "end": {"line": 1, "character": 5}
        });
        let prepared = parse_prepare_rename_result(&range).unwrap();
        assert_eq!(prepared.range.unwrap().start.character, 2);
        let with_placeholder =
            parse_prepare_rename_result(&json!({"range": range, "placeholder": "old_name"}))
                .unwrap();
        assert_eq!(with_placeholder.placeholder.as_deref(), Some("old_name"));
        assert!(parse_prepare_rename_result(&json!({"defaultBehavior": true})).is_some());
        assert!(parse_prepare_rename_result(&Value::Null).is_none());

        let other_uri = path_to_file_uri(Path::new("/workspace/src/other.rs"));
        let main_uri = path_to_file_uri(Path::new("/workspace/src/main.rs"));
        let edit_value = json!({
            "changes": {
                main_uri.clone(): [
                    {
                        "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 7}},
                        "newText": "renamed"
                    },
                    {
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
                        "newText": "second"
                    }
                ]
            },
            "documentChanges": [
                {
                    "textDocument": {"uri": other_uri.clone(), "version": 2},
                    "edits": [
                        {
                            "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 2}},
                            "newText": "new"
                        }
                    ]
                }
            ]
        });
        let edit = parse_workspace_edit(&edit_value).unwrap();
        assert_eq!(
            edit.edits.len(),
            1,
            "documentChanges takes precedence over changes"
        );
        assert_eq!(edit.edit_count(), 1);
        assert!(
            edit.edits
                .iter()
                .all(|document| document.path.ends_with("other.rs"))
        );
        let other_edit = edit
            .edits
            .iter()
            .find(|document| document.path.ends_with("other.rs"))
            .unwrap();
        assert_eq!(other_edit.edits[0].new_text, "new");
        assert_eq!(other_edit.version, Some(2));

        let changes_only = json!({
            "changes": {
                main_uri: [
                    {
                        "range": {"start": {"line": 3, "character": 4}, "end": {"line": 3, "character": 7}},
                        "newText": "renamed"
                    },
                    {
                        "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 3}},
                        "newText": "second"
                    }
                ]
            }
        });
        let edit = parse_workspace_edit(&changes_only).unwrap();
        assert_eq!(edit.edits.len(), 1);
        assert_eq!(edit.edit_count(), 2);
        let main_edit = &edit.edits[0];
        assert_eq!(main_edit.edits.len(), 2);
        assert_eq!(
            main_edit.edits[0].range.start.line, 0,
            "edits are sorted in document order"
        );
        assert_eq!(main_edit.edits[1].new_text, "renamed");
        assert_eq!(main_edit.version, None);
        assert!(parse_workspace_edit(&Value::Null).is_none());
    }

    #[test]
    fn rejects_malformed_workspace_edits_and_resource_operations() {
        let uri = path_to_file_uri(Path::new("/workspace/src/main.rs"));
        let range = json!({
            "start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 1}
        });

        let missing_new_text = json!({
            "changes": { uri.clone(): [{"range": range}] }
        });
        assert!(matches!(
            parse_workspace_edit_checked(&missing_new_text),
            Err(WorkspaceEditError::MalformedEdit(_))
        ));
        assert!(parse_workspace_edit(&missing_new_text).is_none());

        let bad_range = json!({
            "changes": { uri.clone(): [{"range": {"start": {"line": 0}}, "newText": "x"}] }
        });
        assert!(matches!(
            parse_workspace_edit_checked(&bad_range),
            Err(WorkspaceEditError::MalformedEdit(_))
        ));

        let partial_malformed = json!({
            "changes": {
                uri.clone(): [
                    {"range": range, "newText": "ok"},
                    {"range": range}
                ]
            }
        });
        assert!(parse_workspace_edit_checked(&partial_malformed).is_err());

        let invalid_uri = json!({
            "changes": { "https://example.com/a.rs": [{"range": range, "newText": "x"}] }
        });
        assert!(matches!(
            parse_workspace_edit_checked(&invalid_uri),
            Err(WorkspaceEditError::InvalidUri(_))
        ));

        let bad_edits_shape = json!({
            "documentChanges": [{
                "textDocument": {"uri": uri},
                "edits": "nope"
            }]
        });
        assert!(parse_workspace_edit_checked(&bad_edits_shape).is_err());

        for operation in [
            json!({"kind": "create", "uri": uri}),
            json!({"kind": "rename", "oldUri": uri, "newUri": uri}),
            json!({"kind": "delete", "uri": uri}),
        ] {
            let with_resource = json!({
                "documentChanges": [
                    {
                        "textDocument": {"uri": uri, "version": 1},
                        "edits": [{"range": range, "newText": "x"}]
                    },
                    operation
                ]
            });
            let error = parse_workspace_edit_checked(&with_resource).unwrap_err();
            assert!(
                matches!(error, WorkspaceEditError::UnsupportedResourceOperation(_)),
                "{error}"
            );
            assert!(parse_workspace_edit(&with_resource).is_none());
        }

        let malformed_entry = json!({
            "documentChanges": [{"edits": []}]
        });
        assert!(matches!(
            parse_workspace_edit_checked(&malformed_entry),
            Err(WorkspaceEditError::MalformedEdit(_))
        ));
    }

    #[test]
    fn treats_null_workspace_edit_fields_as_absent() {
        let uri = path_to_file_uri(Path::new("/workspace/src/main.rs"));
        let range = json!({
            "start": {"line": 0, "character": 0},
            "end": {"line": 0, "character": 1}
        });

        // `documentChanges: null` falls back to `changes`.
        let null_document_changes = json!({
            "documentChanges": null,
            "changes": {
                uri.clone(): [{"range": range, "newText": "x"}]
            }
        });
        let edit = parse_workspace_edit_checked(&null_document_changes).expect("valid edit");
        assert_eq!(edit.edit_count(), 1);
        assert_eq!(edit.edits[0].edits[0].new_text, "x");

        // `changes: null` with no documentChanges yields an empty edit.
        let null_changes = json!({"changes": null});
        let edit = parse_workspace_edit_checked(&null_changes).expect("empty edit");
        assert!(edit.edits.is_empty());
        assert_eq!(edit.edit_count(), 0);

        // Both null is also treated as an empty edit.
        let both_null = json!({"documentChanges": null, "changes": null});
        let edit = parse_workspace_edit_checked(&both_null).expect("empty edit");
        assert!(edit.edits.is_empty());

        // Non-null wrong types still fail strictly.
        assert!(matches!(
            parse_workspace_edit_checked(&json!({"documentChanges": "nope"})),
            Err(WorkspaceEditError::MalformedEdit(_))
        ));
        assert!(matches!(
            parse_workspace_edit_checked(&json!({"changes": []})),
            Err(WorkspaceEditError::MalformedEdit(_))
        ));
    }

    #[test]
    fn signature_help_maps_active_indices_across_filtered_signatures() {
        let value = json!({
            "signatures": [
                {"documentation": "invalid entry without label"},
                {
                    "label": "compute(a: i32, b: i32)",
                    "parameters": [{"label": "a: i32"}, {"label": "b: i32"}],
                    "activeParameter": 1
                }
            ],
            "activeSignature": 1
        });
        let help = parse_signature_help_result(&value).unwrap();
        assert_eq!(help.signatures.len(), 1);
        assert_eq!(help.active_signature, 0);
        assert_eq!(help.active_parameter, Some(1));
        assert_eq!(help.signatures[0].label, "compute(a: i32, b: i32)");
    }

    #[test]
    fn parses_code_actions_with_kinds_preferred_and_command_only() {
        let main_uri = path_to_file_uri(Path::new("/workspace/src/main.rs"));
        let value = json!([
            {
                "title": "Add import",
                "kind": "quickfix",
                "isPreferred": true,
                "edit": {
                    "changes": {
                        main_uri: [{
                            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 0}},
                            "newText": "use std::fmt;\n"
                        }]
                    }
                }
            },
            {
                "title": "Extract function",
                "kind": "refactor.extract",
                "edit": {"changes": {}}
            },
            {
                "title": "Open docs",
                "command": {"title": "open", "command": "editor.openDocs"}
            }
        ]);
        let actions = parse_code_action_result(&value);
        assert_eq!(actions.len(), 3);
        assert_eq!(actions[0].title, "Add import");
        assert_eq!(actions[0].kind.as_deref(), Some("quickfix"));
        assert!(actions[0].is_preferred);
        assert_eq!(actions[0].edit.as_ref().unwrap().edit_count(), 1);
        assert_eq!(actions[1].kind.as_deref(), Some("refactor.extract"));
        assert!(!actions[1].is_preferred);
        assert_eq!(actions[2].command.as_deref(), Some("editor.openDocs"));
        assert!(actions[2].edit.is_none());

        let diagnostic = LspDiagnostic {
            range: LspRange {
                start: LspPosition {
                    line: 1,
                    character: 2,
                },
                end: LspPosition {
                    line: 1,
                    character: 4,
                },
            },
            severity: DiagnosticSeverity::Warning,
            message: "unused".to_owned(),
            source: Some("rustc".to_owned()),
            code: Some("W1".to_owned()),
        };
        let json = diagnostic_to_json(&diagnostic);
        assert_eq!(json["severity"], 2);
        assert_eq!(json["source"], "rustc");
        assert_eq!(json["code"], "W1");
        assert_eq!(json["range"]["start"]["character"], 2);
    }

    #[test]
    fn parses_formatting_edits_and_null_results() {
        let edits = parse_text_edits_result(&json!([
            {"range": {"start": {"line": 0, "character": 1}, "end": {"line": 0, "character": 2}}, "newText": "a"},
            {"range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 0}}, "newText": "b"},
            {"range": {}, "newText": "invalid"}
        ]));
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].new_text, "a");
        assert!(parse_text_edits_result(&Value::Null).is_empty());
        assert_eq!(
            FormattingOptions::new(4, true).to_json(),
            json!({"tabSize": 4, "insertSpaces": true})
        );
    }

    #[test]
    fn parses_hierarchical_and_flat_document_symbols() {
        let hierarchical = parse_document_symbol_result(&json!([{
            "name": "Outer", "kind": 5, "detail": "struct", "deprecated": true,
            "range": {"start": {"line": 0, "character": 0}, "end": {"line": 3, "character": 0}},
            "selectionRange": {"start": {"line": 0, "character": 7}, "end": {"line": 0, "character": 12}},
            "children": [{"name": "field", "kind": 8, "range": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 4}}, "selectionRange": {"start": {"line": 1, "character": 0}, "end": {"line": 1, "character": 4}}}]
        }]));
        assert_eq!(hierarchical.len(), 1);
        assert_eq!(hierarchical[0].kind, SymbolKind::Class);
        assert_eq!(hierarchical[0].children[0].name, "field");
        assert_eq!(hierarchical[0].deprecated, Some(true));

        let flat = parse_document_symbol_result(&json!([{
            "name": "method", "kind": 6, "containerName": "Outer",
            "location": {"uri": "file:///tmp/a.rs", "range": {"start": {"line": 4, "character": 0}, "end": {"line": 4, "character": 3}}}
        }]));
        assert_eq!(flat.len(), 1);
        assert_eq!(flat[0].detail.as_deref(), Some("Outer"));
        assert!(flat[0].children.is_empty());
        assert_eq!(flat[0].range, flat[0].selection_range);
    }

    #[test]
    fn parses_workspace_symbols_and_references_tolerantly() {
        let symbols = parse_workspace_symbols_result(&json!([
            {"name": "new", "kind": 12, "location": {"uri": "file:///tmp/new.rs", "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 5}}}},
            {"name": "old", "kind": 12, "containerName": "mod", "location": {"uri": "file:///tmp/old.rs"}, "range": {"start": {"line": 2, "character": 0}, "end": {"line": 2, "character": 3}}},
            {"name": "bad", "kind": 1, "location": {}}, null
        ]));
        assert_eq!(symbols.len(), 2);
        assert_eq!(symbols[0].location.range.start.line, 1);
        assert_eq!(symbols[1].location.range.start.line, 2);
        assert_eq!(symbols[1].container_name.as_deref(), Some("mod"));
        assert_eq!(parse_workspace_symbols_result(&Value::Null).len(), 0);
        let references = parse_references_result(&json!([
            {"uri": "file:///tmp/ref.rs", "range": {"start": {"line": 9, "character": 1}, "end": {"line": 9, "character": 4}}},
            {"uri": "bad://uri", "range": {"start": {"line": 0, "character": 0}, "end": {"line": 0, "character": 1}}}
        ]));
        assert_eq!(references.len(), 1);
    }

    #[test]
    fn parses_workspace_symbol_locations_without_ranges() {
        let symbols = parse_workspace_symbols_result(&json!([
            {"name": "uri-only", "kind": 12, "location": {"uri": "file:///tmp/a.rs"}},
            {
                "name": "null-range-item",
                "kind": 12,
                "location": {"uri": "file:///tmp/b.rs", "range": null},
                "range": {"start": {"line": 7, "character": 0}, "end": {"line": 7, "character": 2}}
            },
            {
                "name": "null-range-full",
                "kind": 12,
                "location": {"uri": "file:///tmp/c.rs", "range": null},
                "fullRange": {"start": {"line": 8, "character": 0}, "end": {"line": 8, "character": 4}}
            },
            {"name": "null-range-none", "kind": 12, "location": {"uri": "file:///tmp/d.rs", "range": null}},
            {
                "name": "legacy",
                "kind": 12,
                "location": {
                    "uri": "file:///tmp/e.rs",
                    "range": {"start": {"line": 9, "character": 1}, "end": {"line": 9, "character": 3}}
                },
                "range": {"start": {"line": 99, "character": 0}, "end": {"line": 99, "character": 1}}
            },
            {"name": "bad-uri", "kind": 12, "location": {"uri": "not-a-file-uri"}},
            {"name": "missing-uri", "kind": 12, "location": {}},
            null,
            42
        ]));
        assert_eq!(symbols.len(), 5);
        let lines: Vec<u32> = symbols
            .iter()
            .map(|symbol| symbol.location.range.start.line)
            .collect();
        assert_eq!(lines, vec![0, 7, 8, 0, 9]);
        assert_eq!(symbols[0].location.path, PathBuf::from("/tmp/a.rs"));
        assert_eq!(symbols[0].location.range, LspRange::default());
        assert_eq!(symbols[3].location.path, PathBuf::from("/tmp/d.rs"));
        assert_eq!(symbols[4].location.range.start.line, 9);
    }
}
