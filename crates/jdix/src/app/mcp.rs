//! `jdix mcp`: synchronous stdio JSON-RPC 2.0 MCP server exposing read-only jdix tools.
use super::{Context, Result, doctor};
use serde::Deserialize;
use serde_json::{Value, json};
use std::io::{self, BufRead, Write};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

const PROTOCOL_VERSION: &str = "2024-11-05";

/// The hidden first argument of the jdix commands that run a tool. They get `-q` too, but
/// report each input that is locked to another source than declared, on a line that starts
/// with the mark. It is new for each command and comes through stdin, because evaluation
/// can read the environment, and a user or a project can set it. So the text of an error
/// that a flake throws can't have it.
pub const CHILD: &str = "__jdix-mcp-tool";

static MARK: OnceLock<String> = OnceLock::new();

/// Take the mark from stdin, in a command with [CHILD].
pub fn read_mark() {
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_ok() && line.ends_with('\n') {
        line.pop();
        // Nothing else sets it.
        let _ = MARK.set(line);
    }
}

/// How to begin a line about a replaced input, if this command runs a tool.
pub(super) fn mark() -> Option<&'static str> {
    MARK.get().map(String::as_str)
}

fn new_mark() -> String {
    use std::hash::{BuildHasher, RandomState};
    let random = || RandomState::new().hash_one(std::process::id());
    format!("jdix-replaced-input-{:016x}{:016x}: ", random(), random())
}

/// What a tool answers.
struct Answer {
    /// The output of the command, or its error.
    text: std::result::Result<String, String>,
    /// Warnings that the caller must see beside it.
    warnings: Vec<String>,
}

impl From<std::result::Result<String, String>> for Answer {
    fn from(text: std::result::Result<String, String>) -> Self {
        Self {
            text,
            warnings: Vec::new(),
        }
    }
}

#[derive(Deserialize)]
struct Request {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

/// Run the stdio JSON-RPC 2.0 MCP server until stdin reaches EOF.
pub fn run(ctx: &Context) -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    serve(ctx, stdin.lock(), stdout.lock())
}

fn serve<R: BufRead, W: Write>(ctx: &Context, reader: R, mut writer: W) -> Result<()> {
    for line in reader.lines() {
        let line = line?;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(response) = handle_line(ctx, trimmed) {
            writeln!(writer, "{}", super::sorted(response))?;
            writer.flush()?;
        }
    }
    Ok(())
}

/// Process a single JSON-RPC 2.0 line and return the response object, or `None`
/// for notifications (requests without an `id`).
pub(crate) fn handle_line(ctx: &Context, line: &str) -> Option<Value> {
    let req: Request = match serde_json::from_str(line) {
        Ok(req) => req,
        Err(err) => {
            return Some(json_error(
                Value::Null,
                -32700,
                format!("parse error: {err}"),
            ));
        }
    };

    // Notifications carry no `id` and expect no reply.
    let id = req.id?;

    let response = match req.method.as_str() {
        "initialize" => json_ok(
            id,
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "jdix",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        ),
        "ping" => json_ok(id, json!({})),
        "tools/list" => json_ok(id, json!({ "tools": tool_definitions() })),
        "tools/call" => handle_tool_call(ctx, id, &req.params),
        method => json_error(id, -32601, format!("method not found: {method}")),
    };
    Some(response)
}

