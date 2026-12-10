//! Live approvals for Claude Code in the unified conversation.
//!
//! Headless Claude (`claude -p`) cannot ask its own questions; it hands every permission prompt
//! to an MCP tool given with `--permission-prompt-tool` (verified with Claude Code 2.1.326: only
//! the actions that would prompt reach the tool; Claude waits for the answer; `allow` runs the
//! action, `deny` returns the message to the model). `miso __approve <socket>` is that MCP server
//! (stdio JSON-RPC): it forwards each request to the running `miso` over a Unix socket, and `miso`
//! shows an approval panel (yes / yes for this kind of command / no).

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{channel, Sender};

/// Server and tool names: Claude calls `mcp__sr_router__approve`.
pub const SERVER: &str = "sr_router";
pub const TOOL: &str = "mcp__sr_router__approve";

/// Who asks: the answer's format differs.
#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Asker {
    /// Claude's permission-prompt tool: `{behavior: allow|deny, …}`
    Claude,
    /// codex app-server and ACP agents: `{decision: accept|decline|cancel}`
    Codex,
}

/// One permission request waiting for the user.
pub struct Request {
    pub tool: String,
    pub input: Value,
    pub reply: Sender<Value>,
    pub asker: Asker,
}

impl Request {
    pub fn allow(&self) {
        let _ = self.reply.send(match self.asker {
            Asker::Claude => json!({"behavior": "allow", "updatedInput": self.input}),
            Asker::Codex => json!({"decision": "accept"}),
        });
    }
    /// `interrupt`: stop the turn so that the user can say what to do instead.
    pub fn deny(&self, message: &str, interrupt: bool) {
        let _ = self.reply.send(match self.asker {
            Asker::Claude => json!({"behavior": "deny", "message": message, "interrupt": interrupt}),
            Asker::Codex => json!({"decision": if interrupt { "cancel" } else { "decline" }}),
        });
    }
}

/// `--mcp-config` and `--permission-prompt-tool` arguments for a Claude launch.
pub fn claude_args(socket: &Path) -> Vec<String> {
    let exe = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "miso".into());
    let cfg = json!({"mcpServers": {SERVER: {"command": exe, "args": ["__approve", socket.display().to_string()]}}});
    vec!["--mcp-config".into(), cfg.to_string(), "--permission-prompt-tool".into(), TOOL.into()]
}

/// Socket of this `miso` process: in `$XDG_RUNTIME_DIR` (short path: a Unix socket path is
/// limited to 108 bytes), else in the temporary directory.
pub fn socket_path() -> PathBuf {
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir()).unwrap_or_else(|| {
        // SAFETY: getuid has no preconditions
        std::env::temp_dir().join(format!("miso-{}", unsafe { libc::getuid() }))
    });
    base.join("miso").join(format!("approve-{}.sock", std::process::id()))
}

/// Listen for requests; each one reaches the chat through `to_chat`. Returns the socket path.
pub fn listen(to_chat: impl Fn(Request) + Send + Sync + 'static) -> Option<PathBuf> {
    let path = socket_path();
    let dir = path.parent()?;
    std::fs::create_dir_all(dir).ok()?;
    // private: only this user may answer the requests
    let _ = std::fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700));
    let _ = std::fs::remove_file(&path);
    // sockets left by runs that were killed (SIGKILL skips the cleanup)
    if let Ok(rd) = std::fs::read_dir(dir) {
        for e in rd.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            let pid = name.strip_prefix("approve-").and_then(|r| r.strip_suffix(".sock")).and_then(|p| p.parse::<i32>().ok());
            // SAFETY: kill with signal 0 only checks that the process exists
            if pid.is_some_and(|p| unsafe { libc::kill(p, 0) } != 0 && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH))
            {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let listener = UnixListener::bind(&path).ok()?;
    let to_chat = std::sync::Arc::new(to_chat);
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let to_chat = to_chat.clone();
            std::thread::spawn(move || serve(conn, &*to_chat));
        }
    });
    Some(path)
}

fn serve(conn: UnixStream, to_chat: &dyn Fn(Request)) {
    let Ok(mut w) = conn.try_clone() else { return };
    let mut line = String::new();
    if BufReader::new(conn).read_line(&mut line).is_err() {
        return;
    }
    let Ok(v) = serde_json::from_str::<Value>(&line) else { return };
    let (tx, rx) = channel();
    to_chat(Request {
        tool: v["tool_name"].as_str().unwrap_or("?").to_string(),
        input: v["input"].clone(),
        reply: tx,
        asker: Asker::Claude,
    });
    let answer = rx.recv().unwrap_or_else(|_| json!({"behavior": "deny", "message": "miso closed the request"}));
    let _ = writeln!(w, "{answer}");
}

