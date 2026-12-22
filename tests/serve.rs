//! `miso serve` end to end: a websocket client speaks the Codex app-server protocol to the
//! binary, whose agent is a fake `claude` (no account, no quota).

use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tungstenite::{connect, Message, WebSocket};

struct Fixture {
    project: PathBuf,
    server: Child,
    port: u16,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

type Ws = WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

fn fixture(tag: &str, sleep: Option<&str>, log: Option<&Path>) -> Fixture {
    let dir = std::env::temp_dir().join(format!("miso-serve-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let project = dir.join("proj");
    std::fs::create_dir_all(&project).unwrap();
    let git = |args: &[&str]| {
        let ok = Command::new("git").args(args).current_dir(&project).status().unwrap().success();
        assert!(ok, "git {args:?}");
    };
    git(&["init", "-q"]);
    std::fs::write(project.join("README"), "x\n").unwrap();
    git(&["add", "."]);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "init"]);
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/claude-serve");
    let cfg = format!(
        "reference = \"fake\"\n[cli]\nclaude = \"{}\"\ncodex = \"/nonexistent/codex\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[[profile]]\nid = \"fake\"\nagent = \"claude\"\nmodel = \"m\"\neffort = \"low\"\n",
        fake.display()
    );
    std::fs::write(dir.join("config.toml"), cfg).unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_miso"));
    cmd.args(["serve", "--listen", "ws://127.0.0.1:0"])
        .current_dir(&project)
        .env("MISO_CONFIG", dir.join("config.toml"))
        .env("MISO_STATE_DIR", dir.join("state"))
        .env("NO_COLOR", "1")
        .stdout(Stdio::piped());
    if let Some(l) = log {
        cmd.env("FAKE_LOG", l);
    }
    if let Some(s) = sleep {
        cmd.env("FAKE_SLEEP", s);
    }
    let mut server = cmd.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(server.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port: u16 = line.trim().rsplit(':').next().unwrap().parse().unwrap_or_else(|_| panic!("bad banner: {line}"));
    Fixture { project, server, port }
}

fn client(f: &Fixture) -> Ws {
    let (ws, _) = connect(format!("ws://127.0.0.1:{}", f.port)).unwrap();
    if let tungstenite::stream::MaybeTlsStream::Plain(s) = ws.get_ref() {
        s.set_read_timeout(Some(Duration::from_secs(20))).unwrap();
    }
    ws
}

fn send(ws: &mut Ws, v: Value) {
    ws.send(Message::text(v.to_string())).unwrap();
}

fn read(ws: &mut Ws) -> Value {
    loop {
        if let Message::Text(t) = ws.read().unwrap() {
            return serde_json::from_str(t.as_str()).unwrap();
        }
    }
}

/// Reads until the response to `id`; notifications met on the way are returned too.
fn call(ws: &mut Ws, id: &str, method: &str, params: Value) -> (Value, Vec<Value>) {
    send(ws, json!({"id": id, "method": method, "params": params}));
    let mut notes = vec![];
    loop {
        let m = read(ws);
        if m["id"] == id {
            return (m, notes);
        }
        notes.push(m);
    }
}

fn handshake(ws: &mut Ws, cwd: &Path) -> String {
    let (r, _) = call(ws, "initialize", "initialize", json!({"clientInfo": {"name": "t", "version": "0"}, "capabilities": {}}));
    assert!(r["result"]["userAgent"].as_str().unwrap().contains("miso"));
    send(ws, json!({"method": "initialized"}));
    let (r, _) = call(ws, "req", "configRequirements/read", Value::Null);
    assert_eq!(r["result"]["supportsIndependentSpeedModes"], true);
    let (r, _) = call(ws, "ts", "thread/start", json!({"cwd": cwd, "ephemeral": false, "threadSource": "user"}));
    r["result"]["thread"]["id"].as_str().unwrap().to_string()
}

fn until_completed(ws: &mut Ws) -> Vec<Value> {
    let start = Instant::now();
    let mut all = vec![];
    loop {
        let m = read(ws);
        let done = m["method"] == "turn/completed";
        all.push(m);
        if done {
            return all;
        }
        assert!(start.elapsed() < Duration::from_secs(60), "no turn/completed: {all:?}");
    }
}

fn methods(v: &[Value]) -> Vec<&str> {
    v.iter().filter_map(|m| m["method"].as_str()).collect()
}

#[test]
fn a_turn_streams_text_a_command_and_a_file_change() {
    let f = fixture("turn", None, None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let (r, mut notes) = call(
        &mut ws,
        "turn",
        "turn/start",
        json!({"threadId": thread, "clientUserMessageId": "c1", "input": [{"type": "text", "text": "say hi", "text_elements": []}]}),
    );
    assert_eq!(r["result"]["turn"]["status"], "inProgress");
    notes.extend(until_completed(&mut ws));
    let m = methods(&notes);
    let pos = |name: &str| m.iter().position(|x| *x == name).unwrap_or_else(|| panic!("{name} missing in {m:?}"));
    assert!(pos("thread/status/changed") < pos("turn/started"));
    assert!(pos("turn/started") < pos("item/agentMessage/delta"));
    assert!(pos("turn/diff/updated") < pos("turn/completed"));
    assert!(m.contains(&"thread/tokenUsage/updated"));
    // the route line, the streamed answer, the command and the file
    let items: Vec<&Value> = notes.iter().filter(|n| n["method"] == "item/completed").map(|n| &n["params"]["item"]).collect();
    let text_of = |t: &str| items.iter().filter(|i| i["type"] == t).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
    assert!(text_of("agentMessage").contains("◆ claude · m · low"), "{}", text_of("agentMessage"));
    assert!(text_of("agentMessage").contains("done: say hi"));
    let cmd = items.iter().find(|i| i["type"] == "commandExecution").unwrap();
    assert_eq!(
        (cmd["command"].as_str(), cmd["aggregatedOutput"].as_str(), cmd["exitCode"].as_i64()),
        (Some("echo hi"), Some("hi"), Some(0))
    );
    let fc = items.iter().find(|i| i["type"] == "fileChange").unwrap();
    assert!(fc["changes"][0]["path"].as_str().unwrap().ends_with("hello.txt"));
    assert_eq!(fc["changes"][0]["kind"]["type"], "add");
    let diff = notes.iter().rev().find(|n| n["method"] == "turn/diff/updated").unwrap();
    assert!(diff["params"]["diff"].as_str().unwrap().contains("+hello"), "{diff}");
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    assert!(f.project.join("hello.txt").exists());
}

#[test]
fn a_follow_up_resumes_the_native_session_and_the_title_helper_calls_no_agent() {
    let log = std::env::temp_dir().join(format!("miso-serve-argv-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let f = fixture("resume", None, Some(&log));
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    for (i, text) in ["one", "two"].iter().enumerate() {
        call(
            &mut ws,
            &format!("t{i}"),
            "turn/start",
            json!({"threadId": thread, "input": [{"type": "text", "text": text, "text_elements": []}]}),
        );
        until_completed(&mut ws);
    }
    let argv = std::fs::read_to_string(&log).unwrap();
    // the router's own quota probe (`-p /usage`) also lands in the log
    let lines: Vec<&str> = argv.lines().filter(|l| l.contains("stream-json")).collect();
    assert_eq!(lines.len(), 2, "{argv}");
    assert!(!lines[0].contains("--resume"), "{argv}");
    assert!(lines[1].contains("--resume fake-serve-session"), "{argv}");
    // hidden title thread: answered locally
    let (r, _) = call(&mut ws, "tt", "thread/start", json!({"cwd": f.project, "ephemeral": true, "threadSource": "thread_title"}));
    let tid = r["result"]["thread"]["id"].as_str().unwrap().to_string();
    call(
        &mut ws,
        "tu",
        "turn/start",
        json!({"threadId": tid, "input": [{"type": "text", "text": "Generate a title.\nUser prompt:\nFix the login bug", "text_elements": []}]}),
    );
    let n = until_completed(&mut ws);
    let msg = n.iter().find(|m| m["method"] == "item/completed" && m["params"]["item"]["type"] == "agentMessage").unwrap();
    assert_eq!(msg["params"]["item"]["text"], json!({"title": "Fix the login bug"}).to_string());
    let runs = std::fs::read_to_string(&log).unwrap().lines().filter(|l| l.contains("stream-json")).count();
    assert_eq!(runs, 2, "the title helper must not run an agent");
}

#[test]
fn interrupting_a_turn_completes_it_as_interrupted() {
    let f = fixture("interrupt", Some("30"), None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let (r, _) =
        call(&mut ws, "turn", "turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": "slow", "text_elements": []}]}));
    let turn = r["result"]["turn"]["id"].as_str().unwrap().to_string();
    // wait for the agent to be running (its first answer line)
    loop {
        if read(&mut ws)["method"] == "item/agentMessage/delta" {
            break;
        }
    }
    let t0 = Instant::now();
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "interrupted");
    assert!(t0.elapsed() < Duration::from_secs(15));
}

#[test]
fn unknown_methods_get_a_json_rpc_error() {
    let f = fixture("unknown", None, None);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "x", "plugin/installed", json!({}));
    assert_eq!(r["error"]["code"], -32601);
    let (r, _) = call(&mut ws, "m", "model/list", json!({}));
    assert_eq!(r["result"]["data"][0]["displayName"], "miso · standard");
}

