//! `jdix mcp`: stdio JSON-RPC 2.0 MCP server exposing read-only jdix tools. It runs one
//! tool at a time. Meanwhile it answers what needs no tool, and ends one that is cancelled.
use super::{Context, Result};
use rustix::process::{Pid, Signal, getpgrp, getpid, kill_process_group};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::thread;
use std::time::{Duration, Instant};

const PROTOCOL_VERSION: &str = "2024-11-05";

/// The hidden first argument of the jdix commands that run a tool. They get `-q` too, but
/// report each input that is locked to another source than declared, on a line that starts
/// with the mark. It is new for each command and comes through stdin, because evaluation
/// can read the environment, and a user or a project can set it. So the text of an error
/// that a flake throws can't have it.
pub const CHILD: &str = "__jdix-mcp-tool";

/// How long a cancelled command and what it started, such as Git, have to clean up.
const GRACE: Duration = Duration::from_secs(2);

/// How many tool calls can wait for their turn. A client could fill the memory otherwise.
const MAX_WAITING: usize = 1000;

static MARK: OnceLock<String> = OnceLock::new();

/// Take the mark from stdin, in a command with [CHILD]. The server keeps stdin open, so its
/// end means that the server is gone and nobody wants the answer.
pub fn read_mark() {
    let mut line = String::new();
    if io::stdin().read_line(&mut line).is_ok() && line.ends_with('\n') {
        line.pop();
        // Nothing else sets it.
        let _ = MARK.set(line);
        thread::spawn(|| {
            let _ = io::copy(&mut io::stdin(), &mut io::sink());
            // The server makes a group for each command. One started by hand is in another.
            if getpgrp() == getpid() {
                let _ = kill_process_group(getpid(), Signal::TERM);
            }
            std::process::exit(1);
        });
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
    serve(ctx, BufReader::new(io::stdin()), io::stdout().lock())
}

/// What the server waits for.
enum Event {
    Line(io::Result<String>),
    /// The client sends nothing more.
    End,
    /// Both output streams of the command with this number.
    Output(u64, io::Result<[Vec<u8>; 2]>),
}

struct Server<'a, W> {
    ctx: &'a Context,
    writer: W,
    events: Receiver<Event>,
    sender: Sender<Event>,
    /// Lines that came while a tool ran and need one too.
    waiting: VecDeque<io::Result<String>>,
    ended: bool,
    /// How many commands were started.
    started: u64,
}

fn serve<R, W>(ctx: &Context, reader: R, writer: W) -> Result<()>
where
    R: BufRead + Send + 'static,
    W: Write,
{
    let (sender, events) = channel();
    let lines = sender.clone();
    thread::spawn(move || {
        for line in reader.lines() {
            let failed = line.is_err();
            if lines.send(Event::Line(line)).is_err() || failed {
                return;
            }
        }
        let _ = lines.send(Event::End);
    });
    let mut server = Server {
        ctx,
        writer,
        events,
        sender,
        waiting: VecDeque::new(),
        ended: false,
        started: 0,
    };
    while let Some(line) = server.next()? {
        server.answer(&line)?;
    }
    Ok(())
}

