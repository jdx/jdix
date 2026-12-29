//! `jdix mcp` while a tool runs.
use super::inputs::serve_as;
use super::support::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::Path;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};

/// Far more than any answer here needs.
const WAIT: Duration = Duration::from_secs(40);

struct Mcp {
    server: Child,
    stdin: ChildStdin,
    answers: Receiver<Value>,
}

impl Mcp {
    fn start(mut command: Command) -> Self {
        let mut server = command
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let stdin = server.stdin.take().unwrap();
        let stdout = BufReader::new(server.stdout.take().unwrap());
        let (send, answers) = channel();
        std::thread::spawn(move || {
            for line in stdout.lines() {
                let _ = send.send(serde_json::from_str(&line.unwrap()).unwrap());
            }
        });
        Self {
            server,
            stdin,
            answers,
        }
    }

    fn send(&mut self, message: Value) {
        writeln!(self.stdin, "{message}").unwrap();
    }

    fn eval(&mut self, id: &str, arguments: Value) {
        self.send(json!({
            "id": id, "method": "tools/call", "params": {"name": "eval", "arguments": arguments},
        }));
    }

    fn cancel(&mut self, id: &str) {
        self.send(json!({"method": "notifications/cancelled", "params": {"requestId": id}}));
    }

    #[track_caller]
    fn answer(&self) -> Value {
        self.answers.recv_timeout(WAIT).unwrap()
    }

    /// The next answer is to the call `id` and has this text.
    #[track_caller]
    fn assert_answer(&self, id: &str, text: &str) {
        let answer = self.answer();
        assert_eq!(answer["id"], id, "{answer}");
        assert_eq!(answer["result"]["content"][0]["text"], text, "{answer}");
    }

    #[track_caller]
    fn finish(mut self) {
        drop(self.stdin);
        assert!(self.server.wait().unwrap().success());
        assert_eq!(self.answers.recv().ok(), None);
    }
}

/// A server and a source that never comes: each command that asks for it connects to the
/// listener, and gets no answer.
fn without_network(fx: &Fixture) -> (Mcp, TcpListener) {
    // Otherwise the command gives up by itself.
    fs::create_dir_all(fx.config.join("jdix")).unwrap();
    let config = "connect-timeout = 3600\n";
    fs::write(fx.config.join("jdix/config.toml"), config).unwrap();
    let network = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("http://{}", network.local_addr().unwrap());
    let mut command = fx.jdix();
    command.env("https_proxy", proxy);
    (Mcp::start(command), network)
}

fn missing() -> Value {
    json!({"target": "https://src.example/x.tar.gz#a"})
}

/// Wait until the command that made this connection is gone.
#[track_caller]
fn assert_closed(mut connection: TcpStream) {
    connection.set_read_timeout(Some(WAIT)).unwrap();
    match connection.read_to_end(&mut Vec::new()) {
        Ok(_) => {}
        Err(err) => assert_eq!(err.kind(), ErrorKind::ConnectionReset),
    }
}

#[test]
fn a_client_can_cancel_a_tool_that_hangs() {
    let fx = Fixture::new();
    let (mut mcp, network) = without_network(&fx);
    mcp.eval("one", missing());
    let (connection, _) = network.accept().unwrap();
    // What needs no tool is answered meanwhile.
    mcp.send(json!({"id": "ping", "method": "ping"}));
    assert_eq!(mcp.answer()["id"], "ping");
    // Other calls wait for their turn.
    mcp.eval("two", json!({"expr": "2"}));
    mcp.eval("three", json!({"expr": "3"}));
    mcp.eval("four", json!({"expr": "4"}));
    for id in ["two", "ping", "none", "one"] {
        mcp.cancel(id);
    }
    mcp.assert_answer("three", "3");
    mcp.assert_answer("four", "4");
    assert_closed(connection);
    // Too late: that call is over.
    mcp.cancel("four");
    mcp.cancel("one");
    mcp.eval("five", json!({"expr": "5"}));
    mcp.assert_answer("five", "5");
    mcp.finish();
}

#[test]
fn a_tool_ends_with_the_server() {
    let fx = Fixture::new();
    let (mut mcp, network) = without_network(&fx);
    mcp.eval("one", missing());
    let (connection, _) = network.accept().unwrap();
    mcp.server.kill().unwrap();
    mcp.server.wait().unwrap();
    assert_closed(connection);
}

/// Every file below `dir`.
fn files(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if path.is_dir() && !path.is_symlink() {
            found.extend(files(&path));
        } else {
            found.push(path.to_str().unwrap().to_owned());
        }
    }
    found.sort();
    found
}

/// Another jdix that waits for the download then makes its own, and nothing of the first
/// one is used or stays beside it.
#[test]
fn a_cancelled_download_is_never_used() {
    let fx = Fixture::new();
    let body = vec![b'x'; 1 << 20];
    let hash = {
        use sha2::Digest;
        hex::encode(sha2::Sha256::digest(&body))
    };
    let flake = format!(
        r#"{{ outputs = _: {{ read = builtins.stringLength (builtins.readFile (derivation {{
  name = "big"; system = "{}"; builder = "/bin/sh"; __structuredAttrs = true;
  urls = [ "https://src.example/big" ];
  outputHashMode = "flat"; outputHashAlgo = "sha256"; outputHash = "{hash}";
}})); }}; }}"#,
        system()
    );
    fs::write(fx.flake.join("flake.nix"), flake).unwrap();
    // Only the first answer stops halfway.
    let file = [b"first, then ", &body[..], b"\nhalf: ", &body].concat();
    let ca = fx.base.join("ca.pem");
    let served = BTreeMap::from([("/big".to_owned(), file)]);
    let (proxy, requests) = serve_as(&["src.example"], served, &ca);
    let start = || {
        let mut command = fx.jdix();
        command.env("SSL_CERT_FILE", &ca).env("https_proxy", &proxy);
        Mcp::start(command)
    };
    let asked = || {
        let requests = requests.lock().unwrap();
        requests.iter().filter(|path| *path == "/big").count()
    };
    let read = json!({"target": ".#read"});

    let (mut first, mut second) = (start(), start());
    first.eval("one", read.clone());
    let started = Instant::now();
    while asked() == 0 && started.elapsed() < WAIT {
        std::thread::sleep(Duration::from_millis(5));
    }
    second.eval("other", read.clone());
    assert!(second.answers.recv_timeout(Duration::from_secs(2)).is_err());
    assert_eq!(asked(), 1, "the second did not wait");
    first.cancel("one");
    second.assert_answer("other", "1048576");
    assert_eq!(asked(), 2);
    first.eval("again", read);
    first.assert_answer("again", "1048576");
    assert_eq!(asked(), 2);
    first.finish();
    second.finish();
    let files = files(&fx.base);
    let sizes: Vec<_> = (files.iter().filter(|path| path.ends_with("-big")))
        .map(|path| fs::metadata(path).unwrap().len())
        .collect();
    assert_eq!(sizes, [body.len() as u64], "{files:#?}");
    let temporary = |path: &String| path.contains("/.new-") || path.contains(".tmp");
    assert!(!files.iter().any(temporary), "{files:#?}");
}
