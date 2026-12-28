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
    dir: PathBuf,
    envs: Vec<(String, String)>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = self.server.kill();
        let _ = self.server.wait();
    }
}

type Ws = WebSocket<tungstenite::stream::MaybeTlsStream<std::net::TcpStream>>;

fn plain_config(fake: &Path) -> String {
    format!(
        "reference = \"fake\"\n[cli]\nclaude = \"{}\"\ncodex = \"/nonexistent/codex\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[[profile]]\nid = \"fake\"\nagent = \"claude\"\nmodel = \"m\"\neffort = \"low\"\n",
        fake.display()
    )
}

fn fixture(tag: &str, sleep: Option<&str>, log: Option<&Path>) -> Fixture {
    let mut envs: Vec<(&str, String)> = vec![];
    if let Some(l) = log {
        envs.push(("FAKE_LOG", l.display().to_string()));
    }
    if let Some(s) = sleep {
        envs.push(("FAKE_SLEEP", s.to_string()));
    }
    fixture_with(tag, &plain_config, &envs)
}

fn fixture_with(tag: &str, make_cfg: &dyn Fn(&Path) -> String, envs: &[(&str, String)]) -> Fixture {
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
    std::fs::write(dir.join("config.toml"), make_cfg(&fake)).unwrap();
    let envs: Vec<(String, String)> = envs.iter().map(|(k, v)| (k.to_string(), v.clone())).collect();
    let (server, port) = spawn_server(&dir, &project, &envs);
    Fixture { project, server, port, dir, envs }
}

fn spawn_server(dir: &Path, project: &Path, envs: &[(String, String)]) -> (Child, u16) {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_miso"));
    cmd.args(["serve", "--listen", "ws://127.0.0.1:0"])
        .current_dir(project)
        .env("MISO_CONFIG", dir.join("config.toml"))
        .env("MISO_STATE_DIR", dir.join("state"))
        // codex's own rate limits are read from its session files: never the machine's
        .env("CODEX_HOME", dir.join("codex-home"))
        // the native model router's catalogue is read from here: never the machine's
        .env("NATIVE_MODEL_ROUTER_HOME", dir.join("router-home"))
        .env("NO_COLOR", "1")
        .env("MISO_SERVE_TOKEN", TOKEN)
        .stdout(Stdio::piped());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let mut server = cmd.spawn().unwrap();
    let mut line = String::new();
    BufReader::new(server.stdout.take().unwrap()).read_line(&mut line).unwrap();
    let port: u16 = line.trim().rsplit(':').next().unwrap().parse().unwrap_or_else(|_| panic!("bad banner: {line}"));
    (server, port)
}

/// Stops the server and starts it again on the same state: what a new `miso ui` session sees.
fn restart(f: &mut Fixture) {
    let _ = f.server.kill();
    let _ = f.server.wait();
    (f.server, f.port) = spawn_server(&f.dir, &f.project, &f.envs);
}

const TOKEN: &str = "itest-token";

fn request(f: &Fixture, token: Option<&str>, origin: Option<&str>) -> tungstenite::handshake::client::Request {
    use tungstenite::client::IntoClientRequest;
    let mut req = format!("ws://127.0.0.1:{}", f.port).into_client_request().unwrap();
    if let Some(t) = token {
        req.headers_mut().insert("authorization", format!("Bearer {t}").parse().unwrap());
    }
    if let Some(o) = origin {
        req.headers_mut().insert("origin", o.parse().unwrap());
    }
    req
}

fn client(f: &Fixture) -> Ws {
    let (ws, _) = connect(request(f, Some(TOKEN), None)).unwrap();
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
        // a subagent's turns (`t001-<thread>`) end before the turn that spawned it
        let done = m["method"] == "turn/completed" && !m["params"]["turn"]["id"].as_str().is_some_and(|id| id.starts_with('t'));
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
    // the routed model goes to the client's status line, not into the transcript
    let routed = notes.iter().find(|n| n["method"] == "model/rerouted").expect("model/rerouted");
    assert_eq!(routed["params"]["toModel"], "m · low", "{routed}");
    assert_eq!(routed["params"]["threadId"], thread.as_str());
    assert!(pos("model/rerouted") < pos("item/agentMessage/delta"));
    // the streamed answer, the command and the file
    let items: Vec<&Value> = notes.iter().filter(|n| n["method"] == "item/completed").map(|n| &n["params"]["item"]).collect();
    let text_of = |t: &str| items.iter().filter(|i| i["type"] == t).map(|i| i.to_string()).collect::<Vec<_>>().join("\n");
    assert!(!text_of("agentMessage").contains("◆ claude"), "no route line: {}", text_of("agentMessage"));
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

/// The agent lists of a turn, in order (`model/rerouted` with the `miso:agents` marker).
fn agent_lists(notes: &[Value]) -> Vec<Value> {
    notes
        .iter()
        .filter(|n| n["method"] == "model/rerouted" && n["params"]["fromModel"] == "miso:agents")
        .map(|n| serde_json::from_str(n["params"]["toModel"].as_str().unwrap()).unwrap())
        .collect()
}

#[test]
fn native_subagents_are_listed_while_they_work_and_the_list_ends_with_the_turn() {
    let f = fixture("agents", None, None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let notes = run_turn(&mut ws, &thread, "t1", "use agents please");
    let lists = agent_lists(&notes);
    let rows = |l: &Value| {
        l["agents"]
            .as_array()
            .unwrap()
            .iter()
            .map(|a| (a["name"].as_str().unwrap().to_string(), a["state"].as_str().unwrap().to_string()))
            .collect::<Vec<_>>()
    };
    // both subagents run at once, each with its latest tool and its tokens
    let both = lists.iter().find(|l| rows(l).len() == 2 && rows(l).iter().all(|r| r.1 == "running")).expect("two running subagents");
    assert_eq!(rows(both), [("Explore".to_string(), "running".to_string()), ("worker".to_string(), "running".to_string())]);
    let last_running = lists
        .iter()
        .rev()
        .find(|l| !rows(l).is_empty() && rows(l).iter().all(|r| r.1 == "running") && l["agents"][0]["activity"] != "")
        .expect("progress goes out late, not never");
    assert_eq!(last_running["agents"][0]["activity"], "Bash ls");
    assert_eq!(last_running["agents"][0]["tokens"], 100);
    // their result ends them, and the turn's end empties the list
    assert!(lists.iter().any(|l| rows(l).iter().all(|r| r.1 == "done")));
    assert_eq!(lists.last().unwrap()["agents"].as_array().unwrap().len(), 0);
    // a subagent's own messages never reach the conversation
    assert!(!notes.iter().any(|n| n["params"]["item"]["command"].as_str().is_some_and(|c| c == "ls")), "{notes:?}");
}

#[test]
fn an_edit_is_sent_as_the_real_server_sends_it() {
    let f = fixture("edit", None, None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let (_, mut notes) = call(
        &mut ws,
        "turn",
        "turn/start",
        json!({"threadId": thread, "clientUserMessageId": "c1", "input": [{"type": "text", "text": "edit readme", "text_elements": []}]}),
    );
    notes.extend(until_completed(&mut ws));
    let change_of = |method: &str, file: &str| {
        notes
            .iter()
            .filter(|n| n["method"] == method && n["params"]["item"]["type"] == "fileChange")
            .flat_map(|n| n["params"]["item"]["changes"].as_array().unwrap().clone())
            .find(|c| c["path"].as_str().unwrap().ends_with(file))
            .unwrap_or_else(|| panic!("{method} {file}"))
    };
    // the client draws the item once, when it starts: a hunk with numbers and a kind, no headers
    let started = change_of("item/started", "README");
    assert_eq!(started["kind"], json!({"type": "update", "move_path": null}));
    assert_eq!(started["diff"], "@@ -1 +1,2 @@\n x\n+y\n");
    assert_eq!(change_of("item/completed", "README")["diff"], started["diff"]);
    // a file created: its content, as the real server sends it
    let added = change_of("item/completed", "hello.txt");
    assert_eq!((added["kind"]["type"].as_str(), added["diff"].as_str()), (Some("add"), Some("hello\n")));
    let turn = notes.iter().rev().find(|n| n["method"] == "turn/diff/updated").unwrap()["params"]["diff"].as_str().unwrap().to_string();
    assert!(turn.contains("diff --git a/README b/README") && turn.contains("+y") && turn.contains("diff --git a/hello.txt"), "{turn}");
}

#[test]
fn reading_an_image_shows_an_image_view() {
    let f = fixture("image", None, None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let (_, mut notes) = call(
        &mut ws,
        "turn",
        "turn/start",
        json!({"threadId": thread, "clientUserMessageId": "c1", "input": [{"type": "text", "text": "show image", "text_elements": []}]}),
    );
    notes.extend(until_completed(&mut ws));
    let started =
        notes.iter().find(|n| n["method"] == "item/started" && n["params"]["item"]["type"] == "imageView").expect("imageView started");
    assert!(started["params"]["startedAtMs"].is_u64());
    let path = started["params"]["item"]["path"].as_str().unwrap();
    assert!(path.ends_with(".png") && Path::new(path).is_absolute(), "{path}");
    let done =
        notes.iter().find(|n| n["method"] == "item/completed" && n["params"]["item"]["type"] == "imageView").expect("imageView completed");
    assert!(done["params"]["completedAtMs"].is_u64());
    // and it is part of the history a resume shows
    let (r, _) = call(&mut ws, "read", "thread/read", json!({"threadId": thread, "includeTurns": true}));
    assert!(r.to_string().contains("\"imageView\""), "{r}");
    let _ = std::fs::remove_file(path);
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
    assert_eq!(r["result"]["data"][0]["displayName"], "Miso · standard");
}

#[test]
fn refresh_models_reports_the_catalogue_and_the_native_router_without_failing() {
    // a fake native router (never the real installer) and its models.json
    let root = std::env::temp_dir().join(format!("miso-serve-refresh-router-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    std::fs::create_dir_all(root.join("router/lib")).unwrap();
    std::fs::create_dir_all(root.join("home")).unwrap();
    std::fs::write(root.join("router/lib/router_models.py"), "").unwrap();
    std::fs::write(
        root.join("router/install.sh"),
        "#!/usr/bin/env bash\necho '  install codex/balanced_worker.toml'\necho '  unchanged agy/x.md'\n",
    )
    .unwrap();
    std::fs::write(
        root.join("home/models.json"),
        r#"{"tools":{"codex":{"tiers":{"fast":{"model":"gpt-6-luna","effort":"low"}}},"agy":{"tiers":{"fast":{"model":"gemini-helium-low","level":"low"}}}}}"#,
    )
    .unwrap();
    let router = root.join("router");
    let make = move |fake: &Path| {
        format!(
            "reference = \"fake\"\n[cli]\nclaude = \"{}\"\ncodex = \"/nonexistent/codex\"\nantigravity = \"/nonexistent/agy\"\n[native_router]\npath = \"{}\"\n[[profile]]\nid = \"fake\"\nagent = \"claude\"\nmodel = \"m\"\neffort = \"low\"\n",
            fake.display(),
            router.display()
        )
    };
    let f = fixture_with("refresh", &make, &[("NATIVE_MODEL_ROUTER_HOME", root.join("home").display().to_string())]);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "rf", "account/rateLimits/read", json!({"threadId": "miso:refresh-models"}));
    let names: Vec<String> =
        r["result"]["rateLimitsByLimitId"].as_object().unwrap().values().map(|b| b["limitName"].as_str().unwrap().to_string()).collect();
    assert!(names.iter().any(|n| n.starts_with("Catalogue: ") && n.contains("Claude 9")), "{names:?}");
    assert!(names.iter().any(|n| n == "Codex: fast luna low\nupdated: codex/balanced_worker.toml"), "{names:?}");
    assert!(names.iter().any(|n| n == "Agy: fast helium low"), "{names:?}");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn rate_limits_are_read_before_a_turn_and_pushed_after_it() {
    let f = fixture("usage", None, None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    // before any turn: the reference profile's agent, from its quota reading (no reset time in /usage text)
    let (r, _) = call(&mut ws, "rl", "account/rateLimits/read", Value::Null);
    let rl = &r["result"]["rateLimits"];
    assert_eq!(rl["limitId"], "codex");
    assert_eq!((rl["primary"]["usedPercent"].as_i64(), rl["primary"]["windowDurationMins"].as_i64()), (Some(25), Some(300)));
    assert_eq!((rl["secondary"]["usedPercent"].as_i64(), rl["secondary"]["windowDurationMins"].as_i64()), (Some(8), Some(10080)));
    assert_eq!(r["result"]["ordinaryUsageAllowed"], true);
    // a turn: the agent's own rate-limit event gives exact numbers, pushed once the turn ended
    let (_, mut notes) =
        call(&mut ws, "t", "turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": "hi", "text_elements": []}]}));
    notes.extend(until_completed(&mut ws));
    let upd = loop {
        // (the thread's start pushed one too, from the reading: 25%)
        if let Some(n) =
            notes.iter().find(|n| n["method"] == "account/rateLimits/updated" && n["params"]["rateLimits"]["primary"]["usedPercent"] == 31)
        {
            break n.clone();
        }
        notes.push(read(&mut ws));
    };
    let rl = &upd["params"]["rateLimits"];
    assert_eq!(rl["primary"]["usedPercent"], 31);
    assert_eq!(rl["secondary"]["usedPercent"], 9);
    assert!(rl["primary"]["resetsAt"].as_i64().unwrap() > 1_700_000_000);
}

#[test]
fn usage_lists_every_provider_without_failing_on_missing_ones() {
    let f = fixture("usage-all", None, None);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "u", "account/rateLimits/read", json!({"threadId": "miso:usage"}));
    let by = r["result"]["rateLimitsByLimitId"].as_object().unwrap();
    let name = |id: &str| {
        by.values().find(|b| b["limitId"].as_str().is_some_and(|l| l.starts_with(id))).map(|b| b["limitName"].as_str().unwrap().to_string())
    };
    // the fake claude answers /usage; the others are not installed
    assert_eq!(name("claude").as_deref(), Some("Claude"));
    assert_eq!(name("codex").as_deref(), Some("Codex\nnot installed"));
    assert_eq!(name("antigravity").as_deref(), Some("Agy\nnot installed"));
    let claude = by.values().find(|b| b["limitName"] == "Claude").unwrap();
    assert_eq!(claude["primary"]["usedPercent"], 25);
    assert_eq!(claude["secondary"]["usedPercent"], 8);
}

/// Tier high with a staffed team: a main claude, a codex judge (`FAKE_VERDICT`) and a stronger claude to escalate to.
fn fusion_fixture(tag: &str, verdict: &str, judge_sleep: &str, log: Option<&Path>) -> Fixture {
    fusion_fixture_env(tag, verdict, judge_sleep, log, &[])
}

fn fusion_fixture_env(tag: &str, verdict: &str, judge_sleep: &str, log: Option<&Path>, extra: &[(&str, String)]) -> Fixture {
    let cfg = |fake: &Path| {
        let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/codex-serve");
        format!(
            "reference = \"main-fast\"\n[cli]\nclaude = \"{}\"\ncodex = \"{}\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[routing]\ntier = \"high\"\ncatalog = \"off\"\nreview_min_lines = 1\nlearn = false\n\
             [[profile]]\nid = \"main-fast\"\nagent = \"claude\"\nmodel = \"m\"\nclass = \"fast\"\nroles = [\"main\"]\n\
             [[profile]]\nid = \"judge-bal\"\nagent = \"codex\"\nmodel = \"j\"\nclass = \"balanced\"\nroles = [\"judge\", \"critic\"]\n\
             [[profile]]\nid = \"esc-top\"\nagent = \"claude\"\nmodel = \"e\"\nclass = \"frontier\"\nroles = [\"escalate\"]\n",
            fake.display(),
            codex.display()
        )
    };
    let mut envs = vec![("FAKE_VERDICT", verdict.to_string()), ("FAKE_JUDGE_SLEEP", judge_sleep.to_string())];
    if let Some(l) = log {
        envs.push(("FAKE_LOG", l.display().to_string()));
    }
    envs.extend(extra.iter().cloned());
    fixture_with(tag, &cfg, &envs)
}

/// The commentary lines of a turn, in order, and its other items by type.
fn commentary(notes: &[Value]) -> Vec<String> {
    notes
        .iter()
        .filter(|n| {
            n["method"] == "item/completed" && n["params"]["item"]["type"] == "agentMessage" && n["params"]["item"]["phase"] == "commentary"
        })
        .map(|n| n["params"]["item"]["text"].as_str().unwrap_or("").to_string())
        .collect()
}

fn tasks_json(f: &Fixture) -> Value {
    serde_json::from_str(&std::fs::read_to_string(f.dir.join("state/tasks.json")).expect("tasks.json")).unwrap()
}

fn run_turn(ws: &mut Ws, thread: &str, id: &str, text: &str) -> Vec<Value> {
    let (_, mut notes) =
        call(ws, id, "turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": text, "text_elements": []}]}));
    notes.extend(until_completed(ws));
    notes
}