impl<W: Write> Server<'_, W> {
    fn next(&mut self) -> io::Result<Option<String>> {
        loop {
            if let Some(line) = self.waiting.pop_front() {
                return line.map(Some);
            }
            if self.ended {
                return Ok(None);
            }
            match self.events.recv() {
                Ok(Event::Line(line)) => return line.map(Some),
                Ok(Event::End) | Err(_) => self.ended = true,
                // Of a command that was cancelled.
                Ok(Event::Output(..)) => {}
            }
        }
    }

    fn send(&mut self, response: Value) -> io::Result<()> {
        writeln!(self.writer, "{}", super::sorted(response))?;
        self.writer.flush()
    }

    fn answer(&mut self, line: &str) -> io::Result<()> {
        let response = match read(line) {
            Message::Nothing | Message::Cancel(_) => None,
            Message::Answer(response) => Some(response),
            Message::Call(id, params) => self.call(id, &params)?,
        };
        response.map_or(Ok(()), |response| self.send(response))
    }

    /// Take a line that comes while the tool for the request `running` runs. Whether it
    /// cancels that request.
    fn meanwhile(&mut self, line: io::Result<String>, running: &Value) -> io::Result<bool> {
        let message = line.as_deref().map(read);
        match message {
            Ok(Message::Nothing) => {}
            Ok(Message::Answer(response)) => self.send(response)?,
            Ok(Message::Cancel(id)) if id == *running => return Ok(true),
            Ok(Message::Cancel(id)) => self.waiting.retain(|line| {
                !matches!(line.as_deref().map(read), Ok(Message::Call(other, _)) if other == id)
            }),
            Ok(Message::Call(id, _)) if self.waiting.len() >= MAX_WAITING => {
                let message = format!(
                    "{MAX_WAITING} tool calls are waiting already; send this one again later"
                );
                self.send(json_error(id, -32000, message))?;
            }
            Ok(Message::Call(..)) | Err(_) => self.waiting.push_back(line),
        }
        Ok(false)
    }

    /// The response to a tool call. None if it was cancelled.
    fn call(&mut self, id: Value, params: &Value) -> io::Result<Option<Value>> {
        // The client may have cancelled it already.
        while let Ok(event) = self.events.try_recv() {
            match event {
                Event::Line(line) => {
                    if self.meanwhile(line, &id)? {
                        return Ok(None);
                    }
                }
                Event::Output(..) => {}
                Event::End => self.ended = true,
            }
        }
        let Some(name) = params.get("name").and_then(Value::as_str) else {
            let message = "missing tool 'name'".to_owned();
            return Ok(Some(json_error(id, -32602, message)));
        };
        let none = json!({});
        let args = params.get("arguments").unwrap_or(&none);
        let command = match name {
            "doctor" => vec!["doctor".to_owned(), "--json".to_owned()],
            "info" => info(args),
            "ls" => ls(args),
            "eval" => eval(args),
            "store_info" => store_info(args),
            unknown => {
                let message = format!("unknown tool '{unknown}'");
                return Ok(Some(json_error(id, -32602, message)));
            }
        };
        let mark = new_mark();
        let answer = match start(self.ctx, &command, &mark) {
            Ok(child) => match self.output(child, &id)? {
                Some(output) => output.map(|output| {
                    let mut answer = answer(&output, &mark);
                    if name == "doctor"
                        && let Some(report) = doctor_report(&output)
                    {
                        answer.text = Ok(report);
                    }
                    answer
                }),
                None => return Ok(None),
            },
            Err(err) => Err(err),
        };
        let answer = answer.unwrap_or_else(|err| Err(format!("failed to run jdix: {err}")).into());
        Ok(Some(tool_result(id, answer)))
    }

    /// Wait for the command of the request `id`. None if it was cancelled.
    fn output(&mut self, mut child: Child, id: &Value) -> io::Result<Option<io::Result<Output>>> {
        // Until this function ends, or the command would.
        let _stdin = child.stdin.take();
        self.started += 1;
        let number = self.started;
        let streams = (child.stdout.take(), child.stderr.take());
        let sender = self.sender.clone();
        thread::spawn(move || sender.send(Event::Output(number, read_both(streams))));

        let mut kill_at: Option<Instant> = None;
        let result = loop {
            let event = match kill_at {
                None => self
                    .events
                    .recv()
                    .map_err(|_| RecvTimeoutError::Disconnected),
                // It would still return what the client keeps sending.
                Some(at) if at <= Instant::now() => Err(RecvTimeoutError::Timeout),
                Some(at) => {
                    (self.events).recv_timeout(at.saturating_duration_since(Instant::now()))
                }
            };
            match event {
                Ok(Event::Output(of, output)) if of == number => break output,
                Ok(Event::Output(..)) => {}
                Ok(Event::End) => self.ended = true,
                Ok(Event::Line(line)) => match self.meanwhile(line, id) {
                    Ok(false) => {}
                    Ok(true) => {
                        kill_at.get_or_insert_with(|| Instant::now() + GRACE);
                        stop(&child, Signal::TERM);
                    }
                    Err(err) => {
                        stop(&child, Signal::TERM);
                        return Err(err);
                    }
                },
                // What still has the output open isn't worth more time.
                Err(_) => {
                    stop(&child, Signal::KILL);
                    break Ok(Default::default());
                }
            }
        };
        // Only now can another process get its id.
        let status = child.wait();
        if kill_at.is_some() {
            return Ok(None);
        }
        Ok(Some(result.and_then(|[stdout, stderr]| {
            Ok(Output {
                status: status?,
                stdout,
                stderr,
            })
        })))
    }
}

/// Signal a command that has not been waited for, and what it started.
fn stop(child: &Child, signal: Signal) {
    let _ = kill_process_group(Pid::from_child(child), signal);
}

