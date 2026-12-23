//! `miso ui`: serve in-process on a free loopback port and run the stock Codex TUI against it.

use super::Server;
use crate::registry::Config;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Where the isolated Codex home of the TUI lives (never the user's `~/.codex`).
pub fn codex_home() -> PathBuf {
    if let Some(h) = std::env::var_os("MISO_CODEX_HOME") {
        return PathBuf::from(h);
    }
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join(".miso/codex-home")
}

/// The TUI executable and whether it is the Miso build (`false`: the stock `codex` on PATH).
///
/// Looked up in order: `MISO_CODEX_BIN`, `~/.miso/bin/miso-tui`, a `miso-tui` next to the miso
/// executable, then `codex` on PATH.
pub fn tui_bin() -> (String, bool) {
    if let Ok(b) = std::env::var("MISO_CODEX_BIN") {
        return (b, true);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("miso-tui")));
    for c in [Some(home.join(".miso/bin/miso-tui")), beside].into_iter().flatten() {
        if c.is_file() {
            return (c.to_string_lossy().into_owned(), true);
        }
    }
    ("codex".into(), false)
}

/// The variable that carries the run's token to the client.
const TOKEN_ENV: &str = "MISO_UI_TOKEN";

/// The command line of the client: `codex --remote ws://addr <extra...>`.
///
/// The folder is given (`--cd`) because the resume picker of a remote server lists every thread
/// unless the client knows its own folder.
pub fn client_command(bin: &str, addr: std::net::SocketAddr, home: &Path, token: &str, cwd: &Path, extra: &[String]) -> Command {
    let mut c = Command::new(bin);
    c.arg("--remote").arg(format!("ws://{addr}")).args(["--remote-auth-token-env", TOKEN_ENV]);
    if !extra.iter().any(|a| a == "--cd" || a == "-C" || a.starts_with("--cd=")) {
        c.arg("--cd").arg(cwd);
    }
    c.args(extra).env("CODEX_HOME", home).env(TOKEN_ENV, token).env("MISO_VERSION", env!("CARGO_PKG_VERSION"));
    c
}

/// The status line of the isolated home: the folder (`~/…`) with its git branch (`[main]`) and
/// the thread name, then the 5 h and weekly usage and the context the client shows from Miso's
/// quota readings. The routed model (`Miso → …`) is drawn at the far right by the client itself.
pub const STATUS_LINE: [&str; 6] = ["current-dir", "git-branch", "thread-name", "five-hour-limit", "weekly-limit", "context-used"];

/// The line written by earlier versions, replaced by the current one (a line the user edited stays).
const OLD_STATUS_LINE: &str =
    r#"status_line = ["model-with-reasoning", "current-dir", "thread-name", "five-hour-limit", "weekly-limit", "context-used"]"#;

fn status_line_text() -> String {
    format!("status_line = [{}]", STATUS_LINE.iter().map(|i| format!("\"{i}\"")).collect::<Vec<_>>().join(", "))
}

/// Writes the settings of the isolated home that the TUI reads itself (`collapse_turn_details`,
/// `status_line`), keeping whatever the user already set there: a file that does not parse is
/// left alone (with a warning) and missing keys are inserted as text, comments untouched.
pub fn ensure_home_config(conf: &Path) {
    let mut text = std::fs::read_to_string(conf).unwrap_or_default();
    if text.contains(OLD_STATUS_LINE) {
        text = text.replace(OLD_STATUS_LINE, &status_line_text());
        let _ = std::fs::write(conf, &text);
    }
    let Ok(doc) = text.parse::<toml::Table>() else {
        eprintln!("miso ui: {} does not parse as TOML: left as it is (the status line and tool details may be hidden)", conf.display());
        return;
    };
    let tui = doc.get("tui").and_then(|t| t.as_table());
    if doc.contains_key("tui") && tui.is_none() {
        return;
    }
    let status = status_line_text();
    let mut missing: Vec<String> = vec![];
    if tui.is_none_or(|t| !t.contains_key("collapse_turn_details")) {
        missing.push("collapse_turn_details = false".into());
    }
    if tui.is_none_or(|t| !t.contains_key("status_line")) {
        missing.push(status);
    }
    if missing.is_empty() {
        return;
    }
    let new = if tui.is_none() {
        let head =
            if text.trim().is_empty() { "# written by `miso ui`; yours to edit\n".to_string() } else { format!("{}\n\n", text.trim_end()) };
        format!("{head}[tui]\n{}\n", missing.join("\n"))
    } else {
        // a `[tui]` header line: the missing keys go right under it
        let mut lines: Vec<String> = text.lines().map(String::from).collect();
        let Some(at) = lines.iter().position(|l| l.trim() == "[tui]") else {
            eprintln!("miso ui: [tui] in {} is not a plain table: left as it is", conf.display());
            return;
        };
        for (i, m) in missing.into_iter().enumerate() {
            lines.insert(at + 1 + i, m);
        }
        lines.join("\n") + "\n"
    };
    let _ = std::fs::write(conf, new);
}

