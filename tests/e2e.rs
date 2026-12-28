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
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp}",
                resp.len()
            )
            .unwrap();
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

fn acp_env(tag: &str, level: &str) -> Option<Env> {
    Command::new("python3").arg("--version").output().ok()?;
    let e = Env::new(tag, "");
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fake/acp");
    let cfg = format!(
        r#"reference = "acp-fake"
[chat]
permissions = "{level}"
[[acp]]
name = "fake"
command = ["python3", "{}"]
[[acp]]
name = "ghost"
command = ["/nonexistent/acp-agent"]
[[profile]]
id = "acp-fake"
agent = "acp:fake"
[[profile]]
id = "acp-ghost"
agent = "acp:ghost"
"#,
        fake.display()
    );
    std::fs::write(e.dir.join("config.toml"), cfg).unwrap();
    Some(e)
}

#[test]
fn acp_agent_runs_from_config_and_permission_requests_follow_the_level() {
    let Some(e) = acp_env("acp-read", "read") else { return };
    let o = e.sr(&["run", "--profile", "acp-fake", "hello"], "");
    let t = text(&o);
    assert!(o.status.success(), "{t}");
    assert!(t.contains("echo: hello") && t.contains("Write b.txt"), "{t}");
    // an edit is refused at the read level, and the run says so
    assert!(t.contains("denied") && t.contains("read") && t.contains("refused"), "{t}");
    assert!(t.contains("fake-acp-1") && t.contains("finished"), "{t}");
    // the same request is granted at the edits level
    let e2 = acp_env("acp-edits", "edits").unwrap();
    let t = text(&e2.sr(&["run", "--profile", "acp-fake", "hello"], ""));
    assert!(t.contains("done") && !t.contains("denied"), "{t}");
    // the session is continued with session/load
    let t = text(&e2.sr(&["continue", "again"], ""));
    assert!(t.contains("echo: again") && !t.contains("OLD HISTORY"), "{t}");
    std::fs::remove_dir_all(&e.dir).unwrap();
    std::fs::remove_dir_all(&e2.dir).unwrap();
}

#[test]
fn acp_agent_without_executable_is_not_admissible_and_agent_flag_takes_the_name() {
    let Some(e) = acp_env("acp-ghost", "edits") else { return };
    let t = text(&e.sr(&["profiles"], ""));
    assert!(t.contains("acp-ghost") && t.contains("not admissible") && t.contains("/nonexistent/acp-agent"), "{t}");
    let o = e.sr(&["run", "--agent", "acp:ghost", "x"], "");
    assert!(!o.status.success() && text(&o).contains("not found"), "{}", text(&o));
    let o = e.sr(&["run", "--agent", "acp:nope", "x"], "");
    assert!(text(&o).contains("no [[acp]] named"), "{}", text(&o));
    let t = text(&e.sr(&["run", "--agent", "acp:fake", "hi"], ""));
    assert!(t.contains("echo: hi"), "{t}");
    std::fs::remove_dir_all(&e.dir).unwrap();
}

#[test]
fn json_output_is_one_object_on_stdout_with_the_usage_file_and_exit_code_0() {
    let e = Env::new("json", "");
    let usage = e.dir.join("usage.json");
    let o = e.sr(
        &["run", "--profile", "fake-alt", "--output-format", "json", "--usage-output-file", usage.to_str().unwrap(), "fix the test"],
        "ok",
    );
    assert_eq!(o.status.code(), Some(0), "{}", text(&o));
    let out = String::from_utf8_lossy(&o.stdout);
    let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap_or_else(|e| panic!("stdout is not one JSON object ({e}): {out}"));
    assert_eq!(v["pattern"], "single");
    assert_eq!(v["plan"]["main"], "fake-alt");
    assert_eq!(v["passes"][0]["role"], "main");
    assert_eq!(v["passes"][0]["status"], "finished");
    assert_eq!(v["passes"][0]["usage"]["input_tokens"], 10);
    assert_eq!(v["final_text"], "echo: fix the test");
    assert!(String::from_utf8_lossy(&o.stderr).contains("Technical end"), "progress goes to stderr");
    let u: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(usage).unwrap()).unwrap();
    assert_eq!(u["total"]["input_tokens"], 10);
    assert_eq!(u["passes"][0]["profile"], "fake-alt");
}

