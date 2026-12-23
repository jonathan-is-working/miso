//! `miso refresh-models` and the TUI's `/refresh-models`: re-read the models every CLI offers.
//!
//! 1. Miso's own catalogue is fetched again (`catalog::load(cfg, true)`), so `/model` lists the
//!    current models.
//! 2. When the user's native model router is installed, its installer re-discovers the models
//!    and re-renders the model-dependent files (`install.sh --refresh-models --codex --agy`; only
//!    that command is ever run from that repository).
//!
//! Nothing here fails the whole command: a step that cannot run says why and the next one goes on.

use crate::catalog;
use crate::registry::{AgentKind, Config};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Marker the client's `/refresh-models` sends as `threadId` of `account/rateLimits/read`.
pub const MARKER: &str = "miso:refresh-models";

/// How long the installer may run.
const INSTALLER_TIMEOUT: Duration = Duration::from_secs(120);

/// One result: a title and short notes (a note starting with `✗` is an error).
#[derive(Debug, Clone, PartialEq)]
pub struct Block {
    pub title: String,
    pub notes: Vec<String>,
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Folder holding the router's `models.json`.
pub fn models_dir() -> PathBuf {
    std::env::var_os("NATIVE_MODEL_ROUTER_HOME").map(PathBuf::from).unwrap_or_else(|| home().join(".native-model-router"))
}

fn is_router(dir: &Path) -> bool {
    dir.join("install.sh").is_file() && dir.join("lib/router_models.py").is_file()
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None => PathBuf::from(p),
    }
}

/// The native router's checkout: `[native_router] path` (an error when it is not one), else the
/// `source` of its `models.json`, else `<home>/Projects/native-model-router`. `Ok(None)`: not installed.
pub fn locate(cfg: &Config, models_dir: &Path, home: &Path) -> Result<Option<PathBuf>, String> {
    if let Some(p) = &cfg.native_router.path {
        let dir = expand(p);
        return if is_router(&dir) {
            Ok(Some(dir))
        } else {
            Err(format!("[native_router] path {} has no install.sh and lib/router_models.py", dir.display()))
        };
    }
    let from_models = std::fs::read_to_string(models_dir.join("models.json"))
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v["source"].as_str().map(expand));
    for dir in from_models.into_iter().chain([home.join("Projects/native-model-router")]) {
        if is_router(&dir) {
            return Ok(Some(dir));
        }
    }
    Ok(None)
}

/// What the installer printed, sorted.
#[derive(Debug, Default, PartialEq)]
pub struct Installed {
    /// Files written (`install`).
    pub changed: Vec<String>,
    pub unchanged: usize,
    /// Lines that say something was skipped or went wrong.
    pub problems: Vec<String>,
}

pub fn parse_installer(out: &str) -> Installed {
    let mut r = Installed::default();
    for line in out.lines().map(str::trim).filter(|l| !l.is_empty()) {
        if let Some(f) = line.strip_prefix("install ") {
            r.changed.push(f.trim().to_string());
        } else if line.starts_with("unchanged ") {
            r.unchanged += 1;
        } else if line.starts_with("skipped ") {
            r.problems.push(line.to_string());
        }
    }
    r
}

/// `luna`, `sol`, `helium`: a model id without its vendor, version and level.
fn short_model(id: &str) -> String {
    let parts: Vec<&str> = id
        .split('-')
        .filter(|p| !matches!(*p, "gpt" | "gemini" | "claude" | "low" | "medium" | "high") && !p.starts_with(|c: char| c.is_ascii_digit()))
        .collect();
    if parts.is_empty() {
        id.to_string()
    } else {
        parts.join("-")
    }
}

