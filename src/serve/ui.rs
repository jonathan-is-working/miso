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

/// The codex executable the TUI runs.
pub fn codex_bin() -> String {
    std::env::var("MISO_CODEX_BIN").unwrap_or_else(|_| "codex".into())
}

/// The variable that carries the run's token to the client.
const TOKEN_ENV: &str = "MISO_UI_TOKEN";

/// The command line of the client: `codex --remote ws://addr <extra...>`.
pub fn client_command(bin: &str, addr: std::net::SocketAddr, home: &Path, token: &str, extra: &[String]) -> Command {
    let mut c = Command::new(bin);
    c.arg("--remote")
        .arg(format!("ws://{addr}"))
        .args(["--remote-auth-token-env", TOKEN_ENV])
        .args(extra)
        .env("CODEX_HOME", home)
        .env(TOKEN_ENV, token);
    c
}

/// The status line of the isolated home: the model, the folder and the thread name, then the
/// 5 h and weekly usage and the context the client shows from Miso's quota readings.
pub const STATUS_LINE: [&str; 6] =
    ["model-with-reasoning", "current-dir", "thread-name", "five-hour-limit", "weekly-limit", "context-used"];

/// Writes the settings of the isolated home that the TUI reads itself (`collapse_turn_details`,
/// `status_line`), keeping whatever the user already set there.
pub fn ensure_home_config(conf: &Path) {
    let text = std::fs::read_to_string(conf).unwrap_or_default();
    let mut doc: toml::Table = text.parse().unwrap_or_default();
    let tui = doc.entry("tui").or_insert_with(|| toml::Value::Table(Default::default()));
    let Some(tui) = tui.as_table_mut() else { return };
    let before = tui.clone();
    tui.entry("collapse_turn_details").or_insert(toml::Value::Boolean(false));
    tui.entry("status_line")
        .or_insert_with(|| toml::Value::Array(STATUS_LINE.iter().map(|i| toml::Value::String(i.to_string())).collect()));
    if *tui != before || !conf.exists() {
        let _ = std::fs::write(conf, format!("# written by `miso ui`; yours to edit\n{doc}"));
    }
}

pub fn run(cfg: Config, cwd: PathBuf, extra: &[String]) -> Result<ExitCode, String> {
    let home = codex_home();
    std::fs::create_dir_all(&home).map_err(|e| format!("cannot create {}: {e}", home.display()))?;
    // shown settings of the isolated home, written once: the tool calls stay visible after a turn
    ensure_home_config(&home.join("config.toml"));
    let token = super::new_token();
    let server = Server::start(cfg, "ws://127.0.0.1:0", cwd.clone(), crate::sessions::default_dir().join("serve"), token.clone())?;
    let mut cmd = client_command(&codex_bin(), server.addr, &home, &token, extra);
    cmd.current_dir(&cwd);
    let status = cmd.status().map_err(|e| format!("cannot start `{}`: {e} (set MISO_CODEX_BIN)", codex_bin()));
    server.stop();
    let status = status?;
    Ok(ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8))
}

#[cfg(test)]
mod tests {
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
        // the user's own line stays
        std::fs::write(&conf, "[tui]\nstatus_line = [\"current-dir\"]\ncollapse_turn_details = true\n").unwrap();
        ensure_home_config(&conf);
        let t: toml::Table = std::fs::read_to_string(&conf).unwrap().parse().unwrap();
        assert_eq!((t["tui"]["status_line"].as_array().unwrap().len(), t["tui"]["collapse_turn_details"].as_bool()), (1, Some(true)));
    }

    #[test]
    fn the_client_gets_the_remote_address_and_an_isolated_home() {
        let c = client_command("codex", "127.0.0.1:4242".parse().unwrap(), Path::new("/h"), "tok", &["-m".into(), "x".into()]);
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(args, ["--remote", "ws://127.0.0.1:4242", "--remote-auth-token-env", "MISO_UI_TOKEN", "-m", "x"]);
        let tok = c.get_envs().find(|(k, _)| *k == "MISO_UI_TOKEN").and_then(|(_, v)| v).unwrap();
        assert_eq!(tok, "tok");
        let home = c.get_envs().find(|(k, _)| *k == "CODEX_HOME").and_then(|(_, v)| v).unwrap();
        assert_eq!(home, "/h");
    }
}