fn read_both(
    (stdout, stderr): (Option<impl Read>, Option<impl Read + Send>),
) -> io::Result<[Vec<u8>; 2]> {
    fn all(stream: Option<impl Read>) -> io::Result<Vec<u8>> {
        let mut bytes = Vec::new();
        if let Some(mut stream) = stream {
            stream.read_to_end(&mut bytes)?;
        }
        Ok(bytes)
    }
    thread::scope(|scope| {
        let stderr = scope.spawn(|| all(stderr));
        let stdout = all(stdout)?;
        let stderr = stderr
            .join()
            .map_err(|_| io::Error::other("could not read the errors"))??;
        Ok([stdout, stderr])
    })
}

/// What a line from the client asks for.
enum Message {
    /// A notification that changes nothing, or an empty line.
    Nothing,
    /// The client no longer wants the answer to the request with this id.
    Cancel(Value),
    /// A request that needs no tool, with its response.
    Answer(Value),
    /// A tool call, with its id and parameters.
    Call(Value, Value),
}

/// Read a single JSON-RPC 2.0 line.
fn read(line: &str) -> Message {
    let line = line.trim();
    if line.is_empty() {
        return Message::Nothing;
    }
    let mut req: Request = match serde_json::from_str(line) {
        Ok(req) => req,
        Err(err) => {
            return Message::Answer(json_error(
                Value::Null,
                -32700,
                format!("parse error: {err}"),
            ));
        }
    };

    // Notifications carry no `id` and expect no reply.
    let Some(id) = req.id else {
        return match req.params.get_mut("requestId").map(Value::take) {
            Some(id) if req.method == "notifications/cancelled" => Message::Cancel(id),
            _ => Message::Nothing,
        };
    };

    Message::Answer(match req.method.as_str() {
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
        "tools/call" => return Message::Call(id, req.params),
        method => json_error(id, -32601, format!("method not found: {method}")),
    })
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

fn tool_result(id: Value, result: Answer) -> Value {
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

/// The report of `jdix doctor --json`, which fails if it finds a problem. That is an
/// answer too.
fn doctor_report(output: &Output) -> Option<String> {
    let text = std::str::from_utf8(&output.stdout).ok()?.trim();
    let report: Value = serde_json::from_str(text).ok()?;
    report["checks"].is_array().then(|| text.to_owned())
}

fn info(args: &Value) -> Vec<String> {
    let mut cli_args = vec!["info".to_owned(), "--json".to_owned()];
    if let Some(flake) = args.get("flake").and_then(Value::as_str) {
        cli_args.push(flake.to_owned());
    }
    cli_args
}

fn ls(args: &Value) -> Vec<String> {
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
    cli_args
}

fn eval(args: &Value) -> Vec<String> {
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
    cli_args
}

fn store_info(args: &Value) -> Vec<String> {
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
        return vec!["store".to_owned(), "status".to_owned()];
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
    cli_args
}

/// What a command with this mark that has ended answers.
fn answer(output: &Output, mark: &str) -> Answer {
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (warnings, errors): (Vec<_>, Vec<_>) =
        stderr.lines().partition(|line| line.starts_with(mark));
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
    let warnings = warnings.iter().filter_map(|line| line.strip_prefix(mark));
    Answer {
        text,
        warnings: warnings.map(str::to_owned).collect(),
    }
}

/// Start a jdix command in its own process group.
fn start(ctx: &Context, args: &[String], mark: &str) -> io::Result<Child> {
    let exe = std::env::current_exe()?;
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
        .stderr(Stdio::piped())
        .process_group(0);
    let mut child = cmd.spawn()?;
    if let Some(stdin) = &mut child.stdin {
        writeln!(stdin, "{mark}")?;
    }
    Ok(child)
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

    /// The answer to one line.
    fn handle_line(ctx: &Context, line: &'static str) -> Option<Value> {
        let mut out = Vec::new();
        serve(ctx, line.as_bytes(), &mut out).unwrap();
        (!out.is_empty()).then(|| serde_json::from_slice(&out).unwrap())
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
    fn rejects_unknown_tools_and_methods() {
        let ctx = test_ctx();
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

    /// The cancel can come right after the call, before the server takes the call.
    #[test]
    fn a_cancel_that_is_there_already_counts() {
        let ctx = test_ctx();
        let (sender, events) = channel();
        let line = |line: Value| sender.send(Event::Line(Ok(line.to_string()))).unwrap();
        let cancel = |id| {
            line(json!({"method": "notifications/cancelled", "params": {"requestId": id}}));
        };
        cancel(2);
        line(json!({"id": 9, "method": "ping"}));
        cancel(1);
        line(json!({"id": 8, "method": "ping"}));
        let mut server = Server {
            ctx: &ctx,
            writer: Vec::new(),
            events,
            sender: sender.clone(),
            waiting: VecDeque::new(),
            ended: false,
            started: 0,
        };
        for tool in ["doctor", "nope"] {
            let call = json!({"id": 1, "method": "tools/call", "params": {"name": tool}});
            server.answer(&call.to_string()).unwrap();
            let answers = String::from_utf8(std::mem::take(&mut server.writer)).unwrap();
            let answers: Vec<Value> = (answers.lines())
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            assert_eq!(answers, [json_ok(json!(9), json!({}))], "{tool}");
            assert_eq!(server.started, 0);
            // The rest stays for later.
            let next: Value = serde_json::from_str(&server.next().unwrap().unwrap()).unwrap();
            assert_eq!(next["id"], 8);
            line(json!({"id": 9, "method": "ping"}));
            cancel(1);
            line(json!({"id": 8, "method": "ping"}));
        }
    }

    #[test]
    fn only_so_many_calls_wait() {
        let ctx = test_ctx();
        let (sender, events) = channel();
        let mut server = Server {
            ctx: &ctx,
            writer: Vec::new(),
            events,
            sender,
            waiting: VecDeque::new(),
            ended: false,
            started: 0,
        };
        let running = json!("running");
        let call = |id: usize| {
            let call = json!({"id": id, "method": "tools/call", "params": {"name": "ls"}});
            Ok(call.to_string())
        };
        for id in 0..MAX_WAITING {
            assert!(!server.meanwhile(call(id), &running).unwrap());
        }
        assert!(server.writer.is_empty());
        assert!(!server.meanwhile(call(MAX_WAITING), &running).unwrap());
        let answer: Value = serde_json::from_slice(&server.writer).unwrap();
        assert_eq!(answer["id"], MAX_WAITING);
        assert_eq!(answer["error"]["code"], -32000);

        // One that is cancelled makes room, and the call that runs can still be cancelled.
        server.writer.clear();
        let cancel = |id: Value| {
            let params = json!({"requestId": id});
            Ok(json!({"method": "notifications/cancelled", "params": params}).to_string())
        };
        assert!(!server.meanwhile(cancel(json!(0)), &running).unwrap());
        assert!(!server.meanwhile(call(MAX_WAITING), &running).unwrap());
        assert!(server.writer.is_empty());
        assert_eq!(server.waiting.len(), MAX_WAITING);
        assert!(server.meanwhile(cancel(running.clone()), &running).unwrap());
    }

    /// A client that sends another request for each answer.
    struct Busy(Sender<Event>, Instant);

    impl Write for Busy {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            Ok(bytes.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            // Otherwise a failure would never end.
            if self.1.elapsed() < 5 * GRACE {
                let ping = json!({"id": 2, "method": "ping"}).to_string();
                self.0.send(Event::Line(Ok(ping))).unwrap();
            }
            Ok(())
        }
    }

    #[test]
    fn a_busy_client_does_not_keep_a_cancelled_command() {
        let ctx = test_ctx();
        let (sender, events) = channel();
        let started = Instant::now();
        let mut server = Server {
            ctx: &ctx,
            writer: Busy(sender.clone(), started),
            events,
            sender: sender.clone(),
            waiting: VecDeque::new(),
            ended: false,
            started: 0,
        };
        let child = Command::new("/bin/sh")
            .args(["-c", "trap '' TERM; echo; while :; do sleep 1; done"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .process_group(0)
            .spawn();
        let mut child = child.unwrap();
        // It ignores the signal from here on.
        let stdout = child.stdout.as_mut().unwrap();
        stdout.read_exact(&mut [0]).unwrap();
        let cancel = json!({"method": "notifications/cancelled", "params": {"requestId": 1}});
        sender.send(Event::Line(Ok(cancel.to_string()))).unwrap();
        server.writer.flush().unwrap();
        assert!(server.output(child, &json!(1)).unwrap().is_none());
        assert!(started.elapsed() < 4 * GRACE);
        // The last request still gets its answer.
        assert!(server.next().unwrap().unwrap().contains("ping"));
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