/// `fast luna low · balanced sol medium · deep astra high`, from the router's `models.json`.
pub fn tiers_line(models: &Value, tool: &str) -> Option<String> {
    let t = &models["tools"][tool]["tiers"];
    let parts: Vec<String> = ["fast", "balanced", "deep"]
        .iter()
        .filter_map(|tier| {
            let m = &t[*tier];
            let id = m["model"].as_str()?;
            let level = m["effort"].as_str().or(m["level"].as_str()).unwrap_or("");
            Some(format!("{tier} {} {level}", short_model(id)).trim_end().to_string())
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

fn tool_title(tool: &str) -> &'static str {
    match tool {
        "claude" => "Claude",
        "codex" => "Codex",
        _ => "Agy",
    }
}

/// Runs the installer (only `--refresh-models` and the tool flags) with a time limit.
fn run_installer(dir: &Path, tools: &[String]) -> Result<String, String> {
    run_installer_within(dir, tools, INSTALLER_TIMEOUT)
}

fn run_installer_within(dir: &Path, tools: &[String], limit: Duration) -> Result<String, String> {
    use std::os::unix::process::CommandExt;
    let mut cmd = Command::new("bash");
    // its own process group, so a timeout takes the installer's children down with it
    cmd.process_group(0);
    cmd.arg("install.sh").arg("--refresh-models");
    for t in tools {
        cmd.arg(format!("--{t}"));
    }
    let mut child = cmd
        .current_dir(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run install.sh: {e}"))?;
    // read both pipes while it runs so that a chatty installer never blocks on a full pipe
    let (mut o, mut e) = (child.stdout.take(), child.stderr.take());
    let out = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(o) = o.as_mut() {
            let _ = std::io::Read::read_to_string(o, &mut s);
        }
        s
    });
    let err = std::thread::spawn(move || {
        let mut s = String::new();
        if let Some(e) = e.as_mut() {
            let _ = std::io::Read::read_to_string(e, &mut s);
        }
        s
    });
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if start.elapsed() > limit => {
                // SAFETY: plain kill(2) on the group this function created
                unsafe { libc::kill(-(child.id() as i32), libc::SIGKILL) };
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("install.sh did not end within {}s", limit.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("install.sh: {e}")),
        }
    };
    let (out, err) = (out.join().unwrap_or_default(), err.join().unwrap_or_default());
    if status.success() {
        Ok(out)
    } else {
        let why = err.lines().chain(out.lines()).rev().find(|l| !l.trim().is_empty()).unwrap_or("no output");
        Err(format!("install.sh failed ({status}): {}", crate::adapters::short(why, 200)))
    }
}

/// The native router step: one block per tool, or one block saying why nothing ran.
pub fn refresh_native_router(cfg: &Config, models_dir: &Path, home: &Path) -> Vec<Block> {
    let dir = match locate(cfg, models_dir, home) {
        Ok(Some(d)) => d,
        Ok(None) => {
            return vec![Block {
                title: "Native router".into(),
                notes: vec!["not installed (no native-model-router checkout found)".into()],
            }]
        }
        Err(e) => return vec![Block { title: "Native router".into(), notes: vec![format!("✗ {e}")] }],
    };
    let tools: Vec<String> = cfg.native_router.tools.iter().filter(|t| matches!(t.as_str(), "claude" | "codex" | "agy")).cloned().collect();
    if tools.is_empty() {
        return vec![Block {
            title: "Native router".into(),
            notes: vec!["✗ [native_router] tools names none of claude, codex, agy".into()],
        }];
    }
    let out = match run_installer(&dir, &tools) {
        Ok(o) => o,
        Err(e) => return vec![Block { title: "Native router".into(), notes: vec![format!("✗ {e}")] }],
    };
    let done = parse_installer(&out);
    let models: Value =
        std::fs::read_to_string(models_dir.join("models.json")).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let mut blocks: Vec<Block> = tools
        .iter()
        .map(|t| {
            let mut notes = vec![];
            let stale = models["tools"][t.as_str()]["stale"] == true;
            if stale {
                notes.push("✗ models could not be re-read, the previous choice is kept".to_string());
            }
            Block { title: format!("{}: {}", tool_title(t), tiers_line(&models, t).unwrap_or_else(|| "no tiers resolved".into())), notes }
        })
        .collect();
    let summary = if done.changed.is_empty() {
        format!("files unchanged ({})", done.unchanged)
    } else {
        format!("updated: {}", done.changed.join(", "))
    };
    if let Some(b) = blocks.first_mut() {
        b.notes.insert(0, summary);
    }
    for p in done.problems {
        blocks.push(Block { title: "Native router".into(), notes: vec![format!("✗ {p}")] });
    }
    blocks
}