/// The MCP server run by Claude (`miso __approve <socket>`).
pub fn mcp_server(socket: &Path) -> Result<(), String> {
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        let Ok(m) = serde_json::from_str::<Value>(&line) else { continue };
        let Some(id) = m.get("id").cloned() else { continue };
        let result = match m["method"].as_str() {
            Some("initialize") => json!({
                "protocolVersion": m["params"]["protocolVersion"].as_str().unwrap_or("2024-11-05"),
                "capabilities": {"tools": {}},
                "serverInfo": {"name": SERVER, "version": env!("CARGO_PKG_VERSION")}
            }),
            Some("tools/list") => json!({"tools": [{
                "name": "approve",
                "description": "Asks the user, in miso, whether a tool call may run.",
                "inputSchema": {"type": "object", "properties": {
                    "tool_name": {"type": "string"}, "input": {"type": "object"}, "tool_use_id": {"type": "string"}
                }, "required": ["tool_name", "input"]}
            }]}),
            Some("tools/call") => {
                let answer = ask(socket, &m["params"]["arguments"]).unwrap_or_else(
                    |e| json!({"behavior": "deny", "message": format!("miso could not ask the user ({e}); the action was not run")}),
                );
                json!({"content": [{"type": "text", "text": answer.to_string()}]})
            }
            _ => json!({}),
        };
        writeln!(out, "{}", json!({"jsonrpc": "2.0", "id": id, "result": result})).map_err(|e| e.to_string())?;
        out.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

fn ask(socket: &Path, args: &Value) -> Result<Value, String> {
    let mut s = UnixStream::connect(socket).map_err(|e| e.to_string())?;
    writeln!(s, "{args}").map_err(|e| e.to_string())?;
    let mut line = String::new();
    BufReader::new(s).read_line(&mut line).map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|e| e.to_string())
}

/// What "don't ask again" covers: a Bash command's program (`go`, `cargo`…), else the tool.
pub fn rule_for(tool: &str, input: &Value) -> (String, Option<String>) {
    if tool == "Bash" {
        let cmd = input["command"].as_str().unwrap_or("");
        let first = segments(cmd).into_iter().next().unwrap_or_default();
        return (tool.into(), Some(first));
    }
    (tool.into(), None)
}

/// A request is covered when every command of a Bash line starts with an allowed program.
pub fn covered(rules: &[(String, Option<String>)], tool: &str, input: &Value) -> bool {
    if tool == "Bash" {
        let cmd = input["command"].as_str().unwrap_or("");
        let progs = segments(cmd);
        return !progs.is_empty() && progs.iter().all(|p| rules.iter().any(|(t, r)| t == "Bash" && r.as_deref() == Some(p.as_str())));
    }
    rules.iter().any(|(t, r)| t == tool && r.is_none())
}

/// Programs of a shell line: `cd x && go test ./... | head` → [cd, go, head].
fn segments(cmd: &str) -> Vec<String> {
    cmd.split(['&', '|', ';', '\n']).filter_map(|seg| seg.split_whitespace().find(|w| !w.contains('=')).map(String::from)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_cover_every_program_of_a_line() {
        let go = json!({"command": "go version"});
        let (t, r) = rule_for("Bash", &go);
        assert_eq!((t.as_str(), r.as_deref()), ("Bash", Some("go")));
        let rules = vec![(t, r)];
        assert!(covered(&rules, "Bash", &json!({"command": "go test ./..."})));
        assert!(!covered(&rules, "Bash", &json!({"command": "go test && rm -rf x"})));
        assert!(!covered(&rules, "WebFetch", &json!({})));
        let rules = vec![("WebFetch".to_string(), None)];
        assert!(covered(&rules, "WebFetch", &json!({"url": "x"})));
        assert_eq!(segments("A=1 cargo t | head -3; ls"), ["cargo", "head", "ls"]);
    }

    #[test]
    fn mcp_round_trip_through_the_socket() {
        let dir = std::env::temp_dir().join(format!("sr-approve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("s.sock");
        let listener = UnixListener::bind(&path).unwrap();
        std::thread::spawn(move || {
            let conn = listener.incoming().next().unwrap().unwrap();
            serve(conn, &|r: Request| {
                assert_eq!(r.tool, "Bash");
                r.allow();
            });
        });
        let a = ask(&path, &json!({"tool_name": "Bash", "input": {"command": "go version"}})).unwrap();
        assert_eq!(a["behavior"], "allow");
        assert_eq!(a["updatedInput"]["command"], "go version");
        let _ = std::fs::remove_dir_all(&dir);
    }
}
