//! Minimal synchronous LSP server for `xray lsp`.
//!
//! Implements JSON-RPC 2.0 over stdin/stdout with the Language Server Protocol
//! subset needed for a diagnostic-only server:
//!
//!   • `initialize` / `initialized` — handshake
//!   • `textDocument/didOpen`  — lint the text sent by the client
//!   • `textDocument/didSave`  — re-lint the file from disk
//!   • `textDocument/didClose` — clear diagnostics for the closed file
//!   • `shutdown` / `exit`     — clean termination
//!
//! The server publishes `textDocument/publishDiagnostics` notifications
//! after every open/save event.  No async runtime is required.

use crate::{config::Config, parser, rules, runner};
use serde_json::{Value, json};
use std::{
    io::{self, BufRead, BufWriter, Write},
    path::{Path, PathBuf},
};

const SERVER_NAME: &str = "xray";
const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Run the LSP server loop on stdin/stdout until `exit` is received.
pub fn run_lsp() {
    if let Err(error) = run_lsp_with_config(None) {
        eprintln!("xray: {error}");
    }
}

/// When provided, the CLI config overrides discovery in the LSP workspace.
pub fn run_lsp_with_config(config_path: Option<&Path>) -> anyhow::Result<()> {
    let explicit = config_path.map(Config::from_file).transpose()?;
    let cwd = std::env::current_dir()?;
    let mut root = cwd.clone();
    let mut discovered = Config::default();

    let stdin = io::stdin();
    let stdout = io::stdout();

    let mut reader = io::BufReader::new(stdin.lock());
    let mut writer = BufWriter::new(stdout.lock());

    let mut shutdown_requested = false;

    while let Some(raw) = read_message(&mut reader) {
        let msg: Value = match serde_json::from_str(&raw) {
            Ok(v) => v,
            Err(_) => continue, // malformed JSON — skip silently
        };

        let method = msg["method"].as_str().unwrap_or("");
        let id = msg.get("id").cloned(); // present on requests, absent on notifications
        let params = &msg["params"];

        match method {
            // ── Lifecycle ────────────────────────────────────────────────────
            "initialize" => {
                root = workspace_root(params).unwrap_or_else(|| cwd.clone());
                if explicit.is_none() {
                    discovered = Config::from_dir(&root.to_string_lossy())?;
                }
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": {
                        "capabilities": {
                            "textDocumentSync": {
                                "openClose": true,
                                // 0 = None (no incremental sync — we re-lint whole files)
                                "change": 0,
                                "save": { "includeText": false }
                            }
                        },
                        "serverInfo": {
                            "name": SERVER_NAME,
                            "version": SERVER_VERSION,
                        }
                    }
                });
                write_message(&mut writer, &response.to_string());
            }

            "initialized" => {} // notification — no response needed

            "shutdown" => {
                shutdown_requested = true;
                let response = json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": null
                });
                write_message(&mut writer, &response.to_string());
            }

            "exit" => break,

            // ── Document sync ─────────────────────────────────────────────────
            "textDocument/didOpen" => {
                let uri = params["textDocument"]["uri"].as_str().unwrap_or("");
                let text = params["textDocument"]["text"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let path = uri_to_path(uri);
                let diags = lint_parsed(
                    parser::parse_source(text),
                    path.as_deref().unwrap_or(uri),
                    &root,
                    explicit.as_ref().unwrap_or(&discovered),
                );
                let notif = publish_diagnostics_notification(uri, diags);
                write_message(&mut writer, &notif.to_string());
            }

            "textDocument/didSave" => {
                let uri = params["textDocument"]["uri"].as_str().unwrap_or("");
                if let Some(path) = uri_to_path(uri) {
                    let diags = lint_parsed(
                        parser::parse_file(&path),
                        &path,
                        &root,
                        explicit.as_ref().unwrap_or(&discovered),
                    );
                    let notif = publish_diagnostics_notification(uri, diags);
                    write_message(&mut writer, &notif.to_string());
                }
            }

            "textDocument/didClose" => {
                // Clear diagnostics for files the user has closed.
                let uri = params["textDocument"]["uri"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let notif = publish_diagnostics_notification(&uri, vec![]);
                write_message(&mut writer, &notif.to_string());
            }

            _ => {
                // Unknown method — send MethodNotFound for requests, ignore notifications
                if let Some(req_id) = id
                    && !shutdown_requested
                {
                    let err = json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": {
                            "code": -32601,
                            "message": format!("Method not found: {method}")
                        }
                    });
                    write_message(&mut writer, &err.to_string());
                }
            }
        }
    }
    Ok(())
}

// ── JSON-RPC framing ──────────────────────────────────────────────────────────