/// The whole refresh with the real catalogue and folders.
pub fn run_real(cfg: &Config) -> Vec<Block> {
    run(cfg, |c| catalog::load(c, true), &models_dir(), &home())
}

/// The whole refresh. `catalog_fn` gives the catalogue (fresh in production, a stub in tests).
pub fn run(cfg: &Config, catalog_fn: impl FnOnce(&Config) -> catalog::Catalog, models_dir: &Path, home: &Path) -> Vec<Block> {
    // the router re-resolves the models first: the catalogue then reads its fresh `models.json`
    let router = refresh_native_router(cfg, models_dir, home);
    let cat = catalog_fn(cfg);
    let count = |k: AgentKind| cat.models.iter().filter(|m| m.agent == k).count();
    let mut notes: Vec<String> = cat.errors.iter().map(|e| format!("✗ {e}")).collect();
    if cfg.routing.catalog == "off" {
        notes.push("[routing] catalog is off: /model lists the profiles of the configuration".into());
    }
    let mut blocks = vec![Block {
        title: format!(
            "Catalogue: {} models (Claude {}, Codex {}, Agy {})",
            cat.models.len(),
            count(AgentKind::Claude),
            count(AgentKind::Codex),
            count(AgentKind::Antigravity)
        ),
        notes,
    }];
    blocks.extend(router);
    blocks
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    fn cfg(extra: &str) -> Config {
        Config::parse(&format!("{}\n{extra}", crate::registry::tests::SAMPLE)).unwrap()
    }

    /// A folder that looks like the router, with a fake installer that prints `body`.
    fn fake_router(root: &Path, body: &str) -> PathBuf {
        let dir = root.join("router");
        std::fs::create_dir_all(dir.join("lib")).unwrap();
        std::fs::write(dir.join("lib/router_models.py"), "").unwrap();
        std::fs::write(dir.join("install.sh"), format!("#!/usr/bin/env bash\necho \"$@\" > \"{}/args\"\n{body}\n", root.display()))
            .unwrap();
        std::fs::set_permissions(dir.join("install.sh"), std::fs::Permissions::from_mode(0o755)).unwrap();
        dir
    }

    #[test]
    fn timeout_kills_the_installers_children() {
        let root = tmp("group-kill");
        let pidfile = root.join("child.pid");
        let dir = fake_router(&root, &format!("sleep 300 &\necho $! > \"{}\"\nwait", pidfile.display()));
        let r = run_installer_within(&dir, &[], Duration::from_millis(700));
        assert!(r.unwrap_err().contains("did not end"));
        let pid: i32 = std::fs::read_to_string(&pidfile).unwrap().trim().parse().unwrap();
        let gone = (0..50).any(|_| {
            // kill(pid, 0) fails with ESRCH once the process is gone (a zombie counts as alive, so check state)
            let alive = std::fs::read_to_string(format!("/proc/{pid}/stat")).map(|s| !s.contains(") Z")).unwrap_or(false);
            if alive {
                std::thread::sleep(Duration::from_millis(50));
            }
            !alive
        });
        assert!(gone, "the sleep child survived the timeout");
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("miso-refresh-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    const MODELS: &str = r#"{"tools":{"codex":{"stale":false,"tiers":{"fast":{"model":"gpt-6-luna","effort":"low"},"balanced":{"model":"gpt-6.2-sol","effort":"medium"},"deep":{"model":"gpt-6.3-astra","effort":"high"}}},
        "agy":{"tiers":{"fast":{"model":"gemini-helium-low","level":"low"}}}}}"#;

    #[test]
    fn parses_what_the_installer_prints() {
        let r = parse_installer(
            "  unchanged codex/a.toml\n  install codex/balanced_worker.toml\n  backup  x -> y\n  install AGENTS.md (router block)\n  skipped deep.toml (no resolved model, run --refresh-models)\n  saved /h/models.json\n",
        );
        assert_eq!(r.changed, ["codex/balanced_worker.toml", "AGENTS.md (router block)"]);
        assert_eq!(r.unchanged, 1);
        assert_eq!(r.problems.len(), 1);
    }

    #[test]
    fn writes_the_tiers_the_way_the_summary_shows_them() {
        let m: Value = serde_json::from_str(MODELS).unwrap();
        assert_eq!(tiers_line(&m, "codex").unwrap(), "fast luna low · balanced sol medium · deep astra high");
        assert_eq!(tiers_line(&m, "agy").unwrap(), "fast helium low");
        assert!(tiers_line(&m, "claude").is_none());
    }

    #[test]
    fn locates_the_router_by_config_then_models_json_then_home() {
        let root = tmp("locate");
        let home = root.join("home");
        let mdir = root.join("models");
        std::fs::create_dir_all(&mdir).unwrap();
        // nothing installed
        assert_eq!(locate(&cfg(""), &mdir, &home).unwrap(), None);
        // the conventional place
        let conv = home.join("Projects/native-model-router");
        std::fs::create_dir_all(conv.join("lib")).unwrap();
        std::fs::write(conv.join("install.sh"), "").unwrap();
        std::fs::write(conv.join("lib/router_models.py"), "").unwrap();
        assert_eq!(locate(&cfg(""), &mdir, &home).unwrap(), Some(conv));
        // the `source` of models.json comes first
        let other = fake_router(&root, "");
        std::fs::write(mdir.join("models.json"), format!("{{\"source\":\"{}\"}}", other.display())).unwrap();
        assert_eq!(locate(&cfg(""), &mdir, &home).unwrap(), Some(other.clone()));
        // the configured path wins, and a wrong one is an error
        let c = cfg(&format!("[native_router]\npath = \"{}\"", other.display()));
        assert_eq!(locate(&c, &mdir, &home).unwrap(), Some(other));
        let bad = cfg("[native_router]\npath = \"/nonexistent/router\"");
        assert!(locate(&bad, &mdir, &home).unwrap_err().contains("install.sh"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn runs_only_the_refresh_with_the_configured_tools_and_reports_the_files() {
        let root = tmp("run");
        let dir = fake_router(&root, "echo '  install codex/balanced_worker.toml'; echo '  unchanged codex/fast_explorer.toml'");
        let mdir = root.join("models");
        std::fs::create_dir_all(&mdir).unwrap();
        std::fs::write(mdir.join("models.json"), MODELS).unwrap();
        let c = cfg(&format!("[native_router]\npath = \"{}\"", dir.display()));
        let blocks = refresh_native_router(&c, &mdir, &root);
        assert_eq!(std::fs::read_to_string(root.join("args")).unwrap().trim(), "--refresh-models --codex --agy");
        assert_eq!(blocks[0].title, "Codex: fast luna low · balanced sol medium · deep astra high");
        assert_eq!(blocks[0].notes, ["updated: codex/balanced_worker.toml"]);
        assert_eq!(blocks[1].title, "Agy: fast helium low");
        let tools = cfg(&format!("[native_router]\npath = \"{}\"\ntools = [\"claude\"]", dir.display()));
        refresh_native_router(&tools, &mdir, &root);
        assert_eq!(std::fs::read_to_string(root.join("args")).unwrap().trim(), "--refresh-models --claude");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_failing_installer_is_a_line_not_a_failure() {
        let root = tmp("fail");
        let dir = fake_router(&root, "echo 'python3 is required' >&2; exit 1");
        let c = cfg(&format!("[native_router]\npath = \"{}\"", dir.display()));
        let blocks = refresh_native_router(&c, &root, &root);
        assert_eq!(blocks.len(), 1);
        assert!(
            blocks[0].notes[0].starts_with("✗ install.sh failed") && blocks[0].notes[0].contains("python3 is required"),
            "{:?}",
            blocks
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_catalogue_block_counts_models_and_lists_errors() {
        let cat = catalog::Catalog { fetched_at: 0, models: vec![], errors: vec!["codex: boom".into()], ..Default::default() };
        let none = tmp("none");
        let c = cfg("[native_router]\npath = \"/nonexistent\"");
        let blocks = run(&c, |_| cat, &none, &none);
        assert!(blocks[0].title.starts_with("Catalogue: 0 models"));
        assert_eq!(blocks[0].notes, ["✗ codex: boom"]);
        assert!(blocks[1].notes[0].starts_with("✗ [native_router] path"));
    }
}
