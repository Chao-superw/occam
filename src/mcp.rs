use crate::scanner::{run_scan, ScanOptions};
use crate::verify::run_verify;
use anyhow::Result;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::path::PathBuf;

/// Minimal zero-dependency stdio JSON-RPC 2.0 MCP server (`occam mcp`).
pub fn serve_stdio() -> Result<()> {
    let stdin = io::stdin();
    let mut stdout = io::stdout();

    for line in stdin.lock().lines() {
        let line = line?;
        if let Some(resp) = handle_mcp_line(&line) {
            writeln!(stdout, "{}", serde_json::to_string(&resp)?)?;
            stdout.flush()?;
        }
    }

    Ok(())
}

pub fn handle_mcp_line(line: &str) -> Option<Value> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }

    let req: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(err) => {
            return Some(json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": {
                    "code": -32700,
                    "message": format!("Parse error: {err}")
                }
            }));
        }
    };

    let id = req.get("id").cloned();
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");

    match method {
        "initialize" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "occam",
                    "version": env!("CARGO_PKG_VERSION")
                }
            }
        })),
        "notifications/initialized" | "notifications/cancelled" => None,
        "ping" => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {}
        })),
        "tools/list" => Some(mcp_tools_list_response(id)),
        "tools/call" => handle_tool_call(id, req.get("params")),
        _ => id.map(|req_id| {
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32601, "message": format!("Method not found: {method}") }
            })
        }),
    }
}

fn mcp_tools_list_response(id: Option<Value>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "tools": [
                {
                    "name": "occam_analyze",
                    "description": "Extract AST trust-boundary and over-defensive bloat evidence across TypeScript/JS, Python, Go, Rust, and Java.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "root": { "type": "string", "description": "Workspace root directory" },
                            "path": { "type": "string", "description": "Optional single target file or subdirectory" },
                            "paths": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Optional multiple target files or subdirectories"
                            },
                            "exclude": {
                                "type": "array",
                                "items": { "type": "string" },
                                "description": "Optional glob patterns to exclude"
                            },
                            "diff": { "type": "boolean", "description": "Restrict findings to active git diff hunks" },
                            "diff_base": { "type": "string", "description": "Optional git base ref (e.g. main, HEAD~1)" },
                            "include_generated": { "type": "boolean", "description": "Include generated IDL/OpenAPI files" }
                        }
                    }
                },
                {
                    "name": "occam_verify",
                    "description": "Run auto-detected native project typechecker, compiler, and test gates after L1 surgical cuts (bounded by 120s timeout; arbitrary shell commands are disabled over MCP).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "root": { "type": "string", "description": "Workspace root directory" }
                        }
                    }
                }
            ]
        }
    })
}

fn handle_tool_call(id: Option<Value>, params_opt: Option<&Value>) -> Option<Value> {
    let params = params_opt.cloned().unwrap_or(Value::Null);
    let tool_name = params.get("name").and_then(Value::as_str).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);

    let raw_root = match args.get("root").and_then(Value::as_str) {
        Some(r) => PathBuf::from(r),
        None => match std::env::current_dir() {
            Ok(cwd) => cwd,
            Err(err) => return Some(tool_error(id, format!("failed to resolve cwd: {err}"))),
        },
    };
    let root = match raw_root.canonicalize() {
        Ok(canon) => canon,
        Err(err) => {
            return Some(tool_error(
                id,
                format!("invalid root `{}`: {err}", raw_root.display()),
            ))
        }
    };

    match tool_name {
        "occam_analyze" => Some(exec_mcp_analyze(id, root, &args)),
        "occam_verify" => {
            if args.get("cmd").is_some() {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": -32602,
                        "message": "Arbitrary shell `cmd` is disabled over MCP for security; omit `cmd` to run auto-detected native project gates."
                    }
                }));
            }
            match run_verify(&root, None) {
                Ok(report) => {
                    let text = serde_json::to_string_pretty(&report).unwrap_or_default();
                    Some(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "isError": !report.all_passed,
                            "content": [{ "type": "text", "text": text }]
                        }
                    }))
                }
                Err(err) => Some(tool_error(id, err.to_string())),
            }
        }
        _ => Some(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32602,
                "message": format!("Unknown tool name: `{tool_name}`")
            }
        })),
    }
}

fn exec_mcp_analyze(id: Option<Value>, root: PathBuf, args: &Value) -> Value {
    let mut target_paths = Vec::new();
    if let Some(single) = args.get("path").and_then(Value::as_str) {
        target_paths.push(PathBuf::from(single));
    }
    if let Some(arr) = args.get("paths").and_then(Value::as_array) {
        for item in arr.iter().filter_map(Value::as_str) {
            target_paths.push(PathBuf::from(item));
        }
    }
    let exclude_globs = args
        .get("exclude")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let diff_base = args
        .get("diff_base")
        .and_then(Value::as_str)
        .map(ToString::to_string);
    let diff_only = args.get("diff").and_then(Value::as_bool).unwrap_or(false) || diff_base.is_some();
    let include_generated = args
        .get("include_generated")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let opts = ScanOptions {
        root,
        target_paths,
        diff_only,
        diff_base,
        include_generated,
        exclude_globs,
    };
    match run_scan(&opts) {
        Ok(report) => {
            let text = serde_json::to_string_pretty(&report).unwrap_or_default();
            json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [{ "type": "text", "text": text }]
                }
            })
        }
        Err(err) => tool_error(id, err.to_string()),
    }
}

fn tool_error(id: Option<Value>, msg: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "isError": true,
            "content": [{ "type": "text", "text": msg }]
        }
    })
}