fn tool_definitions() -> Value {
    let ro = json!({
        "readOnlyHint": true,
        "destructiveHint": false,
        "idempotentHint": true,
        "openWorldHint": false,
    });
    json!([
        {
            "name": "doctor",
            "description": "Check jdix sandbox availability, store root, source cache, binary caches, and nix symlink status",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        },
        {
            "name": "info",
            "description": "Show a flake's description, locked source, and inputs as JSON",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "flake": {
                        "type": "string",
                        "description": "Flake reference (defaults to '.')"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "ls",
            "description": "List a flake's outputs as JSON",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "flake": {
                        "type": "string",
                        "description": "Flake reference (defaults to '.')"
                    },
                    "all_systems": {
                        "type": "boolean",
                        "description": "Include outputs for every system, not only the current host"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "eval",
            "description": "Evaluate a flake attribute or pure Nix expression",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "target": {
                        "type": "string",
                        "description": "Flake reference with an attribute path"
                    },
                    "expr": {
                        "type": "string",
                        "description": "Nix expression to evaluate"
                    },
                    "apply": {
                        "type": "string",
                        "description": "Function expression to apply to the evaluated value"
                    },
                    "raw": {
                        "type": "boolean",
                        "description": "Print a string value without quotes"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "store_info",
            "description": "Show store status, or verified metadata of realised store paths / flake references",
            "annotations": ro,
            "inputSchema": {
                "type": "object",
                "properties": {
                    "refs": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Flake references or store paths (omit for store status)"
                    },
                    "recursive": {
                        "type": "boolean",
                        "description": "Include the full closure when inspecting refs"
                    }
                },
                "additionalProperties": false
            }
        }
    ])
}

fn handle_tool_call(ctx: &Context, id: Value, params: &Value) -> Value {
    let Some(name) = params.get("name").and_then(Value::as_str) else {
        return json_error(id, -32602, "missing tool 'name'".to_owned());
    };
    let args = params
        .get("arguments")
        .cloned()
        .unwrap_or_else(|| json!({}));

    let result = match name {
        "doctor" => call_doctor(ctx).into(),
        "info" => call_info(ctx, &args),
        "ls" => call_ls(ctx, &args),
        "eval" => call_eval(ctx, &args),
        "store_info" => call_store_info(ctx, &args),
        unknown => {
            return json_error(id, -32602, format!("unknown tool '{unknown}'"));
        }
    };

    let failed = result.text.is_err();
    let (Ok(text) | Err(text)) = result.text;
    let mut answer = json!({
        "content": [{ "type": "text", "text": text }],
        "isError": failed
    });
    if !result.warnings.is_empty() {
        // Not in the text of the output, which a flake can choose.
        let warning = format!(
            "Warning from jdix, not part of the output above. flake.lock has inputs from \
             other sources than the flake declares:\n{}",
            result.warnings.join("\n")
        );
        if let Some(content) = answer["content"].as_array_mut() {
            content.push(json!({ "type": "text", "text": warning }));
        }
        answer["_meta"] = json!({ "jdix/warnings": result.warnings });
    }
    json_ok(id, answer)
}

fn call_doctor(ctx: &Context) -> std::result::Result<String, String> {
    let report = doctor::collect(ctx);
    serde_json::to_string_pretty(&report).map_err(|err| err.to_string())
}

fn call_info(ctx: &Context, args: &Value) -> Answer {
    let mut cli_args = vec!["info".to_owned(), "--json".to_owned()];
    if let Some(flake) = args.get("flake").and_then(Value::as_str) {
        cli_args.push(flake.to_owned());
    }
    run_self(ctx, &cli_args)
}

fn call_ls(ctx: &Context, args: &Value) -> Answer {
    let mut cli_args = vec!["ls".to_owned(), "--json".to_owned()];
    if args
        .get("all_systems")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        cli_args.push("--all-systems".to_owned());
    }
    if let Some(flake) = args.get("flake").and_then(Value::as_str) {
        cli_args.push(flake.to_owned());
    }
    run_self(ctx, &cli_args)
}

fn call_eval(ctx: &Context, args: &Value) -> Answer {
    let mut cli_args = vec!["eval".to_owned()];
    let raw = args.get("raw").and_then(Value::as_bool).unwrap_or(false);
    if raw {
        cli_args.push("--raw".to_owned());
    } else {
        cli_args.push("--json".to_owned());
    }
    if let Some(expr) = args.get("expr").and_then(Value::as_str) {
        cli_args.push("--expr".to_owned());
        cli_args.push(expr.to_owned());
    }
    if let Some(apply) = args.get("apply").and_then(Value::as_str) {
        cli_args.push("--apply".to_owned());
        cli_args.push(apply.to_owned());
    }
    if let Some(target) = args.get("target").and_then(Value::as_str) {
        cli_args.push(target.to_owned());
    }
    run_self(ctx, &cli_args)
}

fn call_store_info(ctx: &Context, args: &Value) -> Answer {
    let refs: Vec<String> = args
        .get("refs")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();

    if refs.is_empty() {
        return run_self(ctx, &["store".to_owned(), "status".to_owned()]);
    }

    let mut cli_args = vec!["store".to_owned(), "info".to_owned(), "--json".to_owned()];
    if args
        .get("recursive")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        cli_args.push("--recursive".to_owned());
    }
    cli_args.extend(refs);
    run_self(ctx, &cli_args)
}

