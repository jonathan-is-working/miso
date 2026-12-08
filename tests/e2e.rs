//! End-to-end tests of the router with a fake `claude` CLI (no account needed).
//! They test the router only, never the quality of an agent's work.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Env {
    dir: PathBuf,
    project: PathBuf,
    log: PathBuf,
}

impl Env {
    fn new(tag: &str, selector: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("sr-e2e-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let project = dir.join("proj");
        std::fs::create_dir_all(project.join(".git")).unwrap();
        std::fs::write(project.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
        let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/claude");
        let cfg = format!(
            r#"reference = "fake-ref"
[cli]
claude = "{}"
codex = "/nonexistent/codex"
antigravity = "/nonexistent/agy"
{selector}
[[profile]]
id = "fake-ref"
agent = "claude"
model = "ref-model"
effort = "high"
[[profile]]
id = "fake-alt"
agent = "claude"
model = "alt-model"
effort = "low"
[[profile]]
id = "codex-x"
agent = "codex"
model = "m"
"#,
            fake.display()
        );
        std::fs::write(dir.join("config.toml"), cfg).unwrap();
        let log = dir.join("argv.log");
        Env { dir, project, log }
    }

    fn sr(&self, args: &[&str], mode: &str) -> Output {
        Command::new(env!("CARGO_BIN_EXE_miso"))
            .args(args)
            .current_dir(&self.project)
            .env("SR_CONFIG", self.dir.join("config.toml"))
            .env("SR_STATE_DIR", self.dir.join("state"))
            .env("FAKE_LOG", &self.log)
            .env("FAKE_MODE", mode)
            .env("SR_TEST_KEY", "dummy")
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn argv_lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log).unwrap_or_default().lines().map(String::from).collect()
    }
}

fn text(o: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&o.stdout), String::from_utf8_lossy(&o.stderr))
}

#[test]
fn manual_run_then_status_then_continue() {
    let e = Env::new("manual", "");
    let o = e.sr(&["run", "--profile", "fake-alt", "fix the test"], "ok");
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("manual choice"), "{t}");
    assert!(t.contains("echo: fix the test"), "{t}");
    assert!(t.contains("Technical end: finished"), "{t}");
    assert!(t.contains("0.0100 USD"), "{t}");

    // state survives a new process
    let s = text(&e.sr(&["status"], "ok"));
    assert!(s.contains("fake-session-1") && s.contains("finished") && s.contains("fake-alt"), "{s}");

    let o = e.sr(&["continue", "still failing"], "ok");
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("Resume") && t.contains("no selector call"), "{t}");
    let argv = e.argv_lines();
    assert_eq!(argv.len(), 2);
    assert!(!argv[0].contains("--resume"));
    assert!(argv[1].contains("--resume fake-session-1") && argv[1].contains("--model alt-model"), "{argv:?}");
    std::fs::remove_dir_all(&e.dir).unwrap();
}

#[test]
fn selector_network_failure_falls_back_to_reference() {
    // unreachable endpoint → exactly one failed attempt, then the reference profile
    let sel = r#"[selector]
provider = "openai"
model = "small"
api_key_env = "SR_TEST_KEY"
base_url = "http://127.0.0.1:9"
timeout_secs = 2
"#;
    let e = Env::new("fallback", sel);
    let o = e.sr(&["run", "do something"], "ok");
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("reference configuration") && t.contains("selector failed"), "{t}");
    assert!(t.contains("[fake-ref]"), "{t}");
    assert!(t.contains("excluded: codex-x"), "{t}");
    std::fs::remove_dir_all(&e.dir).unwrap();
}

#[test]
fn failed_agent_is_reported_as_failed_and_manual_errors_are_explicit() {
    let e = Env::new("fail", "");
    let o = e.sr(&["run", "--profile", "fake-ref", "x"], "fail");
    let t = text(&o);
    assert_eq!(o.status.code(), Some(1), "{t}");
    assert!(t.contains("Technical end: failed") && t.contains("simulated"), "{t}");

    // unavailable CLI → explicit error, no substitution
    let o = e.sr(&["run", "--agent", "codex", "x"], "ok");
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o).contains("not found"));
    // incompatible effort
    let o = e.sr(&["run", "--agent", "claude", "--effort", "turbo", "x"], "ok");
    assert_eq!(o.status.code(), Some(2));
    assert_eq!(e.argv_lines().len(), 1, "no agent launched for invalid manual choices");
    std::fs::remove_dir_all(&e.dir).unwrap();
}

#[test]
fn continue_without_task_is_a_clear_error() {
    let e = Env::new("nocont", "");
    let o = e.sr(&["continue", "x"], "ok");
    assert_eq!(o.status.code(), Some(2));
    assert!(text(&o).contains("no task"));
    std::fs::remove_dir_all(&e.dir).unwrap();
}

/// Minimal mock of the Anthropic Messages API: counts requests, records the body.
fn mock_llm(reply: &'static str) -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use std::io::{BufRead, BufReader, Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let b2 = bodies.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut s = stream.unwrap();
            let mut r = BufReader::new(s.try_clone().unwrap());
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                r.read_line(&mut line).unwrap();
                if line == "\r\n" || line.is_empty() {
                    break;
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    len = v.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; len];
            r.read_exact(&mut body).unwrap();
            b2.lock().unwrap().push(String::from_utf8_lossy(&body).to_string());
            let resp = serde_json_reply(reply);
            write!(s, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}", resp.len()).unwrap();
        }
    });
    (url, bodies)
}

fn serde_json_reply(text: &str) -> String {
    let escaped = text.replace('\\', "\\\\").replace('"', "\\\"");
    format!(r#"{{"content":[{{"type":"text","text":"{escaped}"}}],"usage":{{"input_tokens":120,"output_tokens":20}}}}"#)
}

#[test]
fn multiple_candidates_use_exactly_one_selector_call() {
    let (url, bodies) = mock_llm(r#"{"selected_config_id":"fake-alt","reason":"small task","uncertain":false}"#);
    let sel = format!(
        "[selector]\nprovider = \"anthropic\"\nmodel = \"small\"\napi_key_env = \"SR_TEST_KEY\"\nbase_url = \"{url}\"\ninput_usd_per_mtok = 1.0\noutput_usd_per_mtok = 5.0\n"
    );
    let e = Env::new("llm", Box::leak(sel.into_boxed_str()));
    let o = e.sr(&["run", "rename a variable"], "ok");
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("[fake-alt]") && t.contains("LLM selector (1 call)") && t.contains("small task"), "{t}");
    assert!(t.contains("120 tokens in / 20 out, 0.00022 USD"), "{t}");
    let b = bodies.lock().unwrap();
    assert_eq!(b.len(), 1, "exactly one selector call");
    assert!(b[0].contains("rename a variable") && b[0].contains("id=fake-ref") && b[0].contains("Rust"));
    assert!(!b[0].contains("codex-x"), "non-admissible profiles are not sent");
    assert!(!b[0].contains("dummy"), "API key never in the body");
    drop(b);
    // continuation: no further selector call
    let o = e.sr(&["continue", "again"], "ok");
    assert!(o.status.success());
    assert_eq!(bodies.lock().unwrap().len(), 1);
    // manual choice: no selector call either
    let o = e.sr(&["run", "--profile", "fake-ref", "x"], "ok");
    assert!(o.status.success());
    assert_eq!(bodies.lock().unwrap().len(), 1);
    std::fs::remove_dir_all(&e.dir).unwrap();
}