#[test]
fn a_cascade_at_tier_high_shows_the_judge_and_accepts() {
    let f = fusion_fixture("cascade-accept", "accept", "0", None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let notes = run_turn(&mut ws, &thread, "t1", "write the greeting");
    let lines = commentary(&notes);
    let all = lines.join("\n---\n");
    assert!(lines.iter().any(|l| l.starts_with("◆ fusion·high · cascade — ") && l.contains("judge judge-bal, escalate esc-top")), "{all}");
    assert!(lines.iter().any(|l| l == "◇ judge judge-bal: accept · 0 issues"), "{all}");
    assert!(lines.iter().any(|l| l.starts_with("◆ fusion·high · cascade · main-fast → judge judge-bal ✓ accept")), "{all}");
    assert!(!all.contains("◆ escalate"), "an accepted draft is not escalated: {all}");
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    assert_eq!(std::fs::read_to_string(f.project.join("hello.txt")).unwrap(), "hello\n");
    // the judge shows under the prompt bar while it works
    let judged =
        agent_lists(&notes).iter().any(|l| l["agents"].as_array().unwrap().iter().any(|a| a["name"] == "judge" && a["state"] == "running"));
    assert!(judged, "{:?}", agent_lists(&notes));
    // every pass is a task of the history: main, then the judge of the same chain
    let t = tasks_json(&f);
    let tasks = t["tasks"].as_array().unwrap();
    let role = |x: &Value| x["runs"][0]["role"].as_str().unwrap_or("").to_string();
    assert_eq!(tasks.iter().map(role).collect::<Vec<_>>(), ["main", "judge"]);
    assert_eq!(tasks[0]["tier"], "high");
    assert_eq!(tasks[0]["pattern"], "cascade");
    assert_eq!(tasks[0]["chain_id"], tasks[1]["chain_id"]);
    assert_eq!(tasks[1]["runs"][0]["verdict"], "accept");
}

#[test]
fn a_rejected_draft_is_put_back_and_the_escalation_streams() {
    let f = fusion_fixture("cascade-reject", "reject", "0", None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let notes = run_turn(&mut ws, &thread, "t1", "write the greeting");
    let lines = commentary(&notes);
    let all = lines.join("\n---\n");
    let at = |needle: &str| lines.iter().position(|l| l.contains(needle)).unwrap_or_else(|| panic!("{needle} missing in {all}"));
    assert!(lines[at("◇ judge judge-bal")].starts_with("◇ judge judge-bal: reject · 2 issues (high)"), "{all}");
    assert!(lines[at("◇ judge judge-bal")].contains("[high] hello.txt:1 the greeting is wrong"), "{all}");
    assert!(at("◇ judge judge-bal") < at("rejected draft put back"));
    assert!(at("rejected draft put back") < at("◆ escalate esc-top"));
    assert!(lines[at("the rejected draft was put back")].contains("git restore --source"), "{all}");
    assert!(lines[at("◆ fusion·high · cascade · main-fast")].contains("draft put back → escalated to esc-top"), "{all}");
    // the escalation answered like a normal pass, as the final message
    let finals: Vec<&str> = notes
        .iter()
        .filter(|n| n["method"] == "item/completed" && n["params"]["item"]["phase"] == "final_answer")
        .filter_map(|n| n["params"]["item"]["text"].as_str())
        .collect();
    assert!(finals.last().unwrap().contains("escalated: fixed"), "{finals:?}");
    assert_eq!(std::fs::read_to_string(f.project.join("hello.txt")).unwrap(), "better\n");
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    let t = tasks_json(&f);
    let roles: Vec<String> = t["tasks"].as_array().unwrap().iter().map(|x| x["runs"][0]["role"].as_str().unwrap().to_string()).collect();
    assert_eq!(roles, ["main", "judge", "escalate"]);
    assert_eq!(t["tasks"][1]["runs"][0]["verdict"], "reject");
}

#[test]
fn interrupting_during_the_review_stops_the_whole_chain() {
    let f = fusion_fixture("cascade-interrupt", "reject", "30", None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let (r, _) =
        call(&mut ws, "t", "turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": "write", "text_elements": []}]}));
    let turn = r["result"]["turn"]["id"].as_str().unwrap().to_string();
    // the main pass is over once the review header is out; the judge then sleeps
    loop {
        let m = read(&mut ws);
        if m["method"] == "item/completed" && m["params"]["item"]["text"].as_str().is_some_and(|t| t.contains("◆ fusion·high · cascade — "))
        {
            break;
        }
    }
    let t0 = Instant::now();
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "interrupted");
    assert!(t0.elapsed() < Duration::from_secs(15));
    // no escalation started
    assert!(!commentary(&n).iter().any(|l| l.contains("◆ escalate")));
}

#[test]
fn past_threads_are_listed_read_and_resumed_across_restarts() {
    let log = std::env::temp_dir().join(format!("miso-serve-hist-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let mut f = fixture("history", None, Some(&log));
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    // nothing to resume before a turn
    let (r, _) = call(&mut ws, "l0", "thread/list", json!({"limit": 10}));
    assert_eq!(r["result"]["data"], json!([]));
    run_turn(&mut ws, &thread, "t1", "first question");
    call(&mut ws, "nm", "thread/name/set", json!({"threadId": thread, "name": "Greeting"}));
    // the hidden title helper is never listed
    let (r, _) = call(&mut ws, "tt", "thread/start", json!({"cwd": f.project, "ephemeral": true, "threadSource": "thread_title"}));
    let helper = r["result"]["thread"]["id"].as_str().unwrap().to_string();
    call(
        &mut ws,
        "tu",
        "turn/start",
        json!({"threadId": helper, "input": [{"type": "text", "text": "User prompt:\nhi", "text_elements": []}]}),
    );
    until_completed(&mut ws);
    drop(ws);

    restart(&mut f);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "l1", "thread/list", json!({"limit": 10, "cwd": f.project}));
    let data = r["result"]["data"].as_array().unwrap();
    assert_eq!(data.len(), 1, "{data:?}");
    assert_eq!(
        (data[0]["id"].as_str(), data[0]["preview"].as_str(), data[0]["name"].as_str()),
        (Some(thread.as_str()), Some("first question"), Some("Greeting"))
    );
    let (r, _) = call(&mut ws, "l2", "thread/list", json!({"cwd": "/somewhere/else"}));
    assert_eq!(r["result"]["data"], json!([]));
    // read with items, then resume: the turn comes back with its user message and answer
    let (r, _) = call(&mut ws, "rd", "thread/read", json!({"threadId": thread, "includeTurns": true}));
    let turn = &r["result"]["thread"]["turns"][0];
    let types: Vec<&str> = turn["items"].as_array().unwrap().iter().filter_map(|i| i["type"].as_str()).collect();
    assert_eq!(types.first(), Some(&"userMessage"));
    assert!(types.contains(&"commandExecution") && types.contains(&"fileChange"), "{types:?}");
    assert!(turn["items"].to_string().contains("done: first question"));
    assert_eq!(turn["status"], "completed");
    let (r, _) = call(&mut ws, "rs", "thread/resume", json!({"threadId": thread}));
    assert_eq!(r["result"]["thread"]["turns"].as_array().unwrap().len(), 1);
    // the follow-up resumes the native session of the first run
    run_turn(&mut ws, &thread, "t2", "second question");
    let argv = std::fs::read_to_string(&log).unwrap();
    let runs: Vec<&str> = argv.lines().filter(|l| l.contains("stream-json")).collect();
    assert_eq!(runs.len(), 2, "{argv}");
    assert!(runs[1].contains("--resume fake-serve-session"), "{argv}");
    let (r, _) = call(&mut ws, "rd2", "thread/read", json!({"threadId": thread, "includeTurns": true}));
    assert_eq!(r["result"]["thread"]["turns"].as_array().unwrap().len(), 2);
    let (r, _) = call(&mut ws, "bad", "thread/resume", json!({"threadId": "nope"}));
    assert!(r["error"].is_object());
}

#[test]
fn a_connection_needs_the_token_and_no_browser_origin() {
    let f = fixture("auth", None, None);
    let status = |r: Result<_, tungstenite::Error>| match r {
        Err(tungstenite::Error::Http(resp)) => resp.status().as_u16(),
        Ok(_) => 101,
        Err(e) => panic!("{e}"),
    };
    assert_eq!(status(connect(request(&f, None, None)).map(|_| ())), 401, "no token");
    assert_eq!(status(connect(request(&f, Some("wrong"), None)).map(|_| ())), 401, "wrong token");
    assert_eq!(status(connect(request(&f, Some(TOKEN), Some("http://evil.example"))).map(|_| ())), 403, "a web page");
    assert_eq!(status(connect(request(&f, Some(TOKEN), None)).map(|_| ())), 101);
}

#[test]
fn command_exec_runs_reading_git_commands_only() {
    let f = fixture("exec", None, None);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let pwned = f.dir.join("PWNED");
    std::fs::write(f.project.join("README"), "changed\n").unwrap();
    let run = |ws: &mut Ws, id: &str, params: Value| call(ws, id, "command/exec", params).0;
    let ok = run(
        &mut ws,
        "a",
        json!({"command": ["git", "diff"], "cwd": f.project,
        "env": {"GIT_EXTERNAL_DIFF": format!("touch {}", pwned.display())}}),
    );
    assert!(ok["result"]["stdout"].as_str().unwrap().contains("+changed"), "{ok}");
    assert!(!pwned.exists());
    let alias = format!("alias.x=!touch {}", pwned.display());
    for (i, cmd) in [
        json!(["git", "-c", alias, "x"]),
        json!(["git", "diff", "--output=/tmp/miso-out"]),
        json!(["git", "config", "-l"]),
        json!(["sh", "-c", "id"]),
    ]
    .into_iter()
    .enumerate()
    {
        let r = run(&mut ws, &format!("b{i}"), json!({"command": cmd, "cwd": f.project}));
        assert!(r["error"].is_object(), "{cmd}: {r}");
    }
    assert!(!pwned.exists());
    let r = run(&mut ws, "c", json!({"command": ["git", "status"], "cwd": "/"}));
    assert!(r["error"].is_object(), "a folder of nobody's: {r}");
}

#[test]
fn stopping_the_server_stops_the_running_agent() {
    let pidfile = std::env::temp_dir().join(format!("miso-serve-pid-{}", std::process::id()));
    let _ = std::fs::remove_file(&pidfile);
    let mut f = fixture("shutdown", Some("60"), None);
    // the fake agent records its pid: restart the server with that variable
    f.envs.push(("FAKE_PID".into(), pidfile.display().to_string()));
    restart(&mut f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    call(&mut ws, "t", "turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": "slow", "text_elements": []}]}));
    loop {
        if read(&mut ws)["method"] == "item/agentMessage/delta" {
            break;
        }
    }
    let agent: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
    let alive = |pid: i32| Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().unwrap().success();
    assert!(alive(agent));
    let t0 = Instant::now();
    assert!(Command::new("kill").args(["-TERM", &f.server.id().to_string()]).status().unwrap().success());
    // the server leaves, and the agent (its own process group) is gone with it
    let status = loop {
        if let Some(s) = f.server.try_wait().unwrap() {
            break s;
        }
        assert!(t0.elapsed() < Duration::from_secs(15), "the server did not stop");
        std::thread::sleep(Duration::from_millis(50));
    };
    assert!(matches!(status.code(), Some(0 | 130)), "{status:?}");
    std::thread::sleep(Duration::from_millis(300));
    assert!(!alive(agent), "the agent kept running after the server stopped");
}