/// Read one LSP message from `reader`.
/// Returns `None` on EOF or read error.
///
/// Format:
/// ```text
/// Content-Length: <bytes>\r\n
/// \r\n
/// <json body>
/// ```
pub fn read_message(reader: &mut impl BufRead) -> Option<String> {
    // Parse headers until we find Content-Length
    let mut content_length: Option<usize> = None;

    loop {
        let mut line = String::new();
        match reader.read_line(&mut line) {
            Ok(0) => return None, // EOF
            Err(_) => return None,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            break; // blank line separates headers from body
        }
        // Header names are case-insensitive; some clients send `content-length`.
        if let Some((name, val)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("Content-Length")
        {
            content_length = val.trim().parse().ok();
        }
    }

    let len = content_length?;
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    String::from_utf8(body).ok()
}

/// Write one LSP message to `writer` with the correct Content-Length header.
fn write_message(writer: &mut impl Write, json: &str) {
    let body = json.as_bytes();
    let header = format!("Content-Length: {}\r\n\r\n", body.len());
    writer.write_all(header.as_bytes()).ok();
    writer.write_all(body).ok();
    writer.flush().ok();
}

// ── diagnostics ───────────────────────────────────────────────────────────────

fn lint_parsed(
    parsed: anyhow::Result<parser::ParsedFile>,
    path: &str,
    root: &Path,
    config: &Config,
) -> Vec<Value> {
    let Ok(parsed) = parsed else {
        return vec![];
    };
    let relative = runner::project_relative_path(path, root);
    let mut diags = rules::run_all_with_context(&parsed, path, config, None, relative.as_ref());
    runner::apply_config_filters(&mut diags, config);
    xray_diags_to_lsp(diags, &parsed.source)
}

fn xray_diags_to_lsp(diags: Vec<crate::diagnostic::Diagnostic>, source: &str) -> Vec<Value> {
    use crate::diagnostic::Severity;
    let source_lines: Vec<&str> = source.lines().collect();
    diags
        .into_iter()
        .map(|d| {
            // LSP lines are 0-based and character offsets are UTF-16 code
            // units by default; tree-sitter reports UTF-8 byte columns.
            let line = d.line.saturating_sub(1) as u32;
            let line_text = source_lines.get(line as usize).copied().unwrap_or("");
            let col = utf16_column(line_text, d.column);
            let end = line_text.encode_utf16().count() as u32;

            let severity_code: u32 = match d.severity {
                Severity::Error => 1,
                Severity::Warning => 2,
                Severity::Hint => 4, // LSP: 3 = Information, 4 = Hint
            };

            let mut lsp_diag = json!({
                "range": {
                    "start": { "line": line, "character": col },
                    // End at EOL — we don't track token end positions
                    "end":   { "line": line, "character": end }
                },
                "severity": severity_code,
                "code": d.rule_id,
                "source": "xray",
                "message": d.message,
            });

            // Attach the docs URL as a related information link if present
            if let Some(url) = &d.url {
                lsp_diag["codeDescription"] = json!({ "href": url });
            }

            lsp_diag
        })
        .collect()
}

/// Convert a 1-based tree-sitter byte column to a 0-based LSP UTF-16 column.
fn utf16_column(line_text: &str, column: usize) -> u32 {
    let mut byte = column.saturating_sub(1).min(line_text.len());
    while !line_text.is_char_boundary(byte) {
        byte = byte.saturating_sub(1);
    }
    line_text[..byte].encode_utf16().count() as u32
}

fn publish_diagnostics_notification(uri: &str, diagnostics: Vec<Value>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "textDocument/publishDiagnostics",
        "params": {
            "uri": uri,
            "diagnostics": diagnostics,
        }
    })
}

// ── URI helpers ───────────────────────────────────────────────────────────────

fn workspace_root(params: &Value) -> Option<PathBuf> {
    let uri_path = |uri: &Value| uri.as_str().and_then(uri_to_path).map(PathBuf::from);
    params["workspaceFolders"]
        .as_array()
        .and_then(|folders| folders.iter().find_map(|folder| uri_path(&folder["uri"])))
        .or_else(|| uri_path(&params["rootUri"]))
        .or_else(|| params["rootPath"].as_str().map(PathBuf::from))
}

/// Convert a `file://` URI to a filesystem path.
/// Returns `None` for non-file URIs (e.g. `untitled:`, `git://`).
pub fn uri_to_path(uri: &str) -> Option<String> {
    let path = uri.strip_prefix("file://")?;
    // On Windows, strip the leading slash before the drive letter
    #[cfg(windows)]
    let path = path.trim_start_matches('/');
    // Decode %20-style percent-encoding for common characters
    Some(percent_decode(path))
}