pub fn run(cfg: Config, cwd: PathBuf, extra: &[String]) -> Result<ExitCode, String> {
    let cfg_ui = cfg.ui.clone();
    let home = codex_home();
    std::fs::create_dir_all(&home).map_err(|e| format!("cannot create {}: {e}", home.display()))?;
    // shown settings of the isolated home, written once: the tool calls stay visible after a turn
    ensure_home_config(&home.join("config.toml"));
    let token = super::new_token();
    let server = Server::start(cfg, "ws://127.0.0.1:0", cwd.clone(), crate::sessions::default_dir().join("serve"), token.clone())?;
    // a signal to miso (not to the TUI, which is in raw mode) must not leave agents writing
    let sh = server.shared();
    let _ = ctrlc::set_handler(move || {
        super::shutdown(&sh);
        std::process::exit(130);
    });
    let (bin, miso_build) = tui_bin();
    if !miso_build {
        eprintln!("miso ui: miso-tui not found, using the stock Codex UI (build it with scripts/build-tui.sh)");
    }
    let mut cmd = client_command(&bin, server.addr, &home, &token, &cwd, extra);
    cmd.current_dir(&cwd);
    let user_home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    if let Some(theme) = cfg_ui.theme_file_in(&user_home) {
        cmd.env("MISO_THEME_FILE", theme);
    }
    let status = cmd.status().map_err(|e| format!("cannot start `{bin}`: {e} (set MISO_CODEX_BIN)"));
    server.stop();
    let status = status?;
    Ok(ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_theme_file_is_the_configured_one_else_the_default_when_it_exists() {
        use crate::registry::UiConfig;
        let home = std::env::temp_dir().join(format!("miso-ui-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("second-brain/data")).unwrap();
        let ui = UiConfig::default();
        assert_eq!(ui.theme_file_in(&home), None, "no file: the TUI keeps its own colours");
        std::fs::write(home.join("second-brain/data/theme.json"), "{}").unwrap();
        assert_eq!(ui.theme_file_in(&home), Some(home.join("second-brain/data/theme.json")));
        std::fs::write(home.join("mine.json"), "{}").unwrap();
        let mine = UiConfig { theme_file: Some("~/mine.json".into()) };
        assert_eq!(mine.theme_file_in(&home), Some(home.join("mine.json")));
        let gone = UiConfig { theme_file: Some("/nonexistent/theme.json".into()) };
        assert_eq!(gone.theme_file_in(&home), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    use super::*;

    #[test]
    fn the_home_config_gets_the_status_line_without_overwriting_the_users_choice() {
        let dir = std::env::temp_dir().join(format!("miso-ui-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("config.toml");
        // an older file with only the setting written before
        std::fs::write(&conf, "[tui]\ncollapse_turn_details = false\n").unwrap();
        ensure_home_config(&conf);
        let t: toml::Table = std::fs::read_to_string(&conf).unwrap().parse().unwrap();
        assert!(t["tui"]["status_line"].as_array().unwrap().iter().any(|v| v.as_str() == Some("five-hour-limit")));
        // the line of an earlier version is replaced by the current one
        std::fs::write(&conf, format!("[tui]\n{OLD_STATUS_LINE}\n")).unwrap();
        ensure_home_config(&conf);
        let t: toml::Table = std::fs::read_to_string(&conf).unwrap().parse().unwrap();
        let items: Vec<&str> = t["tui"]["status_line"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(items[..2], ["current-dir", "git-branch"]);
        // the user's own line stays
        std::fs::write(&conf, "[tui]\nstatus_line = [\"current-dir\"]\ncollapse_turn_details = true\n").unwrap();
        ensure_home_config(&conf);
        let t: toml::Table = std::fs::read_to_string(&conf).unwrap().parse().unwrap();
        assert_eq!((t["tui"]["status_line"].as_array().unwrap().len(), t["tui"]["collapse_turn_details"].as_bool()), (1, Some(true)));
        // comments survive, keys are added under [tui]
        std::fs::write(&conf, "# my notes\n[other]\na = 1 # keep\n[tui]\n# mine\nanimations = false\n").unwrap();
        ensure_home_config(&conf);
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(text.contains("# my notes") && text.contains("a = 1 # keep") && text.contains("# mine"), "{text}");
        let t: toml::Table = text.parse().unwrap();
        assert_eq!((t["tui"]["animations"].as_bool(), t["tui"]["status_line"].as_array().is_some()), (Some(false), true));
        // no [tui] at all: appended
        std::fs::write(&conf, "# hello\nx = 1\n").unwrap();
        ensure_home_config(&conf);
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(text.starts_with("# hello") && text.contains("[tui]"), "{text}");
        // a file that does not parse is not touched
        std::fs::write(&conf, "[tui\nbroken = ").unwrap();
        ensure_home_config(&conf);
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), "[tui\nbroken = ");
    }

    #[test]
    fn the_client_gets_the_remote_address_and_an_isolated_home() {
        let c =
            client_command("codex", "127.0.0.1:4242".parse().unwrap(), Path::new("/h"), "tok", Path::new("/w"), &["-m".into(), "x".into()]);
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(args, ["--remote", "ws://127.0.0.1:4242", "--remote-auth-token-env", "MISO_UI_TOKEN", "--cd", "/w", "-m", "x"]);
        let tok = c.get_envs().find(|(k, _)| *k == "MISO_UI_TOKEN").and_then(|(_, v)| v).unwrap();
        assert_eq!(tok, "tok");
        let home = c.get_envs().find(|(k, _)| *k == "CODEX_HOME").and_then(|(_, v)| v).unwrap();
        assert_eq!(home, "/h");
    }
}