fn run_self(ctx: &Context, args: &[String]) -> Answer {
    let mark = new_mark();
    let output = match child(ctx, args, &mark) {
        Ok(output) => output,
        Err(err) => return Err(err).into(),
    };
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (warnings, errors): (Vec<_>, Vec<_>) =
        stderr.lines().partition(|line| line.starts_with(&mark));
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    let errors = errors.join("\n").trim().to_owned();
    let text = if output.status.success() {
        Ok(stdout)
    } else if !errors.is_empty() {
        Err(errors)
    } else if !stdout.is_empty() {
        Err(stdout)
    } else {
        Err(format!("jdix exited with {}", output.status))
    };
    let warnings = warnings.iter().filter_map(|line| line.strip_prefix(&mark));
    Answer {
        text,
        warnings: warnings.map(str::to_owned).collect(),
    }
}

fn child(
    ctx: &Context,
    args: &[String],
    mark: &str,
) -> std::result::Result<std::process::Output, String> {
    let exe = std::env::current_exe().map_err(|err| format!("cannot locate jdix: {err}"))?;
    let mut cmd = Command::new(exe);
    cmd.arg(CHILD).arg("-q");
    if ctx.globals.offline {
        cmd.arg("--offline");
    }
    if let Some(system) = &ctx.globals.system {
        cmd.args(["--system", system]);
    }
    if ctx.globals.no_warn_dirty {
        cmd.arg("--no-warn-dirty");
    }
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut run = || {
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            writeln!(stdin, "{mark}")?;
        }
        child.wait_with_output()
    };
    run().map_err(|err: io::Error| format!("failed to run jdix: {err}"))
}

fn json_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn json_error(id: Value, code: i64, message: String) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::args::Globals;
    use crate::app::config::Config;

    fn test_ctx() -> Context {
        Context {
            globals: Globals::default(),
            config: Config::default(),
            typed: None,
            builders: Default::default(),
            said: Default::default(),
        }
    }

    #[test]
    fn handles_initialize_ping_and_notifications() {
        let ctx = test_ctx();
        let init = handle_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#,
        )
        .unwrap();
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "jdix");
        assert!(init["result"]["capabilities"]["tools"].is_object());

        // Notifications must not emit a response.
        assert!(
            handle_line(
                &ctx,
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            )
            .is_none()
        );

        let ping = handle_line(&ctx, r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#).unwrap();
        assert_eq!(ping["id"], 2);
        assert_eq!(ping["result"], json!({}));
    }

    #[test]
    fn lists_all_read_only_tools() {
        let ctx = test_ctx();
        let resp = handle_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":"list","method":"tools/list"}"#,
        )
        .unwrap();
        let tools = resp["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(names, ["doctor", "info", "ls", "eval", "store_info"]);
        for tool in tools {
            assert_eq!(tool["annotations"]["readOnlyHint"], true);
            assert_eq!(tool["annotations"]["destructiveHint"], false);
        }
    }

    #[test]
    fn calls_doctor_tool_and_rejects_unknown_tools_and_methods() {
        let ctx = test_ctx();
        let resp = handle_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"doctor","arguments":{}}}"#,
        )
        .unwrap();
        assert_eq!(resp["id"], 3);
        assert_eq!(resp["result"]["isError"], false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let parsed: Value = serde_json::from_str(text).unwrap();
        assert!(parsed["checks"].is_array());

        let unknown_tool = handle_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"nope"}}"#,
        )
        .unwrap();
        assert_eq!(unknown_tool["error"]["code"], -32602);

        let unknown_method = handle_line(
            &ctx,
            r#"{"jsonrpc":"2.0","id":5,"method":"resources/list"}"#,
        )
        .unwrap();
        assert_eq!(unknown_method["error"]["code"], -32601);

        let bad_json = handle_line(&ctx, "{not-json").unwrap();
        assert_eq!(bad_json["error"]["code"], -32700);
    }

    #[test]
    fn serve_handles_multi_line_session() {
        let ctx = test_ctx();
        let input = concat!(
            "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{}}\n",
            "{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}\n",
            "{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"tools/list\"}\n",
        );
        let mut out = Vec::new();
        serve(&ctx, input.as_bytes(), &mut out).unwrap();
        let lines: Vec<&str> = std::str::from_utf8(&out).unwrap().lines().collect();
        assert_eq!(lines.len(), 2);
        let first: Value = serde_json::from_str(lines[0]).unwrap();
        let second: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(first["id"], 1);
        assert_eq!(second["id"], 2);
    }
}