/// Decode percent-escapes into bytes, then interpret the result as UTF-8.
///
/// Decoding each escape straight into a `char` treated the byte as Latin-1, so
/// a path containing `%C3%A9` came back as `Ã©` rather than `é` and the file
/// could not be opened.
fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok();
            // A malformed escape is kept verbatim rather than dropped.
            if let Some(byte) = hex.and_then(|h| u8::from_str_radix(h, 16).ok()) {
                out.push(byte);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

// ── unit tests ────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn make_message(body: &str) -> Vec<u8> {
        let mut msg = format!("Content-Length: {}\r\n\r\n", body.len()).into_bytes();
        msg.extend_from_slice(body.as_bytes());
        msg
    }

    #[test]
    fn read_message_parses_content_length() {
        let body = r#"{"jsonrpc":"2.0","method":"initialized","params":{}}"#;
        let raw = make_message(body);
        let mut reader = io::BufReader::new(Cursor::new(raw));
        let result = read_message(&mut reader).expect("should parse");
        assert_eq!(result, body);
    }

    #[test]
    fn read_message_returns_none_on_eof() {
        let mut reader = io::BufReader::new(Cursor::new(b"" as &[u8]));
        assert!(read_message(&mut reader).is_none());
    }

    #[test]
    fn read_message_handles_extra_headers() {
        let body = r#"{"method":"exit"}"#;
        let raw = format!(
            "Content-Type: application/vscode-jsonrpc; charset=utf-8\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        let mut reader = io::BufReader::new(Cursor::new(raw.into_bytes()));
        let result = read_message(&mut reader).expect("should parse");
        assert_eq!(result, body);
    }

    #[test]
    fn uri_to_path_strips_file_scheme() {
        assert_eq!(
            uri_to_path("file:///home/user/project/analysis.py"),
            Some("/home/user/project/analysis.py".to_string())
        );
    }

    #[test]
    fn uri_to_path_returns_none_for_non_file() {
        assert!(uri_to_path("untitled:Untitled-1").is_none());
        assert!(uri_to_path("git://github.com/foo/bar").is_none());
    }

    #[test]
    fn uri_to_path_decodes_percent_encoding() {
        assert_eq!(
            uri_to_path("file:///home/user/my%20project/file.py"),
            Some("/home/user/my project/file.py".to_string())
        );
    }

    #[test]
    fn xray_diag_severity_maps_to_lsp_codes() {
        use crate::diagnostic::{Diagnostic, Severity};
        let diags = vec![
            Diagnostic::new("XR001", Severity::Error, "f.py", 1, 1, "err"),
            Diagnostic::new("XR002", Severity::Warning, "f.py", 2, 1, "warn"),
            Diagnostic::new("XR003", Severity::Hint, "f.py", 3, 1, "hint"),
        ];
        let lsp = xray_diags_to_lsp(diags, "x\nx\nx\n");
        assert_eq!(lsp[0]["severity"], 1); // Error
        assert_eq!(lsp[1]["severity"], 2); // Warning
        assert_eq!(lsp[2]["severity"], 4); // Hint
    }

    #[test]
    fn xray_diag_line_converted_to_zero_based() {
        use crate::diagnostic::{Diagnostic, Severity};
        let d = Diagnostic::new("XR001", Severity::Warning, "f.py", 10, 5, "msg");
        let source = "0123456789\n".repeat(10);
        let lsp = xray_diags_to_lsp(vec![d], &source);
        assert_eq!(lsp[0]["range"]["start"]["line"], 9); // 10 - 1
        assert_eq!(lsp[0]["range"]["start"]["character"], 4); // 5 - 1
    }

    #[test]
    fn xray_diag_column_is_converted_from_utf8_bytes_to_utf16() {
        use crate::diagnostic::{Diagnostic, Severity};
        let source = "import numpy as np\n\"é\"; x = np.zeros((2, 2))\n";
        // `n` in `np.zeros` starts at UTF-8 byte 10 (1-based column 11), but
        // only nine UTF-16 code units precede it.
        let d = Diagnostic::new("NP003", Severity::Hint, "f.py", 2, 11, "msg");
        let lsp = xray_diags_to_lsp(vec![d], source);
        assert_eq!(lsp[0]["range"]["start"]["character"], 9);
    }

    #[test]
    fn lsp_range_end_uses_actual_utf16_line_length() {
        use crate::diagnostic::{Diagnostic, Severity};
        let source = format!("{}😎x\n", "a".repeat(1_000));
        let diag = Diagnostic::new("NP003", Severity::Hint, "f.py", 1, 1_005, "msg");
        let lsp = xray_diags_to_lsp(vec![diag], &source);
        assert_eq!(lsp[0]["range"]["start"]["character"], 1_002);
        assert_eq!(lsp[0]["range"]["end"]["character"], 1_003);
    }
}