#[test]
fn rate_limits_are_read_before_a_turn_and_pushed_after_it() {
    let f = fixture("usage", None, None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    // before any turn: the reference profile's agent, from its quota reading (no reset time in /usage text)
    let (r, _) = call(&mut ws, "rl", "account/rateLimits/read", Value::Null);
    let rl = &r["result"]["rateLimits"];
    assert_eq!(rl["limitId"], "claude");
    assert_eq!((rl["primary"]["usedPercent"].as_i64(), rl["primary"]["windowDurationMins"].as_i64()), (Some(25), Some(300)));
    assert_eq!((rl["secondary"]["usedPercent"].as_i64(), rl["secondary"]["windowDurationMins"].as_i64()), (Some(8), Some(10080)));
    assert_eq!(r["result"]["ordinaryUsageAllowed"], true);
    // a turn: the agent's own rate-limit event gives exact numbers, pushed once the turn ended
    let (_, mut notes) =
        call(&mut ws, "t", "turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": "hi", "text_elements": []}]}));
    notes.extend(until_completed(&mut ws));
    let upd = loop {
        if let Some(n) = notes.iter().find(|n| n["method"] == "account/rateLimits/updated") {
            break n.clone();
        }
        notes.push(read(&mut ws));
    };
    let rl = &upd["params"]["rateLimits"];
    assert_eq!(rl["primary"]["usedPercent"], 31);
    assert_eq!(rl["secondary"]["usedPercent"], 9);
    assert!(rl["primary"]["resetsAt"].as_i64().unwrap() > 1_700_000_000);
}
