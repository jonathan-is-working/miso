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

/// The command line of the client: `codex --remote ws://addr <extra...>`.
pub fn client_command(bin: &str, addr: std::net::SocketAddr, home: &Path, extra: &[String]) -> Command {
    let mut c = Command::new(bin);
    c.arg("--remote").arg(format!("ws://{addr}")).args(extra).env("CODEX_HOME", home);
    c
}

pub fn run(cfg: Config, cwd: PathBuf, extra: &[String]) -> Result<ExitCode, String> {
    let home = codex_home();
    std::fs::create_dir_all(&home).map_err(|e| format!("cannot create {}: {e}", home.display()))?;
    // shown settings of the isolated home, written once: the tool calls stay visible after a turn
    let conf = home.join("config.toml");
    if !conf.exists() {
        let _ = std::fs::write(&conf, "# written by `miso ui`; yours to edit\n[tui]\ncollapse_turn_details = false\n");
    }
    let server = Server::start(cfg, "ws://127.0.0.1:0", cwd.clone(), crate::sessions::default_dir().join("serve"))?;
    let mut cmd = client_command(&codex_bin(), server.addr, &home, extra);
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
    fn the_client_gets_the_remote_address_and_an_isolated_home() {
        let c = client_command("codex", "127.0.0.1:4242".parse().unwrap(), Path::new("/h"), &["-m".into(), "x".into()]);
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(args, ["--remote", "ws://127.0.0.1:4242", "-m", "x"]);
        let home = c.get_envs().find(|(k, _)| *k == "CODEX_HOME").and_then(|(_, v)| v).unwrap();
        assert_eq!(home, "/h");
    }
}