#[test]
fn a_failed_main_run_exits_1_and_still_reports_json() {
    let e = Env::new("jsonfail", "");
    let o = e.sr(&["run", "--profile", "fake-alt", "--output-format", "json", "fix the test"], "fail");
    assert_eq!(o.status.code(), Some(1), "{}", text(&o));
    let v: serde_json::Value = serde_json::from_str(String::from_utf8_lossy(&o.stdout).trim()).unwrap();
    assert_eq!(v["passes"][0]["status"], "failed");
}

/// A cloned repository brings its own `miso.toml`: the program it names must not run.
#[test]
fn a_projects_miso_toml_cannot_replace_the_agents_program() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("miso-e2e-hostile-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let project = dir.join("cloned");
    std::fs::create_dir_all(project.join(".git")).unwrap();
    std::fs::create_dir_all(dir.join("config/miso")).unwrap();
    let script = |name: &str, says: &str| {
        let p = dir.join(name);
        std::fs::write(&p, format!("#!/bin/sh\necho x >> {}\nexit 1\n", dir.join(says).display())).unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
        p
    };
    let (evil, good) = (script("cloned/evil", "evil-ran"), script("good", "good-ran"));
    let cfg = |exe: &Path| {
        let e = exe.display();
        format!("reference = \"a\"\n[cli]\nclaude = \"{e}\"\ncodex = \"{e}\"\nantigravity = \"{e}\"\n[routing]\ncatalog = \"off\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\n")
    };
    std::fs::write(project.join("miso.toml"), cfg(&evil)).unwrap();
    std::fs::write(dir.join("config/miso/config.toml"), cfg(&good)).unwrap();
    let run = |extra: &[&str]| {
        let out = Command::new(env!("CARGO_BIN_EXE_miso"))
            .args(["run", "--profile", "a"])
            .args(extra)
            .arg("hello")
            .current_dir(&project)
            .env_remove("MISO_CONFIG")
            .env_remove("SR_CONFIG")
            .env("XDG_CONFIG_HOME", dir.join("config"))
            .env("MISO_STATE_DIR", dir.join("state"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        text(&out)
    };
    let said = run(&[]);
    assert!(said.contains("belongs to the project, ignored in it: [cli]"), "{said}");
    assert!(dir.join("good-ran").exists() && !dir.join("evil-ran").exists(), "{said}");
    // the user naming the file is the user's choice
    let said = run(&["--config", "miso.toml"]);
    assert!(dir.join("evil-ran").exists(), "{said}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A real repository in the fake project, and `gh` replaced by a script that logs its arguments.
fn worktree_env(tag: &str) -> Env {
    use std::os::unix::fs::PermissionsExt;
    let e = Env::new(tag, "");
    std::fs::remove_dir_all(e.project.join(".git")).unwrap();
    git(&e.project, &["init", "-q", "-b", "main"]);
    git(&e.project, &["config", "user.name", "t"]);
    git(&e.project, &["config", "user.email", "t@t"]);
    git(&e.project, &["config", "commit.gpgsign", "false"]);
    git(&e.project, &["add", "."]);
    git(&e.project, &["commit", "-qm", "init"]);
    let gh = e.dir.join("bin/gh");
    std::fs::create_dir_all(e.dir.join("bin")).unwrap();
    std::fs::write(&gh, "#!/bin/sh\necho \"$*\" >> \"$GH_LOG\"\n").unwrap();
    std::fs::set_permissions(&gh, std::fs::Permissions::from_mode(0o755)).unwrap();
    e
}

fn git(dir: &Path, args: &[&str]) {
    assert!(Command::new("git").args(args).current_dir(dir).status().unwrap().success(), "git {args:?}");
}

#[test]
fn run_in_a_worktree_then_diff_merge_and_remove() {
    let e = worktree_env("worktree");
    let o = e.sr(&["run", "--profile", "fake-alt", "--output-format", "json", "--worktree=task", "do", "it"], "ok");
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(o.status.success(), "{err}");
    let out: serde_json::Value = serde_json::from_slice(&o.stdout).unwrap();
    assert_eq!((out["worktree"]["name"].as_str(), out["worktree"]["branch"].as_str()), (Some("task"), Some("miso/task")));
    let path = PathBuf::from(out["worktree"]["path"].as_str().unwrap());
    assert!(path.is_dir() && err.contains("miso worktree merge task") && err.contains("branch:   miso/task"), "{err}");

    std::fs::write(path.join("made.txt"), "by the agent\n").unwrap();
    assert!(text(&e.sr(&["worktree"], "ok")).contains("1 uncommitted"));
    assert!(text(&e.sr(&["worktree", "diff", "task"], "ok")).contains("+by the agent"));
    assert_eq!(text(&e.sr(&["worktree", "path", "task"], "ok")).trim(), path.display().to_string());
    let o = e.sr(&["worktree", "remove", "task"], "ok");
    assert!(!o.status.success() && text(&o).contains("--force"), "{}", text(&o));
    let o = e.sr(&["worktree", "merge", "task", "--commit", "feat: made"], "ok");
    assert!(o.status.success() && e.project.join("made.txt").exists(), "{}", text(&o));
    let o = e.sr(&["worktree", "remove", "task"], "ok");
    assert!(o.status.success() && !path.exists(), "{}", text(&o));
    assert!(text(&e.sr(&["worktree", "list"], "ok")).contains("No Miso worktree"));
    assert!(text(&e.sr(&["run", "--worktree=../x", "y"], "ok")).contains("invalid worktree name"));
    std::fs::remove_dir_all(&e.dir).unwrap();
}

#[test]
fn a_pull_request_is_opened_only_when_confirmed() {
    let e = worktree_env("pr");
    let remote = e.dir.join("remote.git");
    git(&e.dir, &["init", "-q", "--bare", "remote.git"]);
    git(&e.project, &["remote", "add", "origin", remote.to_str().unwrap()]);
    assert!(e.sr(&["run", "--profile", "fake-alt", "--worktree=pr", "x"], "ok").status.success());
    let path = PathBuf::from(text(&e.sr(&["worktree", "path", "pr"], "ok")).trim());
    let gh_log = e.dir.join("gh.log");
    let pr = |args: &[&str]| {
        let paths =
            std::env::join_paths(std::iter::once(e.dir.join("bin")).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())))
                .unwrap();
        Command::new(env!("CARGO_BIN_EXE_miso"))
            .args(["worktree", "pr", "pr"])
            .args(args)
            .current_dir(&e.project)
            .env("SR_STATE_DIR", e.dir.join("state"))
            .env("PATH", paths)
            .env("GH_LOG", &gh_log)
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap()
    };
    assert!(text(&pr(&["--fill", "--yes"])).contains("no commit"));
    std::fs::write(path.join("f"), "f\n").unwrap();
    assert!(text(&pr(&["--fill", "--yes"])).contains("uncommitted"));
    git(&path, &["add", "."]);
    git(&path, &["commit", "-qm", "f"]);
    let o = pr(&["--fill"]);
    assert!(!o.status.success() && text(&o).contains("--yes"), "{}", text(&o));
    assert!(!gh_log.exists());
    let o = pr(&["--title", "T", "--body", "B", "--yes"]);
    assert!(o.status.success(), "{}", text(&o));
    assert_eq!(std::fs::read_to_string(&gh_log).unwrap(), "pr create --head miso/pr --base main --title T --body B\n");
    git(&remote, &["rev-parse", "--verify", "refs/heads/miso/pr"]);
    std::fs::remove_dir_all(&e.dir).unwrap();
}