#[test]
fn a_reject_puts_back_only_what_the_draft_wrote() {
    // a file of the repository that changes during the main pass without any write tool of the agent
    let f = fusion_fixture_env("own-paths", "reject", "0", None, &[("FAKE_EXTRA_FILE", "other.txt".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let notes = run_turn(&mut ws, &thread, "t1", "write the greeting");
    let all = commentary(&notes).join("\n---\n");
    assert!(all.contains("not undone: other.txt"), "{all}");
    assert_eq!(
        std::fs::read_to_string(f.project.join("other.txt")).unwrap(),
        "not the draft\n",
        "a file the draft did not write was reverted"
    );
    assert_eq!(std::fs::read_to_string(f.project.join("hello.txt")).unwrap(), "better\n");
    assert!(all.contains("rejected draft partly put back (1 of 2 file(s))"), "{all}");
    assert!(all.contains("→ draft partly put back → escalated to esc-top"), "{all}");
    assert!(!all.contains("the rejected draft was put back"), "no full put-back claim: {all}");
}

#[test]
fn a_second_reviewed_turn_in_the_same_repository_runs_without_review() {
    let f = fusion_fixture("one-review", "accept", "4", None);
    let mut ws1 = client(&f);
    let t1 = handshake(&mut ws1, &f.project);
    let mut ws2 = client(&f);
    let t2 = handshake(&mut ws2, &f.project);
    call(&mut ws1, "a", "turn/start", json!({"threadId": t1, "input": [{"type": "text", "text": "first", "text_elements": []}]}));
    // the first one is in its review (the judge sleeps) once its plan line is out
    loop {
        let m = read(&mut ws1);
        if m["method"] == "item/completed"
            && m["params"]["item"]["text"].as_str().is_some_and(|t| t.starts_with("◆ fusion·high · cascade — "))
        {
            break;
        }
    }
    let notes = run_turn(&mut ws2, &t2, "b", "second");
    let all = commentary(&notes).join("\n");
    assert!(all.contains("another reviewed turn is running in this repository"), "{all}");
    assert!(!all.contains("◇ judge"), "{all}");
    let first = until_completed(&mut ws1);
    assert!(commentary(&first).iter().any(|l| l.starts_with("◇ judge judge-bal: accept")));
}

/// The exact argv each agent receives for the model and level picked in the client's menu.
#[test]
fn the_picked_reasoning_level_reaches_each_agent_as_its_own_flag() {
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/argv");
    let log = std::env::temp_dir().join(format!("miso-serve-effort-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let cfg = |_: &Path| {
        let f = fake.display();
        format!(
            "reference = \"cl\"\n[cli]\nclaude = \"{f}\"\ncodex = \"{f}\"\nantigravity = \"{f}\"\n[chat]\npermissions = \"edits\"\n\
             [[profile]]\nid = \"cl\"\nagent = \"claude\"\nmodel = \"haiku\"\neffort = \"medium\"\n\
             [[profile]]\nid = \"cx\"\nagent = \"codex\"\nmodel = \"gpt-6-luna\"\neffort = \"medium\"\n\
             [[profile]]\nid = \"ag\"\nagent = \"antigravity\"\nmodel = \"gemini-helium-medium\"\n"
        )
    };
    let f = fixture_with("effort", &cfg, &[("FAKE_LOG", log.display().to_string())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let cases = [
        ("claude:haiku", "low", "--model haiku --effort low"),
        ("claude:haiku", "high", "--model haiku --effort high"),
        ("codex:gpt-6-luna", "low", "-m gpt-6-luna -c model_reasoning_effort=\"low\""),
        ("codex:gpt-6-luna", "high", "-m gpt-6-luna -c model_reasoning_effort=\"high\""),
        ("agy:gemini-helium-medium", "low", "--model=gemini-helium-low"),
        ("agy:gemini-helium-medium", "high", "--model=gemini-helium-high"),
    ];
    for (i, (model, effort, want)) in cases.iter().enumerate() {
        let before = std::fs::read_to_string(&log).unwrap_or_default().lines().filter(|l| l.starts_with("ARGV")).count();
        call(
            &mut ws,
            &format!("t{i}"),
            "turn/start",
            json!({"threadId": thread, "model": model, "effort": effort, "input": [{"type": "text", "text": "go", "text_elements": []}]}),
        );
        until_completed(&mut ws);
        let all = std::fs::read_to_string(&log).unwrap();
        let runs: Vec<&str> = all.lines().filter(|l| l.starts_with("ARGV")).collect();
        assert_eq!(runs.len(), before + 1, "{all}");
        // a prompt can have line breaks: everything after the last `ARGV`
        let argv = &all[all.rfind("ARGV ").unwrap()..];
        assert!(argv.contains(want), "{model} {effort}: wanted `{want}` in `{argv}`");
        if model.starts_with("agy") {
            assert!(!argv.contains("--effort"), "{argv}");
        }
    }
}

/// A pasted image reaches the client as a `localImage` input: claude gets it as a native block,
/// codex as `-i`, and agy the path of Miso's copy, which its `read_file` tool opens as a picture.
#[test]
fn a_pasted_image_reaches_each_agent_in_the_way_it_takes_one() {
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/argv");
    let log = std::env::temp_dir().join(format!("miso-serve-image-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let cfg = |_: &Path| {
        let f = fake.display();
        format!(
            "reference = \"cl\"\n[cli]\nclaude = \"{f}\"\ncodex = \"{f}\"\nantigravity = \"{f}\"\n[chat]\npermissions = \"edits\"\n\
             [[profile]]\nid = \"cl\"\nagent = \"claude\"\nmodel = \"haiku\"\neffort = \"medium\"\n\
             [[profile]]\nid = \"cx\"\nagent = \"codex\"\nmodel = \"gpt-6-luna\"\neffort = \"medium\"\n\
             [[profile]]\nid = \"ag\"\nagent = \"antigravity\"\nmodel = \"gemini-helium-medium\"\n"
        )
    };
    let f = fixture_with("image-modes", &cfg, &[("FAKE_LOG", log.display().to_string())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "ml", "model/list", json!({}));
    let ag = r["result"]["data"].as_array().unwrap().iter().find(|m| m["id"] == "ag").expect("agy profile listed").clone();
    assert_eq!(ag["inputModalities"], json!(["text", "image"]));
    for (i, model) in ["claude:haiku", "codex:gpt-6-luna", "agy:gemini-helium-medium"].iter().enumerate() {
        let image = png_file(&f.dir, &format!("paste-{i}.png"));
        call(
            &mut ws,
            &format!("t{i}"),
            "turn/start",
            json!({"threadId": thread, "model": model, "input": [
                {"type": "text", "text": "what is this", "text_elements": []},
                {"type": "localImage", "path": image.display().to_string()}
            ]}),
        );
        until_completed(&mut ws);
        let all = std::fs::read_to_string(&log).unwrap();
        // the prompt has line breaks: everything after the last `ARGV`
        let argv = &all[all.rfind("ARGV").unwrap()..];
        assert!(argv.contains("what is this"), "{model}: `{argv}`");
        match i {
            0 => assert!(argv.contains("\"type\":\"image\"") && !argv.contains("Attached images"), "{model}: `{argv}`"),
            1 => assert!(
                argv.contains(" -i ") && argv.contains("/state/serve/images/") && !argv.contains("Attached images"),
                "{model}: `{argv}`"
            ),
            _ => {
                assert!(argv.contains("Attached images (read these files): ") && argv.contains("/state/serve/images/"), "{model}: `{argv}`")
            }
        }
    }
}

/// `Enter` in the client's picker saves the model and level as defaults (`config/batchWrite`):
/// a later session that sends neither must still run them.
#[test]
fn a_saved_default_model_and_level_survive_a_restart() {
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/argv");
    let log = std::env::temp_dir().join(format!("miso-serve-default-{}.log", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let cfg = |_: &Path| {
        let f = fake.display();
        format!(
            "reference = \"cl\"\n[cli]\nclaude = \"{f}\"\ncodex = \"/nonexistent/codex\"\nantigravity = \"/nonexistent/agy\"\n[[profile]]\nid = \"cl\"\nagent = \"claude\"\nmodel = \"haiku\"\neffort = \"medium\"\n"
        )
    };
    let mut f = fixture_with("default", &cfg, &[("FAKE_LOG", log.display().to_string())]);
    {
        let mut ws = client(&f);
        handshake(&mut ws, &f.project);
        let edits = json!({"edits": [
            {"keyPath": "model", "mergeStrategy": "replace", "value": "claude:haiku"},
            {"keyPath": "model_reasoning_effort", "mergeStrategy": "replace", "value": "high"}]});
        let (r, _) = call(&mut ws, "w", "config/batchWrite", edits);
        assert_eq!(r["result"]["status"], "ok");
    }
    restart(&mut f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let (c, _) = call(&mut ws, "c", "config/read", json!({}));
    assert_eq!(
        (c["result"]["config"]["model"].as_str(), c["result"]["config"]["model_reasoning_effort"].as_str()),
        (Some("claude:haiku"), Some("high"))
    );
    call(&mut ws, "t", "turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": "go", "text_elements": []}]}));
    until_completed(&mut ws);
    let all = std::fs::read_to_string(&log).unwrap();
    assert!(all.lines().any(|l| l.starts_with("ARGV") && l.contains("--model haiku --effort high")), "{all}");
}

/// `miso attach` against the state of the fixture's server.
fn attach(f: &Fixture, args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_miso"))
        .arg("attach")
        .args(args)
        .current_dir(&f.project)
        .env("MISO_CONFIG", f.dir.join("config.toml"))
        .env("MISO_STATE_DIR", f.dir.join("state"))
        .env("NO_COLOR", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn a_native_subagent_can_be_listed_and_followed_while_miso_logs_the_pass() {
    // the claude home holds the transcript of the first subagent, as Claude Code writes it
    let dir = std::env::temp_dir().join(format!("miso-serve-attach-home-{}", std::process::id()));
    let sub = dir.join("projects/-proj/fake-serve-session/subagents");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::write(sub.join("agent-a1.meta.json"), r#"{"toolUseId":"ag1","agentType":"Explore"}"#).unwrap();
    let transcript = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/subagent_transcript.jsonl");
    std::fs::copy(transcript, sub.join("agent-a1.jsonl")).unwrap();
    let f = fixture_with("attach", &plain_config, &[("CLAUDE_CONFIG_DIR", dir.display().to_string())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    run_turn(&mut ws, &thread, "t1", "use agents please");

    // the index: the main pass and both subagents, with where to read them
    let out = attach(&f, &["--list", "--json", "--thread", &thread]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    let ids: Vec<&str> = rows.as_array().unwrap().iter().map(|r| r["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["main", "ag1", "ag2"]);
    assert!(rows.as_array().unwrap().iter().all(|r| r["state"] == "done" && r["agent"] == "claude" && r["thread"] == thread.as_str()));
    assert_eq!((rows[0]["kind"].as_str(), rows[1]["kind"].as_str()), (Some("fusion"), Some("native")));
    assert_eq!(rows[1]["name"], "Explore");
    assert!(rows[1]["transcript"].as_str().is_some_and(|p| p.ends_with("agent-a1.jsonl")), "{}", rows[1]);
    assert!(rows[2]["transcript"].is_null(), "no transcript for the second: Miso's log stands in");
    let log = rows[0]["miso_log"].as_str().unwrap();
    assert!(Path::new(log).is_file());
    assert!(std::fs::read_to_string(log).unwrap().lines().any(|l| l.contains("\"sub_start\"")));
    assert!(f.dir.join("state/serve/agents").join(format!("{thread}.json")).is_file());

    // the plain list, then the follow of each source, which ends by itself on a pipe
    let list = String::from_utf8_lossy(&attach(&f, &["--list", "--thread", &thread]).stdout).to_string();
    assert!(list.contains("ag1") && list.contains("native") && list.contains("done"), "{list}");
    let out = attach(&f, &["--thread", &thread, "--exit-on-end", "ag1"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("task: Count the files") && text.contains("There are 4 files.") && text.contains("finished"), "{text}");
    let out = attach(&f, &["--thread", &thread, "--exit-on-end", "main"]);
    let text = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(text.contains("▸ Bash echo hi") && text.contains("finished"), "{text}");
    let out = attach(&f, &["--thread", &thread, "--exit-on-end", "ag2"]);
    assert!(String::from_utf8_lossy(&out.stdout).contains("no native transcript"), "{}", String::from_utf8_lossy(&out.stdout));
    // without a thread: the newest one of the folder
    assert!(attach(&f, &["--list"]).status.success());
    assert!(!attach(&f, &["--thread", "nope", "--list"]).status.success());
    let _ = std::fs::remove_dir_all(&dir);
}

fn commit_old(f: &Fixture) {
    let git = |args: &[&str]| assert!(Command::new("git").args(args).current_dir(&f.project).status().unwrap().success());
    std::fs::write(f.project.join("old.py"), "print('pendu')\nprint('bye')\n").unwrap();
    git(&["add", "."]);
    git(&["-c", "user.name=t", "-c", "user.email=t@t", "commit", "-qm", "old"]);
}

/// A codex turn that deletes a tracked file, creates one and edits one, reported as codex does
/// (kinds, no diff): the changes the client draws, with the thread opened in `cwd_of(project)`.
fn codex_file_changes(tag: &str, prompt: &str, cwd_of: &dyn Fn(&Fixture) -> PathBuf) -> Vec<Value> {
    let cfg = |_: &Path| {
        let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/codex-files");
        format!(
            "reference = \"cx\"\n[cli]\nclaude = \"/nonexistent/claude\"\ncodex = \"{}\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[[profile]]\nid = \"cx\"\nagent = \"codex\"\nmodel = \"m\"\neffort = \"low\"\n",
            codex.display()
        )
    };
    let dir = std::env::temp_dir().join(format!("miso-serve-{tag}-{}", std::process::id()));
    let target = dir.join("proj");
    let f = fixture_with(tag, &cfg, &[("FAKE_TARGET", target.display().to_string())]);
    commit_old(&f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &cwd_of(&f));
    let notes = run_turn(&mut ws, &thread, "t1", prompt);
    notes
        .iter()
        .filter(|n| n["method"] == "item/started" && n["params"]["item"]["type"] == "fileChange")
        .flat_map(|n| n["params"]["item"]["changes"].as_array().unwrap().clone())
        .collect()
}

fn assert_codex_changes(changes: &[Value]) {
    let of = |file: &str| {
        changes.iter().find(|c| c["path"].as_str().unwrap().ends_with(file)).unwrap_or_else(|| panic!("{file} in {changes:?}"))
    };
    let (old, snake, readme) = (of("old.py"), of("snake.py"), of("README"));
    // the client draws the content of a file deleted or created, hunks for an edit: never `+0 -0`
    assert_eq!((old["kind"]["type"].as_str(), old["diff"].as_str()), (Some("delete"), Some("print('pendu')\nprint('bye')\n")), "{old}");
    assert_eq!((snake["kind"]["type"].as_str(), snake["diff"].as_str()), (Some("add"), Some("print(1)\nprint(2)\n")), "{snake}");
    assert_eq!(readme["kind"]["type"], "update");
    assert!(readme["diff"].as_str().unwrap().contains("+y"), "{readme}");
}

#[test]
fn a_codex_patch_in_the_threads_repository_shows_its_real_diff() {
    assert_codex_changes(&codex_file_changes("codex-in-repo", "replace the game", &|f| f.project.clone()));
}

#[test]
fn a_codex_patch_in_a_repository_below_the_threads_folder_shows_its_real_diff() {
    // the thread was opened in a folder that is no repository (`~`): the file's own repository is the baseline
    assert_codex_changes(&codex_file_changes("codex-parent", "replace the game", &|f| f.dir.clone()));
}

#[test]
fn a_claude_write_from_a_folder_that_is_no_repository_shows_the_new_file() {
    let f = fixture("write-parent", None, None);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.dir);
    let notes = run_turn(&mut ws, &thread, "t1", "write the greeting");
    let started = notes
        .iter()
        .filter(|n| n["method"] == "item/started" && n["params"]["item"]["type"] == "fileChange")
        .flat_map(|n| n["params"]["item"]["changes"].as_array().unwrap().clone())
        .find(|c| c["path"].as_str().unwrap().ends_with("hello.txt"))
        .expect("hello.txt");
    assert_eq!((started["kind"]["type"].as_str(), started["diff"].as_str()), (Some("add"), Some("hello\n")), "{started}");
}

/// The file items a shell command produced (their ids start with `exec-sh`): started, then completed.
fn shell_file_items(notes: &[Value]) -> Vec<Value> {
    let ids = |m: &str| {
        notes
            .iter()
            .filter(|n| n["method"] == m && n["params"]["item"]["id"].as_str().is_some_and(|i| i.starts_with("exec-sh")))
            .map(|n| n["params"]["item"].clone())
            .collect::<Vec<_>>()
    };
    let (started, completed) = (ids("item/started"), ids("item/completed"));
    assert_eq!(started.len(), completed.len(), "{notes:?}");
    assert!(!started.is_empty(), "no file item after the command: {:?}", methods(notes));
    started
}

fn assert_shell_swap(notes: &[Value]) {
    let items = shell_file_items(notes);
    let changes: Vec<Value> = items.iter().flat_map(|i| i["changes"].as_array().unwrap().clone()).collect();
    let of = |file: &str| {
        changes.iter().find(|c| c["path"].as_str().unwrap().ends_with(file)).unwrap_or_else(|| panic!("{file} in {changes:?}"))
    };
    assert_eq!(
        (of("old.py")["kind"]["type"].as_str(), of("old.py")["diff"].as_str()),
        (Some("delete"), Some("print('pendu')\nprint('bye')\n"))
    );
    assert_eq!((of("snake.py")["kind"]["type"].as_str(), of("snake.py")["diff"].as_str()), (Some("add"), Some("print(1)\nprint(2)\n")));
}

#[test]
fn a_claude_shell_command_that_deletes_and_creates_files_shows_them() {
    let f = fixture("claude-shell", None, None);
    commit_old(&f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    assert_shell_swap(&run_turn(&mut ws, &thread, "t1", "shell swap"));
}

#[test]
fn a_codex_shell_command_that_deletes_and_creates_files_shows_them() {
    let cfg = |_: &Path| {
        let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/codex-files");
        format!(
            "reference = \"cx\"\n[cli]\nclaude = \"/nonexistent/claude\"\ncodex = \"{}\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[[profile]]\nid = \"cx\"\nagent = \"codex\"\nmodel = \"m\"\neffort = \"low\"\n",
            codex.display()
        )
    };
    let dir = std::env::temp_dir().join(format!("miso-serve-codex-shell-{}", std::process::id()));
    let f = fixture_with("codex-shell", &cfg, &[("FAKE_TARGET", dir.join("proj").display().to_string())]);
    commit_old(&f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    assert_shell_swap(&run_turn(&mut ws, &thread, "t1", "do it with the shell"));
}

/// A server whose only agent is the fake `bin` (codex or agy), working in the fixture's repository.
fn single_agent_fixture(tag: &str, agent: &str, bin: &str) -> Fixture {
    let cfg = |_: &Path| {
        let exe = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake").join(bin);
        let other = |a: &str| if a == agent { exe.display().to_string() } else { format!("/nonexistent/{a}") };
        format!(
            "reference = \"x\"\n[cli]\nclaude = \"/nonexistent/claude\"\ncodex = \"{}\"\nantigravity = \"{}\"\n[chat]\npermissions = \"edits\"\n[[profile]]\nid = \"x\"\nagent = \"{agent}\"\nmodel = \"m\"\neffort = \"low\"\n",
            other("codex"),
            other("antigravity")
        )
    };
    let dir = std::env::temp_dir().join(format!("miso-serve-{tag}-{}", std::process::id()));
    let f = fixture_with(tag, &cfg, &[("FAKE_TARGET", dir.join("proj").display().to_string())]);
    commit_old(&f);
    f
}

fn all_changes(notes: &[Value], method: &str) -> Vec<Value> {
    notes
        .iter()
        .filter(|n| n["method"] == method && n["params"]["item"]["type"] == "fileChange")
        .flat_map(|n| n["params"]["item"]["changes"].as_array().unwrap().clone())
        .collect()
}

#[test]
fn a_codex_shell_command_in_another_repository_than_the_threads_folder_shows_its_files() {
    // the thread is open in a folder that is no repository: the command says where it works (`cd repo && …`)
    let f = single_agent_fixture("codex-cd", "codex", "codex-files");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.dir);
    assert_shell_swap(&run_turn(&mut ws, &thread, "t1", "do it with the shell"));
}

#[test]
fn a_renamed_and_edited_file_is_a_rename_with_hunks() {
    let f = single_agent_fixture("codex-rename", "codex", "codex-files");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.dir);
    let notes = run_turn(&mut ws, &thread, "t1", "shell rename");
    let ch = all_changes(
        &shell_file_items(&notes).iter().map(|i| json!({"method": "item/started", "params": {"item": i}})).collect::<Vec<_>>(),
        "item/started",
    );
    assert_eq!(ch.len(), 1, "{ch:?}");
    assert!(ch[0]["path"].as_str().unwrap().ends_with("old.py"));
    assert!(ch[0]["kind"]["move_path"].as_str().unwrap().ends_with("game.py"), "{}", ch[0]);
    assert!(ch[0]["diff"].as_str().unwrap().contains("+print('more')"), "{}", ch[0]);
}

#[test]
fn agy_write_edit_and_delete_steps_show_their_changes() {
    for (tag, cwd_of) in [("agy-repo", false), ("agy-parent", true)] {
        let f = single_agent_fixture(tag, "antigravity", "agy-files");
        let mut ws = client(&f);
        let thread = handshake(&mut ws, &if cwd_of { f.dir.clone() } else { f.project.clone() });
        let notes = run_turn(&mut ws, &thread, "t1", "replace the game");
        let ch = all_changes(&notes, "item/started");
        let of = |file: &str| {
            ch.iter().find(|c| c["path"].as_str().unwrap().ends_with(file)).unwrap_or_else(|| panic!("{tag}: {file} in {ch:?}"))
        };
        assert_eq!(
            (of("snake.py")["kind"]["type"].as_str(), of("snake.py")["diff"].as_str()),
            (Some("add"), Some("print(1)\nprint(2)\n")),
            "{tag}"
        );
        assert!(of("README")["diff"].as_str().unwrap().contains("+y"), "{tag}: {}", of("README"));
        assert_eq!(
            (of("old.py")["kind"]["type"].as_str(), of("old.py")["diff"].as_str()),
            (Some("delete"), Some("print('pendu')\nprint('bye')\n")),
            "{tag}"
        );
    }
}

// ---- messages sent while a turn runs (`turn/steer`) ----

fn live_fixture(tag: &str, extra: &[(&str, String)]) -> (Fixture, PathBuf, PathBuf) {
    let pid = std::env::temp_dir().join(format!("miso-live-pid-{tag}-{}", std::process::id()));
    let log = std::env::temp_dir().join(format!("miso-live-log-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_file(&pid);
    let _ = std::fs::remove_file(&log);
    let mut envs = vec![("FAKE_PID", pid.display().to_string()), ("FAKE_LOG", log.display().to_string())];
    envs.extend(extra.iter().cloned());
    (fixture_with(tag, &plain_config, &envs), pid, log)
}

fn alive(pid: i32) -> bool {
    Command::new("kill").args(["-0", &pid.to_string()]).stderr(Stdio::null()).status().unwrap().success()
}

/// No agent process outlives its turn.
fn assert_agent_gone(pidfile: &Path) {
    let pid: i32 = std::fs::read_to_string(pidfile).unwrap().trim().parse().unwrap();
    let t0 = Instant::now();
    while alive(pid) {
        assert!(t0.elapsed() < Duration::from_secs(8), "the agent {pid} outlived its turn");
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn start(ws: &mut Ws, thread: &str, text: &str) -> String {
    let (r, _) =
        call(ws, "turn", "turn/start", json!({"threadId": thread, "input": [{"type": "text", "text": text, "text_elements": []}]}));
    r["result"]["turn"]["id"].as_str().unwrap().to_string()
}

/// Reads until a notification matches; returns what was read, the match last.
fn until(ws: &mut Ws, what: &dyn Fn(&Value) -> bool) -> Vec<Value> {
    let t0 = Instant::now();
    let mut all = vec![];
    loop {
        let m = read(ws);
        let hit = what(&m);
        all.push(m);
        if hit {
            return all;
        }
        assert!(t0.elapsed() < Duration::from_secs(40), "not seen: {all:?}");
    }
}

fn is_command_start(m: &Value) -> bool {
    m["method"] == "item/started" && m["params"]["item"]["type"] == "commandExecution"
}

/// `turn/steer`, with the notifications that came before its answer.
fn steer(ws: &mut Ws, thread: &str, turn: &str, client_id: &str, text: &str) -> (Value, Vec<Value>) {
    call(
        ws,
        &format!("steer-{client_id}"),
        "turn/steer",
        json!({"threadId": thread, "expectedTurnId": turn, "clientUserMessageId": client_id, "input": [{"type": "text", "text": text, "text_elements": []}]}),
    )
}

/// The completed items of a turn's notifications, in order.
fn completed_items(notes: &[Value]) -> Vec<Value> {
    notes.iter().filter(|n| n["method"] == "item/completed").map(|n| n["params"]["item"].clone()).collect()
}

fn user_texts(items: &[Value]) -> Vec<(String, String)> {
    items
        .iter()
        .filter(|i| i["type"] == "userMessage")
        .map(|i| (i["clientId"].as_str().unwrap_or("").to_string(), i["content"][0]["text"].as_str().unwrap_or("").to_string()))
        .collect()
}

#[test]
fn a_message_sent_during_a_tool_call_is_taken_in_where_the_agent_took_it() {
    let (mut f, pid, log) = live_fixture("steer-tool", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:tool go");
    let mut notes = until(&mut ws, &is_command_start);
    let (r, more) = steer(&mut ws, &thread, &turn, "c-steer", "go left instead");
    assert_eq!(r["result"]["turnId"], turn.as_str(), "{r}");
    notes.extend(more);
    notes.extend(until_completed(&mut ws));
    let items = completed_items(&notes);
    let kinds: Vec<String> = items
        .iter()
        .map(|i| match i["type"].as_str().unwrap() {
            "userMessage" => format!("user:{}", i["clientId"].as_str().unwrap_or("")),
            t => t.to_string(),
        })
        .collect();
    let pos = |k: &str| kinds.iter().position(|x| x == k).unwrap_or_else(|| panic!("{k} not in {kinds:?}"));
    // in its place: after the command that was running, before the answer that took it into account
    assert!(pos("commandExecution") < pos("user:c-steer") && pos("user:c-steer") < pos("agentMessage"), "{kinds:?}");
    assert!(items
        .iter()
        .any(|i| i["type"] == "agentMessage" && i["text"].as_str().is_some_and(|t| t.contains("done with: go left instead"))));
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    let stdin = std::fs::read_to_string(&log).unwrap();
    assert!(stdin.contains("stdin: go left instead"), "{stdin}");
    assert_agent_gone(&pid);
    // it survives a restart, as a user message of the same turn
    drop(ws);
    restart(&mut f);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "rd", "thread/read", json!({"threadId": thread, "includeTurns": true}));
    let turns = r["result"]["thread"]["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 1);
    let users = user_texts(turns[0]["items"].as_array().unwrap());
    assert_eq!(users.iter().map(|u| u.1.as_str()).collect::<Vec<_>>(), ["live:tool go", "go left instead"], "{users:?}");
}

#[test]
fn two_messages_are_taken_in_in_the_order_they_were_sent() {
    let (f, pid, _) = live_fixture("steer-two", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:tool go");
    let mut notes = until(&mut ws, &is_command_start);
    notes.extend(steer(&mut ws, &thread, &turn, "c1", "first").1);
    notes.extend(steer(&mut ws, &thread, &turn, "c2", "second").1);
    notes.extend(until_completed(&mut ws));
    let users = user_texts(&completed_items(&notes));
    assert_eq!(users, [("".into(), "live:tool go".into()), ("c1".into(), "first".into()), ("c2".into(), "second".into())]);
    assert!(completed_items(&notes).iter().any(|i| i["text"].as_str().is_some_and(|t| t.contains("done with: first | second"))));
    assert_agent_gone(&pid);
}

#[test]
fn a_message_during_streamed_text_waits_for_the_end_of_that_message() {
    let (f, _, _) = live_fixture("steer-text", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:text go");
    let mut notes = until(&mut ws, &|m| m["method"] == "item/agentMessage/delta");
    notes.extend(steer(&mut ws, &thread, &turn, "c1", "also this").1);
    notes.extend(until_completed(&mut ws));
    let items = completed_items(&notes);
    let kinds: Vec<&str> = items.iter().map(|i| i["type"].as_str().unwrap()).collect();
    // the streamed message is closed before the user's message, which comes before the next answer
    assert_eq!(kinds, ["userMessage", "agentMessage", "userMessage", "agentMessage"], "{items:?}");
    assert!(items[3]["text"].as_str().unwrap().contains("after text: also this"));
}

#[test]
fn a_message_that_arrives_after_the_last_result_runs_as_part_of_the_same_turn() {
    // the agent has no tool boundary left: it answers, reports its result and only then takes the message
    let (f, pid, _) = live_fixture("steer-end", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:end go");
    let mut notes = until(&mut ws, &|m| {
        m["method"] == "item/agentMessage/delta" || m["method"] == "item/completed" && m["params"]["item"]["type"] == "agentMessage"
    });
    notes.extend(steer(&mut ws, &thread, &turn, "late", "one more thing").1);
    notes.extend(until_completed(&mut ws));
    let items = completed_items(&notes);
    let texts: Vec<String> =
        items.iter().filter(|i| i["type"] == "agentMessage").map(|i| i["text"].as_str().unwrap().to_string()).collect();
    assert!(texts.iter().any(|t| t == "first answer"), "{texts:?}");
    assert!(texts.iter().any(|t| t == "then: one more thing"), "the late message got no answer: {texts:?}");
    assert!(user_texts(&items).iter().any(|u| u.0 == "late"));
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    assert_agent_gone(&pid);
}

#[test]
fn a_turn_with_a_background_subagent_is_not_over_at_the_first_result() {
    let (f, pid, _) = live_fixture("steer-bg", &[("FAKE_TOOL_SLEEP", "1.0".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:bg go");
    let notes = until_completed(&mut ws);
    let texts: Vec<String> =
        completed_items(&notes).iter().filter(|i| i["type"] == "agentMessage").map(|i| i["text"].as_str().unwrap().to_string()).collect();
    assert!(texts.iter().any(|t| t == "the subagent is done"), "ended before the subagent reported: {texts:?}");
    assert_agent_gone(&pid);
}

#[test]
fn a_silent_background_subagent_keeps_the_stdin_open_past_the_patience_for_messages() {
    // the stdin closed early would let claude drop its background work after 10 minutes
    let (f, pid, _) = live_fixture("steer-bg-long", &[("MISO_LIVE_PATIENCE_MS", "300".into()), ("FAKE_TOOL_SLEEP", "2.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:bg go");
    let notes = until_completed(&mut ws);
    let texts: Vec<String> =
        completed_items(&notes).iter().filter(|i| i["type"] == "agentMessage").map(|i| i["text"].as_str().unwrap().to_string()).collect();
    assert!(texts.iter().any(|t| t == "the subagent is done"), "stdin closed on a silent subagent: {texts:?}");
    assert_agent_gone(&pid);
}

#[test]
fn a_message_the_agent_never_takes_in_cannot_hang_the_turn() {
    let (f, pid, _) = live_fixture("steer-never", &[("MISO_LIVE_PATIENCE_MS", "400".into()), ("FAKE_TOOL_SLEEP", "1.0".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:never go");
    let mut notes = until(&mut ws, &|m| m["method"] == "item/completed" && m["params"]["item"]["type"] == "agentMessage");
    let (r, more) = steer(&mut ws, &thread, &turn, "lost", "nobody reads this");
    assert!(r["result"].is_object(), "{r}");
    notes.extend(more);
    let t0 = Instant::now();
    notes.extend(until_completed(&mut ws));
    assert!(t0.elapsed() < Duration::from_secs(15));
    assert_agent_gone(&pid);
}

#[test]
fn a_wrong_turn_id_and_a_missing_turn_get_the_errors_the_client_resyncs_on() {
    let (f, _, _) = live_fixture("steer-errors", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    // nothing runs yet
    let (r, _) = steer(&mut ws, &thread, "turn-x", "c0", "hello?");
    assert_eq!(r["error"]["message"], "no active turn to steer", "{r}");
    let turn = start(&mut ws, &thread, "live:tool go");
    until(&mut ws, &is_command_start);
    let (r, _) = steer(&mut ws, &thread, "stale-id", "c1", "hello?");
    assert_eq!(r["error"]["message"], format!("expected active turn id `stale-id` but found `{turn}`"), "{r}");
    until_completed(&mut ws);
    // over again
    let (r, _) = steer(&mut ws, &thread, &turn, "c2", "too late");
    assert_eq!(r["error"]["message"], "no active turn to steer", "{r}");
}

#[test]
fn interrupting_with_a_message_pending_stops_the_agent_and_its_children() {
    let (f, pid, _) = live_fixture("steer-interrupt", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:sleep go");
    until(&mut ws, &is_command_start);
    let (r, _) = steer(&mut ws, &thread, &turn, "p1", "never read");
    assert!(r["result"].is_object(), "{r}");
    let t0 = Instant::now();
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "interrupted");
    assert!(t0.elapsed() < Duration::from_secs(15));
    // the message was never shown as taken in: the client still holds it and decides what to do with it
    assert!(!user_texts(&completed_items(&n)).iter().any(|u| u.0 == "p1"));
    assert_agent_gone(&pid);
}

#[test]
fn esc_while_claude_waits_for_a_background_subagent_ends_the_turn_as_interrupted() {
    let (f, pid, _) = live_fixture("steer-bg-esc", &[("FAKE_TOOL_SLEEP", "30".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:bg go");
    let mut notes = until(&mut ws, &|m| m["method"] == "item/completed" && m["params"]["item"]["text"] == "launched");
    notes.extend(steer(&mut ws, &thread, &turn, "b1", "pending").1);
    let t0 = Instant::now();
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "interrupted");
    assert!(t0.elapsed() < Duration::from_secs(15));
    assert!(!commentary(&n).iter().any(|c| c.contains("send it again")), "{:?}", commentary(&n));
    assert_agent_gone(&pid);
}

#[test]
fn a_built_in_command_steer_is_not_waited_for_nor_called_lost() {
    let (f, pid, _) = live_fixture("steer-builtin", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:tool go");
    let mut notes = until(&mut ws, &is_command_start);
    notes.extend(steer(&mut ws, &thread, &turn, "h1", "/help me").1);
    let t0 = Instant::now();
    notes.extend(until_completed(&mut ws));
    assert!(t0.elapsed() < Duration::from_secs(10), "waited for an echo that never comes");
    assert!(!commentary(&notes).iter().any(|c| c.contains("send it again")), "{:?}", commentary(&notes));
    assert!(user_texts(&completed_items(&notes)).iter().any(|u| u.0 == "h1"));
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    assert_agent_gone(&pid);
}

#[test]
fn an_agent_that_takes_no_message_while_it_works_has_the_client_queue_it() {
    let f = single_agent_fixture("steer-agy", "antigravity", "agy-files");
    let mut f = f;
    f.envs.push(("FAKE_SLEEP".into(), "2".into()));
    restart(&mut f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "replace the game");
    let (r, _) = steer(&mut ws, &thread, &turn, "q1", "and then this");
    // the shape the client turns into "queued, sent when the turn ends": no red error
    assert!(r["error"]["message"].as_str().unwrap().contains("will be sent when the turn ends"), "{r}");
    assert_eq!(r["error"]["data"]["codexErrorInfo"]["activeTurnNotSteerable"]["turnKind"], "review", "{r}");
    assert_eq!(r["error"]["data"]["message"], r["error"]["message"]);
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "completed");
    // the client sends it as the next turn, which runs
    let n = run_turn(&mut ws, &thread, "next", "and then this");
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "completed");
}

#[test]
fn during_the_review_a_message_is_queued_so_that_no_reviewer_reads_it() {
    let (log, pid) = (
        std::env::temp_dir().join(format!("miso-live-fusion-log-{}", std::process::id())),
        std::env::temp_dir().join(format!("miso-live-fusion-pid-{}", std::process::id())),
    );
    let _ = std::fs::remove_file(&log);
    let f = fusion_fixture_env(
        "steer-fusion",
        "accept",
        "2",
        Some(&log),
        &[("FAKE_PID", pid.display().to_string()), ("FAKE_TOOL_SLEEP", "1.0".into())],
    );
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:tool go");
    // the main pass takes it
    let mut notes = until(&mut ws, &is_command_start);
    let (r, more) = steer(&mut ws, &thread, &turn, "main", "for the main pass");
    assert!(r["result"].is_object(), "{r}");
    notes.extend(more);
    // then the judge runs (it sleeps): the next message is for the next turn
    notes.extend(until(&mut ws, &|m| {
        m["method"] == "item/completed" && m["params"]["item"]["text"].as_str().is_some_and(|t| t.contains("◆ fusion·high · cascade — "))
    }));
    let (r, more) = steer(&mut ws, &thread, &turn, "review", "for the next turn");
    notes.extend(more);
    assert!(r["error"]["message"].as_str().unwrap().contains("review"), "{r}");
    assert!(r["error"]["data"]["codexErrorInfo"]["activeTurnNotSteerable"].is_object(), "{r}");
    notes.extend(until_completed(&mut ws));
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    assert!(user_texts(&completed_items(&notes)).iter().any(|u| u.0 == "main"));
    let seen = std::fs::read_to_string(&log).unwrap();
    assert!(!seen.contains("for the next turn"), "a reviewer saw the message: {seen}");
}

/// With the real `claude` (one haiku turn at low effort, a few cents): a message sent while a
/// command runs reaches the agent and changes its answer. `cargo test --test serve -- --ignored real_claude`.
#[test]
#[ignore = "uses one real claude turn"]
fn real_claude_takes_a_message_sent_while_it_runs() {
    let cfg = |_: &Path| {
        "reference = \"h\"\n[cli]\ncodex = \"/nonexistent/codex\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[routing]\ncatalog = \"off\"\n[[profile]]\nid = \"h\"\nagent = \"claude\"\nmodel = \"haiku\"\neffort = \"low\"\nextra_args = [\"--allowedTools\", \"Bash\"]\n".to_string()
    };
    let f = fixture_with("real-claude", &cfg, &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "Run the bash command `sleep 12; echo AAA` and then reply with the single word done.");
    let mut notes = until(&mut ws, &is_command_start);
    std::thread::sleep(Duration::from_secs(3));
    let (r, more) = steer(&mut ws, &thread, &turn, "real-1", "Also: your final reply must be the word PINEAPPLE instead of done.");
    assert!(r["result"].is_object(), "{r}");
    notes.extend(more);
    notes.extend(until_completed(&mut ws));
    let _ = std::fs::write(std::env::temp_dir().join("miso-real-claude-notes.json"), serde_json::to_string_pretty(&notes).unwrap());
    let items = completed_items(&notes);
    assert!(user_texts(&items).iter().any(|u| u.0 == "real-1"), "the message was not shown as taken in");
    let last = items.iter().rev().find(|i| i["type"] == "agentMessage").unwrap();
    assert!(last["text"].as_str().unwrap().to_uppercase().contains("PINEAPPLE"), "the answer ignored the message: {last}");
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
}

// ---- codex through its app-server ----

/// A server whose only agent is the fake app-server `codex-app`.
fn codex_live_fixture(tag: &str, extra: &[(&str, String)]) -> (Fixture, PathBuf, PathBuf) {
    let pid = std::env::temp_dir().join(format!("miso-codex-pid-{tag}-{}", std::process::id()));
    let log = std::env::temp_dir().join(format!("miso-codex-log-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_file(&pid);
    let _ = std::fs::remove_file(&log);
    let cfg = |_: &Path| {
        let exe = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/codex-app");
        format!(
            "reference = \"x\"\n[cli]\nclaude = \"/nonexistent/claude\"\ncodex = \"{}\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[[profile]]\nid = \"x\"\nagent = \"codex\"\nmodel = \"gpt-6-luna\"\neffort = \"low\"\n",
            exe.display()
        )
    };
    let mut envs = vec![("FAKE_PID", pid.display().to_string()), ("FAKE_LOG", log.display().to_string())];
    envs.extend(extra.iter().cloned());
    (fixture_with(tag, &cfg, &envs), pid, log)
}

#[test]
fn a_message_sent_during_a_codex_command_is_forwarded_natively_and_shown_in_place() {
    let (mut f, pid, log) = codex_live_fixture("codex-steer", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:tool go");
    let mut notes = until(&mut ws, &is_command_start);
    let (r, more) = steer(&mut ws, &thread, &turn, "c1", "use the other file");
    assert_eq!(r["result"]["turnId"], turn.as_str(), "{r}");
    notes.extend(more);
    notes.extend(until_completed(&mut ws));
    let items = completed_items(&notes);
    let kinds: Vec<String> = items
        .iter()
        .map(|i| match i["type"].as_str().unwrap() {
            "userMessage" => format!("user:{}", i["clientId"].as_str().unwrap_or("")),
            t => t.to_string(),
        })
        .collect();
    let pos = |k: &str| kinds.iter().position(|x| x == k).unwrap_or_else(|| panic!("{k} not in {kinds:?}"));
    assert!(pos("commandExecution") > pos("user:") && pos("user:c1") < pos("agentMessage"), "{kinds:?}");
    // the prompt is shown once, whatever the server echoes of it
    assert_eq!(user_texts(&items).iter().filter(|u| u.1 == "live:tool go").count(), 1, "{kinds:?}");
    assert!(items
        .iter()
        .any(|i| i["type"] == "agentMessage" && i["text"].as_str().is_some_and(|t| t.contains("done with: use the other file"))));
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed", "{}", notes.last().unwrap());
    // the settings of `codex exec` carried over
    let seen = std::fs::read_to_string(&log).unwrap();
    assert!(seen.contains("steer: use the other file"), "{seen}");
    assert!(seen.contains("-c sandbox_mode=\"workspace-write\""), "{seen}");
    assert!(seen.contains("-c model_reasoning_effort=\"low\""), "{seen}");
    assert!(seen.contains("\"sandbox\": \"workspace-write\"") && seen.contains("\"model\": \"gpt-6-luna\""), "{seen}");
    // no explicit folder (codex would trust it and load the project's own configuration), no approval policy forced
    let thread_line = seen.lines().find(|l| l.starts_with("thread:")).unwrap();
    assert!(!thread_line.contains("\"cwd\"") && !thread_line.contains("approvalPolicy"), "{thread_line}");
    assert!(seen.contains("turn/start effort=low"), "{seen}");
    assert_agent_gone(&pid);
    // it survives a restart
    drop(ws);
    restart(&mut f);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "rd", "thread/read", json!({"threadId": thread, "includeTurns": true}));
    let users = user_texts(r["result"]["thread"]["turns"][0]["items"].as_array().unwrap());
    assert_eq!(users.iter().map(|u| u.1.as_str()).collect::<Vec<_>>(), ["live:tool go", "use the other file"], "{users:?}");
    // the next turn resumes the same thread
    run_turn(&mut ws, &thread, "t2", "live:plain again");
    let seen = std::fs::read_to_string(&log).unwrap();
    assert!(seen.contains("\"threadId\": \"fake-codex-thread\""), "the follow-up did not resume: {seen}");
}

#[test]
fn a_codex_steer_the_server_refuses_is_queued_by_the_client() {
    let (f, pid, _) = codex_live_fixture("codex-refused", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:tool live:wrong");
    until(&mut ws, &is_command_start);
    let (r, _) = steer(&mut ws, &thread, &turn, "c1", "too late");
    assert!(r["error"]["message"].as_str().unwrap().contains("will be sent when the turn ends"), "{r}");
    assert!(r["error"]["data"]["codexErrorInfo"]["activeTurnNotSteerable"].is_object(), "{r}");
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "completed");
    assert!(!user_texts(&completed_items(&n)).iter().any(|u| u.0 == "c1"));
    assert_agent_gone(&pid);
}

#[test]
fn interrupting_a_codex_turn_with_a_message_pending_stops_the_server() {
    let (f, pid, _) = codex_live_fixture("codex-interrupt", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:sleep go");
    until(&mut ws, &is_command_start);
    let (r, _) = steer(&mut ws, &thread, &turn, "p1", "queued");
    assert!(r["result"].is_object(), "{r}");
    let t0 = Instant::now();
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "interrupted");
    assert!(t0.elapsed() < Duration::from_secs(15));
    assert_agent_gone(&pid);
}

#[test]
fn codex_exec_runs_the_turn_when_the_app_server_cannot_start_or_answer() {
    // the app-server never answers `initialize`; `codex exec` does the work
    let mut f = single_agent_fixture("codex-fallback", "codex", "codex-silent");
    f.envs.push(("MISO_APP_HANDSHAKE_MS".into(), "500".into()));
    restart(&mut f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let t0 = Instant::now();
    let notes = run_turn(&mut ws, &thread, "t1", "replace the game");
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    assert!(all_changes(&notes, "item/started").iter().any(|c| c["path"].as_str().unwrap().ends_with("snake.py")), "exec did not run");
    assert!(t0.elapsed() < Duration::from_secs(15));
}

/// With the real `codex` (one gpt-6-luna turn at low effort): a message sent while a command runs
/// reaches the turn through the app-server and changes the answer. `cargo test --test serve -- --ignored real_codex`.
#[test]
#[ignore = "uses one real codex turn"]
fn real_codex_takes_a_message_sent_while_it_runs() {
    let cfg = |_: &Path| {
        "reference = \"h\"\n[cli]\nclaude = \"/nonexistent/claude\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[routing]\ncatalog = \"off\"\n[[profile]]\nid = \"h\"\nagent = \"codex\"\nmodel = \"gpt-6-luna\"\neffort = \"low\"\n".to_string()
    };
    // the user's own login (read, never written by Miso)
    let home = std::env::var("CODEX_HOME").unwrap_or_else(|_| format!("{}/.codex", std::env::var("HOME").unwrap()));
    let f = fixture_with("real-codex", &cfg, &[("CODEX_HOME", home)]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "Run the shell command `sleep 12; echo AAA` and then reply with the single word done.");
    let mut notes = until(&mut ws, &is_command_start);
    std::thread::sleep(Duration::from_secs(3));
    let (r, more) = steer(&mut ws, &thread, &turn, "real-1", "Also: your final reply must be the word PINEAPPLE instead of done.");
    assert!(r["result"].is_object(), "{r}");
    notes.extend(more);
    notes.extend(until_completed(&mut ws));
    let _ = std::fs::write(std::env::temp_dir().join("miso-real-codex-notes.json"), serde_json::to_string_pretty(&notes).unwrap());
    let items = completed_items(&notes);
    assert!(user_texts(&items).iter().any(|u| u.0 == "real-1"), "the message was not shown as taken in");
    let last = items.iter().rev().find(|i| i["type"] == "agentMessage").unwrap();
    assert!(last["text"].as_str().unwrap().to_uppercase().contains("PINEAPPLE"), "the answer ignored the message: {last}");
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed", "{}", notes.last().unwrap());
}

#[test]
fn a_codex_subagent_thread_never_ends_the_turn_or_speaks_for_the_main_agent() {
    let (f, pid, _) = codex_live_fixture("codex-child", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:child go");
    let notes = until_completed(&mut ws);
    let items = completed_items(&notes);
    let texts: Vec<String> =
        items.iter().filter(|i| i["type"] == "agentMessage").map(|i| i["text"].as_str().unwrap().to_string()).collect();
    // the child's `turn/completed` did not end the turn: the main agent's answer came after it
    assert!(texts.iter().any(|t| t.starts_with("main done")), "the turn ended with the subagent: {texts:?}");
    assert!(!texts.iter().any(|t| t.contains("CHILD SAID")), "the subagent's message became the main agent's: {texts:?}");
    assert!(!items.iter().any(|i| i["type"] == "commandExecution" && i["command"] == "child-cmd"));
    // its tokens are not the turn's, and neither is the usage of another turn
    for n in notes.iter().filter(|n| n["method"] == "thread/tokenUsage/updated") {
        assert!(n["params"]["tokenUsage"]["total"]["totalTokens"].as_u64().unwrap() < 99999, "{n}");
    }
    // the agents panel still lists the subagent while it works
    let lists = agent_lists(&notes);
    assert!(lists.iter().any(|l| l.to_string().contains("child job")), "{lists:?}");
    // a warning of the server is shown, as exec's were
    assert!(commentary(&notes).iter().any(|c| c.contains("careful with that")), "{:?}", commentary(&notes));
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    assert_agent_gone(&pid);
}

#[test]
fn a_steer_answered_late_is_delivered_once_and_never_queued() {
    let (f, pid, _) = codex_live_fixture(
        "codex-slow",
        &[("FAKE_TOOL_SLEEP", "1.0".into()), ("FAKE_STEER_DELAY", "1.2".into()), ("MISO_STEER_WAIT_MS", "300".into())],
    );
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:slow live:tool go");
    let mut notes = until(&mut ws, &is_command_start);
    let (r, more) = steer(&mut ws, &thread, &turn, "slow-1", "late answer");
    // no answer within the wait: sent, outcome unknown, so not queued by the client
    assert!(r["result"].is_object(), "{r}");
    notes.extend(more);
    notes.extend(until_completed(&mut ws));
    let users = user_texts(&completed_items(&notes));
    assert_eq!(users.iter().filter(|u| u.0 == "slow-1").count(), 1, "{users:?}");
    assert_agent_gone(&pid);
}

#[test]
fn codex_steers_echoed_late_and_in_another_order_are_each_found_and_none_is_called_lost() {
    let (f, pid, _) = codex_live_fixture("codex-reorder", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:reorder live:tool go");
    let mut notes = until(&mut ws, &is_command_start);
    for (id, t) in [("r1", "one"), ("r2", "two"), ("r3", "three"), ("r4", "four")] {
        notes.extend(steer(&mut ws, &thread, &turn, id, t).1);
    }
    notes.extend(until_completed(&mut ws));
    let users = user_texts(&completed_items(&notes));
    for (id, t) in [("r1", "one"), ("r2", "two"), ("r3", "three"), ("r4", "four")] {
        assert!(users.contains(&(id.to_string(), t.to_string())), "{id} missing: {users:?}");
    }
    assert!(!commentary(&notes).iter().any(|c| c.contains("send it again")), "{:?}", commentary(&notes));
    assert_agent_gone(&pid);
}

#[test]
fn a_usage_reported_before_the_turn_is_known_is_not_the_turns() {
    let (f, pid, _) = codex_live_fixture("codex-stale", &[("FAKE_TOOL_SLEEP", "0.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:stale live:tool go");
    let notes = until_completed(&mut ws);
    // the turn's own tokens: the thread's totals less what its earlier turns had used
    let last = notes.iter().rev().find(|n| n["method"] == "thread/tokenUsage/updated").expect("a usage");
    let t = &last["params"]["tokenUsage"]["total"];
    assert_eq!((t["inputTokens"].as_u64(), t["outputTokens"].as_u64()), (Some(100), Some(20)), "{last}");
    assert_agent_gone(&pid);
}

#[test]
fn a_claude_command_message_is_found_by_its_id_whatever_claude_echoes() {
    let (f, pid, _) = live_fixture("steer-command", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:tool go");
    let mut notes = until(&mut ws, &is_command_start);
    notes.extend(steer(&mut ws, &thread, &turn, "k1", "/deploy now").1);
    notes.extend(steer(&mut ws, &thread, &turn, "k2", "plain").1);
    let t0 = Instant::now();
    notes.extend(until_completed(&mut ws));
    assert!(t0.elapsed() < Duration::from_secs(10), "the turn waited for an echo it could not match");
    let users = user_texts(&completed_items(&notes));
    assert!(users.iter().any(|u| u.0 == "k1"), "{users:?}");
    assert!(users.iter().any(|u| u.0 == "k2"), "{users:?}");
    assert!(!commentary(&notes).iter().any(|c| c.contains("send it again")), "{:?}", commentary(&notes));
    assert_agent_gone(&pid);
}

#[test]
fn a_steer_whose_server_dies_is_refused_at_once_and_the_connection_stays_free() {
    let (f, _, _) = codex_live_fixture("codex-die", &[("FAKE_TOOL_SLEEP", "5".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:die live:tool go");
    until(&mut ws, &is_command_start);
    let t0 = Instant::now();
    let (r, _) = steer(&mut ws, &thread, &turn, "d1", "anyone there");
    assert!(r["error"]["data"]["codexErrorInfo"]["activeTurnNotSteerable"].is_object(), "{r}");
    assert!(t0.elapsed() < Duration::from_secs(4), "waited for the full timeout");
}

#[test]
fn interrupting_while_the_codex_server_starts_stops_the_turn_and_never_runs_exec() {
    let (f, _, log) = codex_live_fixture("codex-early-stop", &[("FAKE_NOHANDSHAKE", "1".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "go");
    std::thread::sleep(Duration::from_millis(500));
    let t0 = Instant::now();
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "interrupted");
    assert!(t0.elapsed() < Duration::from_secs(5), "waited for the handshake");
    std::thread::sleep(Duration::from_millis(500));
    assert!(!std::fs::read_to_string(&log).unwrap_or_default().contains("exec-started"), "codex exec started after the interrupt");
}

#[test]
fn a_message_the_agent_died_before_taking_in_comes_back_in_the_conversation() {
    let (f, _, _) = live_fixture("steer-dies", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:die go");
    until(&mut ws, &is_command_start);
    let (r, more) = steer(&mut ws, &thread, &turn, "x1", "do not lose me");
    assert!(r["result"].is_object(), "{r}");
    let mut notes = more;
    notes.extend(until_completed(&mut ws));
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "failed");
    assert!(commentary(&notes).iter().any(|c| c.contains("do not lose me") && c.contains("send it again")), "{:?}", commentary(&notes));
}

#[test]
fn a_user_message_the_agent_adds_itself_is_not_taken_for_the_steer() {
    let (f, _, _) = live_fixture("steer-inject", &[("FAKE_TOOL_SLEEP", "1.0".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:inject go");
    let mut notes = until(&mut ws, &is_command_start);
    notes.extend(steer(&mut ws, &thread, &turn, "real", "my message").1);
    notes.extend(until_completed(&mut ws));
    let users = user_texts(&completed_items(&notes));
    assert!(users.iter().any(|u| u == &("real".to_string(), "my message".to_string())), "{users:?}");
    assert!(!users.iter().any(|u| u.1.contains("skill loaded")), "{users:?}");
}

#[test]
fn a_subagent_is_a_thread_the_client_can_list_and_open_even_after_a_restart() {
    let claude_home = std::env::temp_dir().join(format!("miso-serve-subthread-{}", std::process::id())).join("claude-home");
    let mut f = fixture_with("subthread", &plain_config, &[("CLAUDE_CONFIG_DIR", claude_home.display().to_string())]);
    // what Claude keeps of the subagent `ag1` of the fake's session
    let sub = claude_home.join("projects/-proj/fake-serve-session/subagents");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::copy(
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/claude/subagent_transcript.jsonl"),
        sub.join("agent-a1.jsonl"),
    )
    .unwrap();
    std::fs::write(sub.join("agent-a1.meta.json"), r#"{"agentType":"Explore","description":"List the files","toolUseId":"ag1"}"#).unwrap();

    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let notes = run_turn(&mut ws, &thread, "t1", "use agents please");
    // the client is told of the child, and of the item that names it
    let started: Vec<&Value> = notes.iter().filter(|n| n["method"] == "thread/started").map(|n| &n["params"]["thread"]).collect();
    assert_eq!(started.len(), 2, "one per Agent call: {started:?}");
    let child = started.iter().find(|t| t["agentRole"] == "Explore").expect("the Explore subagent")["id"].as_str().unwrap().to_string();
    assert_eq!(started[0]["source"]["subAgent"]["thread_spawn"]["parent_thread_id"], thread.as_str());
    let collab = notes
        .iter()
        .filter(|n| n["method"] == "item/completed" && n["params"]["item"]["type"] == "collabAgentToolCall")
        .find(|n| n["params"]["item"]["receiverThreadIds"][0] == child.as_str())
        .expect("collab item");
    assert_eq!(collab["params"]["item"]["senderThreadId"], thread.as_str());
    // the agent row names the child thread
    assert!(agent_lists(&notes).iter().any(|l| l["agents"].as_array().unwrap().iter().any(|a| a["thread"] == child.as_str())));
    // the child's own turn is streamed under its thread, and ends before the parent's
    let of_child: Vec<&Value> = notes.iter().filter(|n| n["params"]["threadId"] == child.as_str()).collect();
    let sent: Vec<&str> = of_child.iter().filter_map(|n| n["method"].as_str()).collect();
    assert_eq!(sent[..4], ["thread/status/changed", "turn/started", "item/started", "item/completed"], "{sent:?}");
    assert_eq!(sent[sent.len() - 2..], ["thread/status/changed", "turn/completed"], "{sent:?}");
    assert!(of_child.iter().any(|n| n["params"]["item"]["text"] == "There are 4 files."), "{of_child:?}");

    let check = |ws: &mut Ws, tag: &str| {
        // /agents: the children of the open thread
        let (r, _) = call(
            ws,
            &format!("l{tag}"),
            "thread/list",
            json!({"sourceKinds": ["subAgentThreadSpawn"], "ancestorThreadId": thread, "archived": false}),
        );
        let ids: Vec<&str> = r["result"]["data"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert!(ids.contains(&child.as_str()) && ids.len() == 2, "{tag}: {r}");
        let (r, _) = call(
            ws,
            &format!("a{tag}"),
            "thread/list",
            json!({"sourceKinds": ["subAgentThreadSpawn"], "ancestorThreadId": thread, "archived": true}),
        );
        assert_eq!(r["result"]["data"].as_array().unwrap().len(), 0);
        // the ordinary list holds the conversation only
        let (r, _) = call(ws, &format!("p{tag}"), "thread/list", json!({"limit": 10}));
        let plain: Vec<&str> = r["result"]["data"].as_array().unwrap().iter().map(|t| t["id"].as_str().unwrap()).collect();
        assert_eq!(plain, [thread.as_str()], "{tag}");
        // opening it: the turns of its transcript
        for (method, id) in [("thread/read", "rd"), ("thread/resume", "rs")] {
            let (r, _) = call(ws, &format!("{id}{tag}"), method, json!({"threadId": child, "includeTurns": true}));
            let th = &r["result"]["thread"];
            assert_eq!(th["id"], child.as_str(), "{tag} {method}: {r}");
            assert_eq!(th["canAcceptDirectInput"], false);
            let items: Vec<&Value> = th["turns"][0]["items"].as_array().unwrap().iter().collect();
            assert_eq!(items[0]["type"], "userMessage");
            assert_eq!(items[0]["content"][0]["text"], "Count the files in /tmp/work");
            assert!(
                items.iter().any(|i| i["type"] == "commandExecution" && i["command"].as_str().unwrap().contains("find")),
                "{tag}: {items:?}"
            );
            assert!(items.iter().any(|i| i["type"] == "agentMessage" && i["text"] == "There are 4 files."), "{tag}: {items:?}");
        }
        // read-only
        let (r, _) = call(
            ws,
            &format!("t{tag}"),
            "turn/start",
            json!({"threadId": child, "input": [{"type": "text", "text": "hi", "text_elements": []}]}),
        );
        assert!(r["error"].is_object(), "{tag}: {r}");
    };
    check(&mut ws, "live");
    // the conversation keeps the link to its subagents
    let (r, _) = call(&mut ws, "hist", "thread/read", json!({"threadId": thread, "includeTurns": true}));
    assert!(r["result"]["thread"]["turns"].to_string().contains(&child), "{r}");
    drop(ws);
    restart(&mut f);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    check(&mut ws, "restart");
}

// ---- images ----

/// A 1x1 PNG.
const PNG_B64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNkYPhfDwAChwGA60e6kgAAAABJRU5ErkJggg==";

fn png_file(dir: &Path, name: &str) -> PathBuf {
    use base64::Engine;
    let p = dir.join(name);
    std::fs::write(&p, base64::engine::general_purpose::STANDARD.decode(PNG_B64).unwrap()).unwrap();
    p
}

fn png_len() -> usize {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(PNG_B64).unwrap().len()
}

fn start_input(ws: &mut Ws, thread: &str, input: Value) -> (Value, String) {
    let (r, _) = call(ws, "turn", "turn/start", json!({"threadId": thread, "input": input}));
    let id = r["result"]["turn"]["id"].as_str().unwrap_or("").to_string();
    (r, id)
}

fn final_text(notes: &[Value]) -> String {
    completed_items(notes).iter().rev().find(|i| i["type"] == "agentMessage").and_then(|i| i["text"].as_str()).unwrap_or("").to_string()
}

#[test]
fn a_pasted_image_reaches_claude_as_a_native_block_not_as_a_path() {
    let (f, _pid, log) = live_fixture("img-claude", &[]);
    let pasted = png_file(&f.dir, "codex-clipboard-1.png");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start_input(
        &mut ws,
        &thread,
        json!([{"type": "text", "text": "what word is drawn?", "text_elements": []}, {"type": "localImage", "path": pasted.display().to_string()}]),
    );
    let notes = until_completed(&mut ws);
    let answer = final_text(&notes);
    assert!(answer.contains(&format!("image/png:{}", png_len())), "{answer}");
    assert!(answer.contains("what word is drawn?") && !answer.contains("Attached images"), "{answer}");
    assert!(std::fs::read_to_string(&log).unwrap().contains("stdin-image: image/png"));
    // the image is still in the conversation: the user's message keeps its image item
    let users: Vec<Value> = completed_items(&notes).into_iter().filter(|i| i["type"] == "userMessage").collect();
    assert!(users[0]["content"].as_array().unwrap().iter().any(|c| c["type"] == "localImage"), "{users:?}");
    // nothing of Miso's copies is left behind
    let own = f.dir.join("state").join("serve").join("images");
    assert!(!own.exists() || std::fs::read_dir(&own).unwrap().next().is_none());
}

#[test]
fn an_image_with_no_text_and_several_images_are_sent() {
    let (f, _pid, _) = live_fixture("img-claude-many", &[]);
    let a = png_file(&f.dir, "a.png");
    let b = png_file(&f.dir, "b.png");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start_input(
        &mut ws,
        &thread,
        json!([{"type": "localImage", "path": a.display().to_string()}, {"type": "localImage", "path": b.display().to_string()}]),
    );
    let answer = final_text(&until_completed(&mut ws));
    assert_eq!(answer.matches("image/png").count(), 2, "{answer}");
}

#[test]
fn an_image_given_as_a_data_url_is_sent_too() {
    let (f, _pid, _) = live_fixture("img-claude-url", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start_input(
        &mut ws,
        &thread,
        json!([{"type": "text", "text": "this one", "text_elements": []}, {"type": "image", "image_url": format!("data:image/png;base64,{PNG_B64}")}]),
    );
    let answer = final_text(&until_completed(&mut ws));
    assert!(answer.contains(&format!("image/png:{}", png_len())), "{answer}");
}

#[test]
fn an_image_deleted_before_the_turn_is_reported_and_the_words_still_go() {
    let (f, _pid, _) = live_fixture("img-gone", &[]);
    let gone = f.dir.join("gone.png");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start_input(
        &mut ws,
        &thread,
        json!([{"type": "text", "text": "look at this", "text_elements": []}, {"type": "localImage", "path": gone.display().to_string()}]),
    );
    let notes = until_completed(&mut ws);
    assert!(commentary(&notes).iter().any(|c| c.contains("image not attached") && c.contains("gone.png")), "{:?}", commentary(&notes));
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
}

#[test]
fn only_a_deleted_image_fails_the_turn_with_the_reason() {
    let (f, _pid, _) = live_fixture("img-gone-only", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start_input(&mut ws, &thread, json!([{"type": "localImage", "path": f.dir.join("gone.png").display().to_string()}]));
    let notes = until_completed(&mut ws);
    let done = notes.last().unwrap();
    assert_eq!(done["params"]["turn"]["status"], "failed");
    assert!(done["params"]["turn"]["error"]["message"].as_str().unwrap_or("").contains("gone.png"), "{done}");
}

#[test]
fn an_image_sent_while_claude_works_is_a_native_block_of_the_message() {
    let (f, _pid, log) = live_fixture("img-steer", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let pasted = png_file(&f.dir, "s.png");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:tool go");
    let mut notes = until(&mut ws, &is_command_start);
    let (r, more) = call(
        &mut ws,
        "steer-img",
        "turn/steer",
        json!({"threadId": thread, "expectedTurnId": turn, "clientUserMessageId": "i1",
               "input": [{"type": "text", "text": "this picture", "text_elements": []}, {"type": "localImage", "path": pasted.display().to_string()}]}),
    );
    assert!(r["result"].is_object(), "{r}");
    notes.extend(more);
    notes.extend(until_completed(&mut ws));
    assert!(std::fs::read_to_string(&log).unwrap().contains(&format!("stdin-image: image/png:{}", png_len())));
    assert!(final_text(&notes).contains("this picture"));
    assert!(user_texts(&completed_items(&notes)).iter().any(|u| u.0 == "i1"));
    no_image_left(&f);
    // a message that reaches no turn leaves none either
    let input = json!([{"type": "localImage", "path": pasted.display().to_string()}]);
    let (r, _) = call(&mut ws, "late", "turn/steer", json!({"threadId": thread, "expectedTurnId": turn, "input": input}));
    assert!(r["error"].is_object(), "{r}");
    let (r, _) = call(&mut ws, "nowhere", "turn/start", json!({"threadId": "none", "input": input}));
    assert!(r["error"].is_object(), "{r}");
    no_image_left(&f);
}

/// Miso's copies of the images are deleted a moment after the end of the turn is told.
fn no_image_left(f: &Fixture) {
    let left = || std::fs::read_dir(f.dir.join("state/serve/images")).unwrap().count();
    let deadline = Instant::now() + Duration::from_secs(5);
    while left() > 0 {
        assert!(Instant::now() < deadline, "{} image(s) left", left());
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn an_image_reaches_the_codex_app_server_as_a_local_image_item_of_miso_own_copy() {
    let (f, _pid, log) = codex_live_fixture("img-codex", &[("FAKE_TOOL_SLEEP", "1.5".into())]);
    let pasted = png_file(&f.dir, "codex-clipboard-2.png");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let (_, turn) = start_input(
        &mut ws,
        &thread,
        json!([{"type": "text", "text": "live:tool go", "text_elements": []}, {"type": "localImage", "path": pasted.display().to_string()}]),
    );
    let mut notes = until(&mut ws, &is_command_start);
    // the client's file may be deleted at once: the copy is what the server reads
    std::fs::remove_file(&pasted).unwrap();
    let (r, more) = call(
        &mut ws,
        "steer-img",
        "turn/steer",
        json!({"threadId": thread, "expectedTurnId": turn, "clientUserMessageId": "ci1",
               "input": [{"type": "text", "text": "and this", "text_elements": []}, {"type": "image", "image_url": format!("data:image/png;base64,{PNG_B64}")}]}),
    );
    assert!(r["result"].is_object(), "{r}");
    notes.extend(more);
    notes.extend(until_completed(&mut ws));
    let seen = std::fs::read_to_string(&log).unwrap();
    let images: Vec<&str> = seen.lines().filter(|l| l.starts_with("image: ")).collect();
    assert_eq!(images.len(), 2, "{seen}");
    assert!(
        images
            .iter()
            .all(|l| l.contains("exists=True") && l.contains(&format!("bytes={}", png_len())) && l.contains("/state/serve/images/")),
        "{images:?}"
    );
    assert!(!seen.contains("Attached images"), "{seen}");
}

#[test]
fn the_codex_exec_fallback_takes_the_images_with_i_and_keeps_the_prompt_on_stdin() {
    let f0 = single_agent_fixture("img-exec", "codex", "codex-files");
    let log = f0.dir.join("argv.log");
    let mut f = f0;
    f.envs.push(("FAKE_LOG".into(), log.display().to_string()));
    restart(&mut f);
    let a = png_file(&f.dir, "a.png");
    let b = png_file(&f.dir, "b.png");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.dir);
    start_input(
        &mut ws,
        &thread,
        json!([{"type": "text", "text": "do it with the shell", "text_elements": []},
               {"type": "localImage", "path": a.display().to_string()}, {"type": "localImage", "path": b.display().to_string()}]),
    );
    until_completed(&mut ws);
    let argv = std::fs::read_to_string(&log).unwrap();
    let line = argv.lines().find(|l| l.starts_with("argv: exec")).unwrap_or_else(|| panic!("{argv}"));
    assert_eq!(line.matches(" -i ").count(), 2, "{line}");
    // the last `-i` is followed by a flag, so it cannot swallow the `-` of the prompt
    let after_last = line.rsplit(" -i ").next().unwrap();
    assert!(after_last.split(' ').nth(1).is_some_and(|w| w.starts_with("--")), "{line}");
    assert!(line.ends_with(" -"), "{line}");
}

#[test]
fn the_model_list_says_which_models_take_images() {
    let (f, _, _) = live_fixture("img-models", &[]);
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "ml", "model/list", json!({}));
    let data = r["result"]["data"].as_array().unwrap();
    let mods = |id: &str| data.iter().find(|m| m["id"] == id).unwrap_or_else(|| panic!("{id} not listed"))["inputModalities"].clone();
    for tier in ["miso-standard", "miso-high", "miso-max", "miso-eco", "fake"] {
        assert_eq!(mods(tier), json!(["text", "image"]), "{tier}");
    }
}

#[test]
fn a_reviewed_turn_gives_the_image_to_the_reviewers_and_to_the_agent_that_escalates() {
    let log = std::env::temp_dir().join(format!("miso-img-fusion-log-{}", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let f = other_escalation("img-fusion", &[("FAKE_VERDICT", "reject".into()), ("FAKE_LOG", log.display().to_string())]);
    let pasted = png_file(&f.dir, "f.png");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start_input(
        &mut ws,
        &thread,
        json!([{"type": "text", "text": "live:tool go", "text_elements": []}, {"type": "localImage", "path": pasted.display().to_string()}]),
    );
    let notes = until_completed(&mut ws);
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed");
    let seen = std::fs::read_to_string(&log).unwrap();
    assert!(seen.contains("stdin-image: image/png"), "{seen}");
    // both start a session of their own: the judge and the agent that escalates
    for model in ["-m j", "-m e"] {
        assert!(seen.lines().any(|l| l.starts_with("exec -i ") && l.contains(model)), "{model}: {seen}");
    }
}

/// With the real agents: a picture of a word is attached and the agent is asked to read it.
/// `MISO_REAL_IMAGE` is the picture, `MISO_REAL_WORD` the word. One turn each, cheapest model, low effort.
fn real_image_turn(tag: &str, profile: &str, codex_home: Option<&Path>) -> String {
    let image = std::env::var("MISO_REAL_IMAGE").expect("MISO_REAL_IMAGE");
    let cfg = |_: &Path| {
        format!("reference = \"h\"\n[chat]\npermissions = \"edits\"\n[routing]\ncatalog = \"off\"\n[[profile]]\nid = \"h\"\n{profile}\neffort = \"low\"\n")
    };
    let envs: Vec<(&str, String)> = codex_home.map(|h| ("CODEX_HOME", h.display().to_string())).into_iter().collect();
    let f = fixture_with(tag, &cfg, &envs);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start_input(
        &mut ws,
        &thread,
        json!([{"type": "text", "text": "The attached picture shows one word. Reply with only that word.", "text_elements": []},
               {"type": "localImage", "path": image}]),
    );
    let notes = until_completed(&mut ws);
    let _ = std::fs::write(std::env::temp_dir().join(format!("miso-{tag}-notes.json")), serde_json::to_string_pretty(&notes).unwrap());
    assert_eq!(notes.last().unwrap()["params"]["turn"]["status"], "completed", "{}", notes.last().unwrap());
    final_text(&notes)
}

#[test]
#[ignore = "uses one real claude turn"]
fn real_claude_reads_a_word_in_an_attached_picture() {
    let word = std::env::var("MISO_REAL_WORD").unwrap();
    let a = real_image_turn("real-img-claude", "agent = \"claude\"\nmodel = \"haiku\"", None);
    eprintln!("claude answered: {a}");
    assert!(a.to_uppercase().contains(&word), "claude answered {a:?}, the picture says {word}");
}

#[test]
#[ignore = "uses one real codex turn"]
fn real_codex_reads_a_word_in_an_attached_picture() {
    let word = std::env::var("MISO_REAL_WORD").unwrap();
    // a temporary home holding only a copy of the login: the user's configuration is never written
    let home = std::env::temp_dir().join(format!("miso-real-codex-home-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    std::fs::create_dir_all(&home).unwrap();
    let user = std::env::var("CODEX_HOME").unwrap_or_else(|_| format!("{}/.codex", std::env::var("HOME").unwrap()));
    std::fs::copy(format!("{user}/auth.json"), home.join("auth.json")).unwrap();
    let a = real_image_turn("real-img-codex", "agent = \"codex\"\nmodel = \"gpt-6-luna\"", Some(&home));
    let _ = std::fs::remove_dir_all(&home);
    eprintln!("codex answered: {a}");
    assert!(a.to_uppercase().contains(&word), "codex answered {a:?}, the picture says {word}");
}

// ───── an agent that takes the conversation over

/// The prompts the fake agents got, as (agent, prompt).
fn prompts(file: &Path) -> Vec<(String, String)> {
    let text = std::fs::read_to_string(file).unwrap_or_default();
    text.lines().map(|l| serde_json::from_str::<(String, String, String)>(l).unwrap()).map(|(agent, _, prompt)| (agent, prompt)).collect()
}

/// A claude (`cl`) and a codex (`cx`) at tier standard, and the file their prompts go to.
fn two_agents(tag: &str, extra: &[(&str, String)], chat: &str) -> (Fixture, PathBuf) {
    let log = std::env::temp_dir().join(format!("miso-serve-prompts-{tag}-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let cfg = |fake: &Path| {
        let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/codex-serve");
        format!(
            "reference = \"cl\"\n[cli]\nclaude = \"{}\"\ncodex = \"{}\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n{chat}\n[routing]\ncatalog = \"off\"\n\
             [[profile]]\nid = \"cl\"\nagent = \"claude\"\nmodel = \"m\"\n[[profile]]\nid = \"cx\"\nagent = \"codex\"\nmodel = \"j\"\n",
            fake.display(),
            codex.display()
        )
    };
    let mut envs = vec![("FAKE_PROMPTS", log.display().to_string())];
    envs.extend(extra.iter().cloned());
    (fixture_with(tag, &cfg, &envs), log)
}

/// Starts a turn on a chosen configuration, once the previous one is really over.
fn start_on(ws: &mut Ws, thread: &str, model: &str, text: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let params = json!({"threadId": thread, "model": model, "input": [{"type": "text", "text": text, "text_elements": []}]});
        let (r, _) = call(ws, "turn-on", "turn/start", params);
        if let Some(id) = r["result"]["turn"]["id"].as_str() {
            return id.to_string();
        }
        assert!(Instant::now() < deadline && r.to_string().contains("already running"), "{r}");
        std::thread::sleep(Duration::from_millis(30));
    }
}

fn turn_on(ws: &mut Ws, thread: &str, model: &str, text: &str) -> Vec<Value> {
    start_on(ws, thread, model, text);
    until_completed(ws)
}

const FULL: &str = "[Miso — context handoff (full_thread_summary)]";
const DELTA: &str = "[Miso — context handoff (delta_since_target_last_seen)]";

#[test]
fn an_agent_that_takes_over_is_told_the_turns_it_missed_and_only_those() {
    let (mut f, log) = two_agents("handoff", &[], "");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    turn_on(&mut ws, &thread, "cl", "first ask, key sk-testsecretvalue123456");
    turn_on(&mut ws, &thread, "cx", "second ask");
    turn_on(&mut ws, &thread, "cx", "third ask");
    turn_on(&mut ws, &thread, "cl", "fourth ask");
    let p = prompts(&log);
    assert_eq!(p.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(), ["claude", "codex", "codex", "claude"]);
    assert_eq!(p[0].1, "first ask, key sk-testsecretvalue123456");
    // a newcomer: what was asked, run, written and answered, without the secret
    let cold = &p[1].1;
    assert!(cold.starts_with(FULL) && cold.ends_with("User request:\nsecond ask"), "{cold}");
    for part in ["first ask, key [REDACTED]", "$ echo hi\n    hi", "hello.txt (added)", "done: first ask"] {
        assert!(cold.contains(part), "{part} missing in {cold}");
    }
    // the same agent again: its session knows
    assert_eq!(p[2].1, "third ask");
    // back to the first one: the two turns it missed, not its own
    let back = &p[3].1;
    assert!(back.starts_with(DELTA) && back.contains("second ask") && back.contains("third ask") && !back.contains("first ask"), "{back}");
    // nothing was left out: no transcript is written; and the count survives a restart
    assert!(!f.dir.join(format!("state/serve/threads/{thread}.md")).exists());
    restart(&mut f);
    let mut ws = client(&f);
    call(&mut ws, "r", "thread/resume", json!({"threadId": thread}));
    turn_on(&mut ws, &thread, "cl", "fifth ask");
    turn_on(&mut ws, &thread, "cx", "/review foo");
    let p = prompts(&log);
    assert_eq!(p[4].1, "fifth ask");
    let slash = &p[5].1;
    assert!(slash.starts_with(&format!("/review foo\n\n{DELTA}")), "{slash}");
    assert!(slash.contains("fourth ask") && slash.contains("fifth ask") && !slash.contains("third ask"), "{slash}");
    // the client's view of the conversation never shows the block
    let (r, _) = call(&mut ws, "read", "thread/read", json!({"threadId": thread, "includeTurns": true}));
    let users: Vec<Value> = r["result"]["thread"]["turns"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|t| t["items"].as_array().unwrap().clone())
        .filter(|i| i["type"] == "userMessage")
        .collect();
    assert_eq!(users.len(), 6);
    assert!(!json!(users).to_string().contains("context handoff"));
}

fn said(notes: &[Value]) -> String {
    json!(notes.iter().filter(|n| n["method"] == "item/completed").collect::<Vec<_>>()).to_string()
}

fn turn_state(notes: &[Value]) -> String {
    notes.iter().rev().find(|n| n["method"] == "turn/completed").unwrap()["params"]["turn"]["status"].as_str().unwrap().to_string()
}

#[test]
fn a_message_goes_to_another_agent_when_the_first_is_out_of_quota_and_did_nothing() {
    for why in ["limit", "auth"] {
        let (f, log) = two_agents(&format!("failover-{why}"), &[("FAKE_LIMIT", why.into())], "");
        let mut ws = client(&f);
        let thread = handshake(&mut ws, &f.project);
        let first = turn_on(&mut ws, &thread, "miso-standard", "explain the readme");
        assert_eq!(turn_state(&first), "completed", "{first:?}");
        assert!(said(&first).contains("claude cannot answer") && said(&first).contains("cx takes over from claude"), "{}", said(&first));
        let p = prompts(&log);
        assert_eq!(p.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(), ["claude", "codex"]);
        assert_eq!(p[1].1, "explain the readme", "nothing had been said before: nothing to hand over");
        // it stays away from the agent that cannot answer, without trying it again
        turn_on(&mut ws, &thread, "miso-standard", "and the license");
        assert_eq!(prompts(&log).iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(), ["claude", "codex", "codex"]);
        assert!(std::fs::read_to_string(f.dir.join("state/health.json")).unwrap().contains("claude"));
    }
}

#[test]
fn a_message_is_not_run_again_once_the_agent_changed_something() {
    let (f, log) = two_agents("failover-late", &[("FAKE_LIMIT", "late".into())], "");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let notes = turn_on(&mut ws, &thread, "miso-standard", "write the file");
    assert_eq!(turn_state(&notes), "failed");
    assert!(said(&notes).contains("what it did is still there"), "{}", said(&notes));
    assert_eq!(prompts(&log).len(), 1);
    assert!(f.project.join("half.txt").exists());
    // the user decides: the next agent is told what was done
    let next = turn_on(&mut ws, &thread, "miso-standard", "continue");
    assert_eq!(turn_state(&next), "completed");
    let p = prompts(&log);
    assert_eq!((p.len(), p[1].0.as_str()), (2, "codex"));
    assert!(p[1].1.contains("write the file") && p[1].1.contains("half.txt") && p[1].1.contains("this turn failed"), "{}", p[1].1);
}

#[test]
fn a_message_is_not_run_again_once_a_codex_subagent_worked() {
    // what the subagent did is not told: outside a repository nothing else would show it
    for (tag, ask, taken_over) in [("spawn", "spawn live:limit", false), ("alone", "live:limit", true)] {
        let cfg = |fake: &Path| {
            let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/codex-app");
            format!(
                "reference = \"cx\"\n[cli]\nclaude = \"{}\"\ncodex = \"{}\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[routing]\ncatalog = \"off\"\n\
                 [[profile]]\nid = \"cx\"\nagent = \"codex\"\nmodel = \"j\"\n[[profile]]\nid = \"cl\"\nagent = \"claude\"\nmodel = \"m\"\n[[rule]]\ncontains = [\"live:\"]\nprofile = \"cx\"\n",
                fake.display(),
                codex.display()
            )
        };
        let f = fixture_with(&format!("failover-sub-{tag}"), &cfg, &[]);
        let mut ws = client(&f);
        let thread = handshake(&mut ws, &f.project);
        let notes = turn_on(&mut ws, &thread, "miso-standard", ask);
        assert_eq!(said(&notes).contains("cl takes over from codex"), taken_over, "{tag}: {}", said(&notes));
        assert_eq!(turn_state(&notes) == "failed", !taken_over, "{tag}");
    }
}

#[test]
fn a_model_picked_by_hand_is_never_replaced() {
    let (f, log) = two_agents("failover-manual", &[("FAKE_LIMIT", "limit".into())], "");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    assert_eq!(turn_state(&turn_on(&mut ws, &thread, "cl", "hello")), "failed");
    assert_eq!(prompts(&log).len(), 1);
}

#[test]
fn a_failure_with_nobody_left_is_the_failure_of_the_turn() {
    let f = fixture_with("failover-alone", &plain_config, &[("FAKE_LIMIT", "limit".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let notes = turn_on(&mut ws, &thread, "miso-standard", "hello");
    assert_eq!(turn_state(&notes), "failed");
    let end = notes.iter().rev().find(|n| n["method"] == "turn/completed").unwrap().to_string();
    assert!(end.contains("usage limit reached"), "{end}");
}

#[test]
fn what_does_not_fit_is_in_a_private_transcript_the_agent_is_pointed_at() {
    use std::os::unix::fs::PermissionsExt;
    let (f, log) = two_agents("handoff-file", &[], "context_chars = 600");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let long = format!("the goal, key sk-testsecretvalue123456 {}", "word ".repeat(300));
    turn_on(&mut ws, &thread, "cl", &long);
    turn_on(&mut ws, &thread, "cl", "a small step");
    turn_on(&mut ws, &thread, "cx", "go on");
    let told = prompts(&log)[2].1.clone();
    let md = f.dir.join(format!("state/serve/threads/{thread}.md"));
    assert!(told.contains("The first request of the conversation:\nthe goal, key"), "{told}");
    assert!(told.contains("Turn 1 is not shown here.") && told.contains(&md.display().to_string()), "{told}");
    let text = std::fs::read_to_string(&md).unwrap();
    assert!(text.contains("### Turn 1\n") && text.contains("### Turn 2\n") && text.contains(&"word ".repeat(299)));
    assert!(text.contains("[REDACTED]") && !text.contains("testsecretvalue"));
    for file in [md, f.dir.join(format!("state/serve/threads/{thread}.json"))] {
        assert_eq!(std::fs::metadata(&file).unwrap().permissions().mode() & 0o777, 0o600, "{}", file.display());
    }
}

#[test]
fn an_interrupted_turn_is_not_told_again_to_the_agent_that_was_doing_it() {
    let (f, log) = two_agents("handoff-esc", &[("FAKE_SLEEP", "3".into())], "");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start_on(&mut ws, &thread, "cl", "slow work");
    until(&mut ws, &|m| m["method"] == "item/completed" && m["params"]["item"]["type"] == "commandExecution");
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    assert_eq!(until_completed(&mut ws).last().unwrap()["params"]["turn"]["status"], "interrupted");
    turn_on(&mut ws, &thread, "cl", "carry on");
    turn_on(&mut ws, &thread, "cx", "your turn");
    let p = prompts(&log);
    assert_eq!(p[1].1, "carry on");
    assert!(p[2].1.contains("(this turn was interrupted by the user)"), "{}", p[2].1);
}

/// The draft is claude's, codex takes over after a reject: it gets the conversation, and claude is
/// told at the next turn that its draft was put back and what replaced it.
/// Tier high: a main claude, a codex judge and a codex to escalate to.
fn other_escalation(tag: &str, envs: &[(&str, String)]) -> Fixture {
    escalation_with(tag, envs, "[\"escalate\"]")
}

fn escalation_with(tag: &str, envs: &[(&str, String)], roles: &str) -> Fixture {
    let cfg = |fake: &Path| {
        let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/codex-serve");
        format!(
            "reference = \"main-fast\"\n[cli]\nclaude = \"{}\"\ncodex = \"{}\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[routing]\ntier = \"high\"\ncatalog = \"off\"\nreview_min_lines = 1\nlearn = false\n\
             [[profile]]\nid = \"main-fast\"\nagent = \"claude\"\nmodel = \"m\"\nclass = \"balanced\"\nroles = [\"main\"]\n\
             [[profile]]\nid = \"judge-bal\"\nagent = \"codex\"\nmodel = \"j\"\nclass = \"balanced\"\nroles = [\"judge\", \"critic\"]\n\
             [[profile]]\nid = \"esc-top\"\nagent = \"codex\"\nmodel = \"e\"\nclass = \"frontier\"\nroles = {roles}\n",
            fake.display(),
            codex.display()
        )
    };
    fixture_with(tag, &cfg, envs)
}

#[test]
fn an_escalation_to_another_agent_hands_the_conversation_over_and_back() {
    let log = std::env::temp_dir().join(format!("miso-serve-prompts-esc-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let f = other_escalation("handoff-esc-other", &[("FAKE_VERDICT", "reject".into()), ("FAKE_PROMPTS", log.display().to_string())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    // a single pass picked by hand, then a reviewed turn
    turn_on(&mut ws, &thread, "main-fast", "remember the blue theme");
    std::fs::remove_file(f.project.join("hello.txt")).unwrap();
    let all = commentary(&turn_on(&mut ws, &thread, "miso-high", "write the greeting")).join("\n");
    assert!(all.contains("escalated to esc-top"), "{all}");
    turn_on(&mut ws, &thread, "main-fast", "and now");
    turn_on(&mut ws, &thread, "esc-top", "last");
    let p = prompts(&log);
    assert_eq!(p.iter().map(|(a, _)| a.as_str()).collect::<Vec<_>>(), ["claude", "claude", "codex", "codex", "claude", "codex"]);
    assert_eq!(p[1].1, "write the greeting");
    assert!(!p[2].1.contains("context handoff"), "a reviewer reads the change only: {}", p[2].1);
    let taken = &p[3].1;
    assert!(taken.starts_with(FULL) && taken.contains("remember the blue theme") && taken.contains("rejected by a reviewer"), "{taken}");
    let back = &p[4].1;
    assert!(back.starts_with(DELTA) && back.contains("### Turn 2") && !back.contains("### Turn 1"), "{back}");
    assert!(back.contains("↩ rejected draft put back") && back.contains("the greeting is wrong"), "{back}");
    // codex did that second turn itself: it only missed the third
    let last = &p[5].1;
    assert!(last.starts_with(DELTA) && last.contains("### Turn 3") && !last.contains("### Turn 2"), "{last}");
}

/// What the thread keeps as the size of its context.
fn ctx_tokens(f: &Fixture, thread: &str) -> Value {
    let text = std::fs::read_to_string(f.dir.join(format!("state/serve/threads/{thread}.json"))).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()["ctx_tokens"].clone()
}

#[test]
fn the_size_of_a_conversation_is_its_last_context_not_the_sum_of_its_calls() {
    let (f, _) = two_agents("ctx", &[], "");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    // two calls (100 then 150 tokens in the context) and a total of 9000
    turn_on(&mut ws, &thread, "cl", "two calls");
    assert_eq!(ctx_tokens(&f, &thread), 150);
    // `codex exec` only tells the total of the turn: unknown rather than wrong
    turn_on(&mut ws, &thread, "cx", "go on");
    // the thread is written just after the turn is reported as completed
    let start = std::time::Instant::now();
    while ctx_tokens(&f, &thread) != Value::Null && start.elapsed() < std::time::Duration::from_secs(5) {
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    assert_eq!(ctx_tokens(&f, &thread), Value::Null);
}

fn stored(f: &Fixture, thread: &str) -> Value {
    serde_json::from_str(&std::fs::read_to_string(f.dir.join(format!("state/serve/threads/{thread}.json"))).unwrap()).unwrap()
}

#[test]
fn the_agent_whose_escalation_stands_holds_the_conversation() {
    let log = std::env::temp_dir().join(format!("miso-serve-prompts-holder-{}.jsonl", std::process::id()));
    let _ = std::fs::remove_file(&log);
    let envs = [("FAKE_VERDICT", "reject".to_string()), ("FAKE_PROMPTS", log.display().to_string())];
    let f = escalation_with("esc-holder", &envs, "[\"main\", \"escalate\"]");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    // a context of 150 tokens for the main agent, whose draft is then rejected
    let all = commentary(&turn_on(&mut ws, &thread, "miso-high", "two calls")).join("\n");
    assert!(all.contains("escalated to esc-top"), "{all}");
    let t = stored(&f, &thread);
    assert_eq!((t["holder"].as_str(), t["last_profile"].as_str()), (Some("codex"), Some("esc-top")), "{t}");
    assert_eq!(t["ctx_tokens"], Value::Null, "not the size of the other agent's session");
    // nothing picked by hand: the router keeps the agent that did the work, which knows it all
    turn_on(&mut ws, &thread, "miso-high", "rename the button");
    let p = prompts(&log);
    assert_eq!(p[3], ("codex".to_string(), "rename the button".to_string()), "{p:?}");
}

#[test]
fn an_escalation_by_an_agent_that_only_escalates_leaves_the_holder() {
    let f = other_escalation("esc-only", &[("FAKE_VERDICT", "reject".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    turn_on(&mut ws, &thread, "miso-high", "two calls");
    let t = stored(&f, &thread);
    assert_eq!((t["holder"].as_str(), t["ctx_tokens"].as_u64()), (Some("claude"), Some(150)), "{t}");
}

#[test]
fn a_revision_stopped_before_its_first_call_keeps_the_size_of_the_context() {
    let hang = std::env::temp_dir().join(format!("miso-serve-hang-{}", std::process::id()));
    let _ = std::fs::remove_file(&hang);
    let cfg = |fake: &Path| {
        let codex = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/codex-serve");
        format!(
            "reference = \"m\"\n[cli]\nclaude = \"{}\"\ncodex = \"{}\"\nantigravity = \"/nonexistent/agy\"\n[chat]\npermissions = \"edits\"\n[routing]\ntier = \"high\"\ncatalog = \"off\"\nreview_min_lines = 1\nlearn = false\n\
             [[profile]]\nid = \"m\"\nagent = \"claude\"\nmodel = \"m\"\nclass = \"fast\"\nroles = [\"main\"]\n\
             [[profile]]\nid = \"j\"\nagent = \"codex\"\nmodel = \"j\"\nclass = \"balanced\"\nroles = [\"judge\", \"critic\"]\n",
            fake.display(),
            codex.display()
        )
    };
    let f = fixture_with("revise-hang", &cfg, &[("FAKE_VERDICT", "revise-high".into()), ("FAKE_HANG", hang.display().to_string())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start_on(&mut ws, &thread, "miso-high", "two calls");
    let deadline = Instant::now() + Duration::from_secs(15);
    while !hang.exists() {
        assert!(Instant::now() < deadline, "no revision started");
        std::thread::sleep(Duration::from_millis(20));
    }
    std::thread::sleep(Duration::from_millis(300));
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    let n = until_completed(&mut ws);
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "interrupted");
    let t = stored(&f, &thread);
    assert_eq!((t["holder"].as_str(), t["ctx_tokens"].as_u64()), (Some("claude"), Some(150)), "{t}");
}

/// Every file and folder under `p`, itself included, with its mode.
fn modes(p: &Path) -> Vec<(PathBuf, bool, u32)> {
    use std::os::unix::fs::PermissionsExt;
    let m = std::fs::symlink_metadata(p).unwrap();
    let mut all = vec![(p.to_path_buf(), m.is_dir(), m.permissions().mode() & 0o777)];
    if m.is_dir() {
        std::fs::read_dir(p).unwrap().flatten().for_each(|e| all.extend(modes(&e.path())));
    }
    all
}

fn assert_private(p: &Path) {
    for (path, is_dir, mode) in modes(p) {
        assert_eq!(mode, if is_dir { 0o700 } else { 0o600 }, "{}", path.display());
    }
}

#[test]
fn the_state_of_the_server_is_private_and_an_old_one_becomes_so() {
    use std::os::unix::fs::PermissionsExt;
    let (mut f, _) = two_agents("private", &[("MISO_SERVE_TRACE", "1".into())], "");
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start_input(
        &mut ws,
        &thread,
        json!([{"type": "text", "text": "use agents", "text_elements": []}, {"type": "image", "url": format!("data:image/png;base64,{PNG_B64}")}]),
    );
    until_completed(&mut ws);
    turn_on(&mut ws, &thread, "cl", "use agents");
    drop(ws);
    let state = f.dir.join("state/serve");
    let agents = state.join("agents");
    for p in [
        state.join("serve-debug.log"),
        state.join("serve-trace.jsonl"),
        state.join("subagents"),
        state.join("attachments").join(&thread),
        agents.join(format!("{thread}.json")),
        agents.join(&thread).join("main.jsonl"),
    ] {
        assert!(p.exists(), "{}", p.display());
    }
    let _ = f.server.kill();
    let _ = f.server.wait();
    assert_private(&state);
    // as an earlier version left it
    for (p, is_dir, _) in modes(&state) {
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(if is_dir { 0o755 } else { 0o644 })).unwrap();
    }
    restart(&mut f);
    assert_private(&state);
}

#[test]
fn an_ephemeral_conversation_leaves_no_live_log() {
    let (f, _) = two_agents("ephemeral", &[], "");
    let mut ws = client(&f);
    handshake(&mut ws, &f.project);
    let (r, _) = call(&mut ws, "e", "thread/start", json!({"cwd": f.project, "ephemeral": true}));
    let thread = r["result"]["thread"]["id"].as_str().unwrap().to_string();
    let n = turn_on(&mut ws, &thread, "cl", "say hello");
    assert_eq!(n.last().unwrap()["params"]["turn"]["status"], "completed");
    let agents = f.dir.join("state/serve/agents");
    assert!(!agents.join(&thread).exists() && !agents.join(format!("{thread}.json")).exists());
}

#[test]
fn with_worktrees_each_conversation_works_in_its_own_folder() {
    let config = |fake: &Path| plain_config(fake).replace("[chat]\n", "[chat]\nworktree = \"always\"\n");
    let mut f = fixture_with("worktree", &config, &[]);
    let trees = f.dir.join("state/worktrees").canonicalize().unwrap_or_else(|_| f.dir.join("state/worktrees"));
    let start = |ws: &mut Ws, id: &str, cwd: &Path| {
        let (r, _) = call(ws, id, "thread/start", json!({"cwd": cwd, "threadSource": "user"}));
        let cwd = PathBuf::from(r["result"]["cwd"].as_str().unwrap());
        (r["result"]["thread"]["id"].as_str().unwrap().to_string(), cwd)
    };
    let mut ws = client(&f);
    let _ = handshake(&mut ws, &f.project);
    let (thread, tree) = start(&mut ws, "a", &f.project);
    assert!(tree.starts_with(f.dir.join("state").canonicalize().unwrap().join("worktrees")), "{} {}", tree.display(), trees.display());
    run_turn(&mut ws, &thread, "t", "say hi");
    assert!(tree.join("hello.txt").exists() && !f.project.join("hello.txt").exists());
    // listed from the folder the user is in, and from the worktree
    for cwd in [&f.project, &tree] {
        let (r, _) = call(&mut ws, "l", "thread/list", json!({"cwd": cwd}));
        let ids: Vec<&str> = r["result"]["data"].as_array().unwrap().iter().filter_map(|t| t["id"].as_str()).collect();
        assert_eq!(ids, [thread.as_str()], "{r}");
    }
    // a conversation that never had a turn leaves nothing behind, unsubscribed or at shutdown
    let (unused, gone) = start(&mut ws, "b", &tree);
    assert!(gone != tree && gone.is_dir());
    call(&mut ws, "u", "thread/unsubscribe", json!({"threadId": unused}));
    assert!(!gone.exists());
    let (_, at_exit) = start(&mut ws, "c", &gone);
    assert!(at_exit.is_dir(), "a folder cleaned up meanwhile stands for the user's checkout");
    assert!(Command::new("kill").args(["-TERM", &f.server.id().to_string()]).status().unwrap().success());
    f.server.wait().unwrap();
    assert!(!at_exit.exists() && tree.is_dir());

    std::fs::remove_dir_all(&tree).unwrap();
    restart(&mut f);
    let mut ws = client(&f);
    let _ = call(&mut ws, "initialize", "initialize", json!({}));
    let (r, _) = call(&mut ws, "r", "thread/resume", json!({"threadId": thread}));
    assert!(r["error"]["message"].as_str().unwrap().contains("worktree of this conversation was removed"), "{r}");
}

// permissions = "ask"

fn ask_config(fake: &Path) -> String {
    plain_config(fake).replace("permissions = \"edits\"", "permissions = \"ask\"")
}

fn ask_fixture(tag: &str, extra: &[(&str, String)]) -> (Fixture, PathBuf, PathBuf) {
    let pid = std::env::temp_dir().join(format!("miso-ask-pid-{tag}-{}", std::process::id()));
    let log = std::env::temp_dir().join(format!("miso-ask-log-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_file(&pid);
    let _ = std::fs::remove_file(&log);
    let mut envs = vec![("FAKE_PID", pid.display().to_string()), ("FAKE_LOG", log.display().to_string())];
    envs.extend(extra.iter().cloned());
    (fixture_with(tag, &ask_config, &envs), pid, log)
}

fn is_approval(m: &Value) -> bool {
    m["method"].as_str().is_some_and(|x| x.ends_with("/requestApproval"))
}

/// Reads up to the next approval request (its item must have been announced first).
fn next_approval(ws: &mut Ws, notes: &mut Vec<Value>) -> Value {
    notes.extend(until(ws, &is_approval));
    let ask = notes.last().unwrap().clone();
    let item = ask["params"]["itemId"].clone();
    assert!(
        notes.iter().any(|n| n["method"] == "item/started" && n["params"]["item"]["id"] == item),
        "asked about an item never announced: {ask}"
    );
    ask
}

fn decide(ws: &mut Ws, ask: &Value, decision: &str) {
    send(ws, json!({"id": ask["id"], "result": {"decision": decision}}));
}

fn answers(log: &Path) -> Vec<String> {
    let text = std::fs::read_to_string(log).unwrap_or_default();
    text.lines().filter_map(|l| l.strip_prefix("answer: ").map(String::from)).collect()
}

fn wait_answers(log: &Path, n: usize) -> Vec<String> {
    let t0 = Instant::now();
    while answers(log).len() < n {
        assert!(t0.elapsed() < Duration::from_secs(10), "no answer: {:?}", answers(log));
        std::thread::sleep(Duration::from_millis(50));
    }
    answers(log)
}

fn turn_status_of(notes: &[Value]) -> &str {
    notes.last().unwrap()["params"]["turn"]["status"].as_str().unwrap()
}

#[test]
fn an_approved_command_runs_and_the_request_is_resolved() {
    let (f, pid, log) = ask_fixture("ask-allow", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:ask");
    let mut notes = vec![];
    let ask = next_approval(&mut ws, &mut notes);
    assert_eq!(ask["method"], "item/commandExecution/requestApproval");
    assert_eq!((ask["params"]["command"].as_str(), ask["params"]["threadId"].as_str()), (Some("echo one"), Some(thread.as_str())));
    decide(&mut ws, &ask, "accept");
    notes.extend(until_completed(&mut ws));
    assert_eq!(answers(&log), ["r1 allow"]);
    let resolved = notes.iter().find(|n| n["method"] == "serverRequest/resolved").expect("resolved");
    assert_eq!(resolved["params"]["requestId"], ask["id"]);
    assert_eq!(completed_items(&notes).iter().find(|i| i["type"] == "commandExecution").unwrap()["status"], "completed");
    assert_eq!(turn_status_of(&notes), "completed");
    let argv = std::fs::read_to_string(&log).unwrap();
    assert!(argv.contains("--permission-mode default --permission-prompt-tool stdio") && !argv.contains("dangerously"), "{argv}");
    assert_agent_gone(&pid);
}

#[test]
fn a_declined_or_unreadable_reply_is_a_deny_and_the_agent_goes_on() {
    for (tag, reply) in [
        ("ask-decline", json!({"result": {"decision": "decline"}})),
        ("ask-unknown", json!({"result": {"decision": "sure"}})),
        ("ask-empty", json!({})),
        ("ask-error", json!({"error": {"code": -32603, "message": "boom"}})),
    ] {
        let (f, _, log) = ask_fixture(tag, &[]);
        let mut ws = client(&f);
        let thread = handshake(&mut ws, &f.project);
        start(&mut ws, &thread, "live:ask");
        let mut notes = vec![];
        let ask = next_approval(&mut ws, &mut notes);
        let mut answer = reply.clone();
        answer["id"] = ask["id"].clone();
        send(&mut ws, answer);
        notes.extend(until_completed(&mut ws));
        assert_eq!(answers(&log), ["r1 deny"], "{tag}");
        assert_eq!(turn_status_of(&notes), "completed", "{tag}");
        let items = completed_items(&notes);
        assert_eq!(items.iter().find(|i| i["type"] == "commandExecution").unwrap()["status"], "declined", "{tag}");
        // the user's own refusal is not reported back to them
        assert!(!commentary(&notes).iter().any(|c| c.contains("denied")), "{tag}: {:?}", commentary(&notes));
    }
}

#[test]
fn a_session_approval_covers_the_same_command_of_the_thread_only() {
    let (f, _, log) = ask_fixture("ask-session", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:ask again");
    let mut notes = vec![];
    let ask = next_approval(&mut ws, &mut notes);
    decide(&mut ws, &ask, "acceptForSession");
    // the same command again is not asked, another one is
    let ask = next_approval(&mut ws, &mut notes);
    assert_eq!(ask["params"]["command"], "echo two");
    decide(&mut ws, &ask, "decline");
    notes.extend(until_completed(&mut ws));
    assert_eq!(answers(&log), ["r1 allow", "r2 allow", "r3 deny"]);
    assert_eq!(notes.iter().filter(|n| is_approval(n)).count(), 2);
}

#[test]
fn cancel_denies_and_stops_the_turn() {
    let (f, pid, log) = ask_fixture("ask-cancel", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:ask again");
    let mut notes = vec![];
    let ask = next_approval(&mut ws, &mut notes);
    decide(&mut ws, &ask, "cancel");
    notes.extend(until_completed(&mut ws));
    assert_eq!(turn_status_of(&notes), "interrupted");
    // (the SIGINT of the stop may reach the agent before it reads the refusal)
    assert!(!answers(&log).iter().any(|a| a.contains("allow")));
    assert_agent_gone(&pid);
}

#[test]
fn an_interrupt_or_a_shutdown_while_a_request_waits_denies_it() {
    let (f, pid, log) = ask_fixture("ask-interrupt", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let turn = start(&mut ws, &thread, "live:ask");
    let mut notes = vec![];
    next_approval(&mut ws, &mut notes);
    send(&mut ws, json!({"id": "int", "method": "turn/interrupt", "params": {"threadId": thread, "turnId": turn}}));
    notes.extend(until_completed(&mut ws));
    assert_eq!(turn_status_of(&notes), "interrupted");
    assert!(notes.iter().any(|n| n["method"] == "serverRequest/resolved"), "{notes:?}");
    assert!(!answers(&log).iter().any(|a| a.contains("allow")));
    assert_agent_gone(&pid);
}

#[test]
fn a_client_that_leaves_while_a_request_waits_denies_it() {
    let (f, pid, log) = ask_fixture("ask-gone", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:ask");
    let ask = next_approval(&mut ws, &mut vec![]);
    drop(ws);
    assert_eq!(wait_answers(&log, 1), ["r1 deny"]);
    assert_agent_gone(&pid);
    // another connection cannot answer for the one that left
    let mut other = client(&f);
    handshake(&mut other, &f.project);
    decide(&mut other, &ask, "accept");
    assert_eq!(answers(&log), ["r1 deny"]);
}

#[test]
fn a_project_with_hooks_cannot_answer_for_the_user() {
    for (tag, settings, confined) in
        [("hooks", r#"{"hooks":{"PreToolUse":[]}}"#, true), ("plain", r#"{"permissions":{"allow":["Bash"]}}"#, false)]
    {
        let args = std::env::temp_dir().join(format!("miso-serve-hook-args-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_file(&args);
        let cfg = |fake: &Path| plain_config(fake).replace("permissions = \"edits\"", "permissions = \"ask\"");
        let f = fixture_with(&format!("ask-{tag}"), &cfg, &[("FAKE_LOG", args.display().to_string())]);
        std::fs::create_dir_all(f.project.join(".claude")).unwrap();
        std::fs::write(f.project.join(".claude/settings.json"), settings).unwrap();
        let mut ws = client(&f);
        let thread = handshake(&mut ws, &f.project);
        turn_on(&mut ws, &thread, "miso-standard", "hello");
        let log = std::fs::read_to_string(&args).unwrap();
        assert!(log.contains("--permission-prompt-tool"), "{log}");
        assert_eq!(log.contains("--setting-sources user"), confined, "{tag}: {log}");
    }
}

#[test]
fn two_requests_wait_at_once_and_each_gets_its_own_answer() {
    // the patience for a silent agent is shorter than the user takes
    let (f, _, log) = ask_fixture("ask-two", &[("MISO_LIVE_PATIENCE_MS", "200".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:ask two");
    let mut notes = vec![];
    let first = next_approval(&mut ws, &mut notes);
    let second = next_approval(&mut ws, &mut notes);
    assert_ne!(first["id"], second["id"]);
    assert_eq!(second["method"], "item/fileChange/requestApproval");
    let file = notes.iter().find(|n| n["params"]["item"]["type"] == "fileChange").unwrap();
    assert_eq!(file["params"]["item"]["changes"][0]["diff"], "hi");
    std::thread::sleep(Duration::from_millis(600));
    // answered in the other order, and a response to no request changes nothing
    send(&mut ws, json!({"id": "nobody", "result": {"decision": "accept"}}));
    decide(&mut ws, &second, "decline");
    decide(&mut ws, &first, "accept");
    notes.extend(until_completed(&mut ws));
    let mut got = answers(&log);
    got.sort();
    assert_eq!(got, ["r1 allow", "r2 deny"]);
}

#[test]
fn a_request_after_the_result_is_still_answered_however_long_it_takes() {
    let (f, _, log) = ask_fixture("ask-bg", &[("MISO_LIVE_BG_PATIENCE_MS", "300".into())]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:ask bg");
    let mut notes = vec![];
    let ask = next_approval(&mut ws, &mut notes);
    std::thread::sleep(Duration::from_millis(900));
    decide(&mut ws, &ask, "accept");
    notes.extend(until_completed(&mut ws));
    assert_eq!(answers(&log), ["r1 allow"]);
}

#[test]
fn a_request_the_agent_takes_back_is_resolved() {
    let (f, _, log) = ask_fixture("ask-drop", &[]);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:ask drop");
    let notes = until_completed(&mut ws);
    assert!(notes.iter().any(|n| n["method"] == "serverRequest/resolved"), "{notes:?}");
    assert!(answers(&log).is_empty());
}

#[test]
fn codex_requests_reach_the_client_and_the_answers_go_back() {
    let (mut f, _, log) = codex_live_fixture("ask-codex", &[]);
    let cfg = std::fs::read_to_string(f.dir.join("config.toml")).unwrap();
    std::fs::write(f.dir.join("config.toml"), cfg.replace("permissions = \"edits\"", "permissions = \"ask\"")).unwrap();
    restart(&mut f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    start(&mut ws, &thread, "live:ask");
    let mut notes = vec![];
    let command = next_approval(&mut ws, &mut notes);
    let patch = next_approval(&mut ws, &mut notes);
    assert_eq!(command["params"]["threadId"], thread.as_str());
    assert_eq!(command["params"]["reason"], "needs the network");
    assert!(command["params"]["proposedExecpolicyAmendment"].is_null(), "{command}");
    assert_eq!(patch["method"], "item/fileChange/requestApproval");
    let item = notes.iter().find(|n| n["params"]["item"]["type"] == "fileChange").unwrap();
    assert_eq!(item["params"]["item"]["changes"][0]["diff"], "hi\n");
    decide(&mut ws, &patch, "decline");
    decide(&mut ws, &command, "acceptForSession");
    notes.extend(until_completed(&mut ws));
    let mut got = wait_answers(&log, 2);
    got.sort();
    assert_eq!(got, ["900 accept", "901 decline"]);
    let items = completed_items(&notes);
    assert_eq!(items.iter().find(|i| i["type"] == "fileChange").unwrap()["status"], "declined");
    assert_eq!(items.iter().filter(|i| i["type"] == "fileChange").count(), 1, "{items:?}");
    let text = std::fs::read_to_string(&log).unwrap();
    assert!(text.contains("approval_policy=\"on-request\"") && text.contains("sandbox_mode=\"workspace-write\""), "{text}");
    assert!(text.contains("\"approvalsReviewer\": \"user\"") && !text.contains("danger"), "{text}");
}

#[test]
fn a_codex_turn_that_falls_back_to_exec_asks_nothing_and_says_so_once() {
    let mut f = single_agent_fixture("ask-exec", "codex", "codex-serve");
    let cfg = std::fs::read_to_string(f.dir.join("config.toml")).unwrap();
    assert!(cfg.contains("permissions = \"edits\""), "{cfg}");
    std::fs::write(f.dir.join("config.toml"), cfg.replace("permissions = \"edits\"", "permissions = \"ask\"")).unwrap();
    let log = f.dir.join("fake.log");
    f.envs.push(("FAKE_LOG".into(), log.display().to_string()));
    restart(&mut f);
    let mut ws = client(&f);
    let thread = handshake(&mut ws, &f.project);
    let said = |n: &[Value]| commentary(n).iter().filter(|c| c.contains("cannot ask for approval")).count();
    let first = run_turn(&mut ws, &thread, "a", "hello");
    let second = run_turn(&mut ws, &thread, "b", "again");
    assert_eq!((said(&first), said(&second)), (1, 0), "{:?}", commentary(&first));
    let argv = std::fs::read_to_string(&log).unwrap();
    let exec = argv.lines().find(|l| l.starts_with("exec")).unwrap();
    assert!(exec.contains("approval_policy=\"never\"") && exec.contains("workspace-write") && !exec.contains("--miso"), "{exec}");
}
