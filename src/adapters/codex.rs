//! Codex: `codex exec --json ... -` (prompt on stdin), resume with
//! `codex exec resume --json ... <thread_id> -`. Effort is passed as
//! `-c model_reasoning_effort="<effort>"`. Sandbox/approvals stay those of the
//! user's Codex config. No App Server, no SDK.

use super::{short, Adapter, Capabilities, Event, Launch};
use serde_json::Value;
use std::process::Command;

pub struct Codex;

impl Adapter for Codex {
    fn capabilities(&self) -> Capabilities {
        // live approvals, steer and interrupt go through `codex app-server` (chat/codex_app.rs)
        Capabilities {
            permission_levels: &["read", "edits", "all"],
            live_approvals: true,
            app_server: true,
            steer: true,
            interrupt: true,
            resume: true,
            choose_session_id: false,
            efforts: true,
            reports_limits_in_stream: false,
            images: true,
            compact: true,
        }
    }

    fn command(&self, l: &Launch) -> Command {
        let mut c = Command::new(l.exe);
        c.arg("exec");
        if l.resume.is_some() {
            c.arg("resume");
        }
        // images before the flags that follow: `-i` takes several values, and the last one must not
        // swallow the prompt (`-` is read from stdin)
        for i in l.images {
            c.arg("-i").arg(&i.path);
        }
        // Miso picks the folder (and refuses `/`): codex's own "trusted git repository" gate would
        // only stop a turn in a plain folder the user opened on purpose
        c.args(["--json", "--skip-git-repo-check"]);
        if let Some(m) = &l.profile.model {
            c.args(["-m", m]);
        }
        if let Some(e) = &l.profile.effort {
            // effort validated as [A-Za-z0-9_-]+ by the registry: safe TOML string
            c.args(["-c", &format!("model_reasoning_effort=\"{e}\"")]);
        }
        // what only the app-server takes never reaches `codex exec` (this is also its fallback)
        c.args(l.profile.extra_args.iter().filter(|a| ![super::codex_app::APP_FLAG, super::codex_app::ASK_FLAG].contains(&a.as_str())));
        if let Some(id) = l.resume {
            c.arg(id);
        }
        c.arg("-");
        c
    }

    fn prompt_on_stdin(&self) -> bool {
        true
    }

    fn parse_line(&self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
        // the lines of a turn run through `codex app-server`
        if v.get("method").is_some() || v.get("sr").is_some() {
            return super::codex_app::parse(&v);
        }
        let mut ev = vec![];
        match v["type"].as_str() {
            Some("thread.started") => {
                if let Some(id) = v["thread_id"].as_str() {
                    ev.push(Event::Session(id.into()));
                }
            }
            Some("item.started") => {
                let it = &v["item"];
                match it["type"].as_str() {
                    Some("command_execution") => ev.push(Event::ToolCall {
                        id: it["id"].as_str().unwrap_or("").into(),
                        title: format!("Shell {}", short(&unwrap_shell(it["command"].as_str().unwrap_or("")), 140)),
                        input: Value::Null,
                    }),
                    Some("mcp_tool_call") => {
                        ev.push(Event::Tool(format!("MCP {}.{}", it["server"].as_str().unwrap_or("?"), it["tool"].as_str().unwrap_or("?"))))
                    }
                    Some("web_search") => ev.push(Event::Tool(format!("web search: {}", short(it["query"].as_str().unwrap_or(""), 100)))),
                    _ => {}
                }
            }
            Some("item.completed") => {
                let it = &v["item"];
                match it["type"].as_str() {
                    Some("agent_message") => {
                        if let Some(t) = it["text"].as_str() {
                            ev.push(Event::Text(t.into()));
                        }
                    }
                    Some("command_execution") => {
                        let code = it["exit_code"].as_i64();
                        let ok = it["status"] == "completed" && code.is_none_or(|c| c == 0);
                        let mut output = it["aggregated_output"].as_str().unwrap_or("").to_string();
                        if !ok && output.trim().is_empty() {
                            output = format!("exit code {}", code.map(|c| c.to_string()).unwrap_or("?".into()));
                        }
                        ev.push(Event::ToolResult { id: it["id"].as_str().unwrap_or("").into(), ok, output });
                    }
                    // a patch that failed (or was declined) wrote nothing: it names no file
                    Some("file_change") if it["status"].as_str().is_some_and(|s| !matches!(s, "completed" | "applied")) => {}
                    Some("file_change") => {
                        let files: Vec<String> = it["changes"]
                            .as_array()
                            .into_iter()
                            .flatten()
                            .map(|c| format!("{} ({})", c["path"].as_str().unwrap_or("?"), c["kind"].as_str().unwrap_or("?")))
                            .collect();
                        // one event per file: a long list would be cut, and its last paths lost
                        ev.extend(files.iter().map(|f| Event::Tool(format!("files: {}", short(f, 400)))));
                    }
                    // `codex exec --json` reports an image the agent looked at (and every other tool
                    // without a richer item) as `{"type":"tool_call","tool":"view_image"}`: the
                    // exec event types (exec/src/exec_events.rs) carry no path, so there is
                    // nothing to preview. `exec` is the shell, reported by its command item.
                    Some("tool_call") => {
                        if let Some(tool) = it["tool"].as_str().filter(|t| *t != "exec") {
                            ev.push(Event::Tool(tool.into()));
                        }
                    }
                    Some("collab_tool_call") => collab(it, &mut ev),
                    Some("error") => ev.push(Event::Warning(short(it["message"].as_str().unwrap_or("error"), 200))),
                    _ => {}
                }
            }
            Some("turn.completed") => {
                let u = &v["usage"];
                ev.push(Event::Usage {
                    input_tokens: u["input_tokens"].as_u64(),
                    output_tokens: u["output_tokens"].as_u64(),
                    cost_usd: None,
                });
                if let Some(n) = u["cached_input_tokens"].as_u64() {
                    ev.push(Event::CachedInput(n));
                }
                ev.push(Event::Result { ok: true, detail: None, final_text: None });
            }
            Some("turn.failed") => ev.push(Event::Result {
                ok: false,
                detail: Some(short(v["error"]["message"].as_str().unwrap_or("turn.failed"), 200)),
                final_text: None,
            }),
            Some("error") => ev.push(Event::Warning(short(v["message"].as_str().unwrap_or("error"), 200))),
            _ => {}
        }
        ev
    }

    fn interactive_resume_hint(&self, exe: &str, session: &str) -> String {
        format!("{exe} resume {session}")
    }
    fn interactive_args(&self, l: &Launch, _new_session: &str) -> Vec<String> {
        let mut a: Vec<String> = vec![];
        if l.resume.is_some() {
            a.push("resume".into());
        }
        if let Some(m) = &l.profile.model {
            a.extend(["-m".into(), m.clone()]);
        }
        if let Some(e) = &l.profile.effort {
            a.extend(["-c".into(), format!("model_reasoning_effort=\"{e}\"")]);
        }
        a.extend(
            l.profile
                .extra_args
                .iter()
                .filter(|a| ![super::codex_app::APP_FLAG, super::codex_app::ASK_FLAG].contains(&a.as_str()))
                .cloned(),
        );
        a.push("--".into());
        if let Some(id) = l.resume {
            a.push(id.to_string());
        }
        a.push(l.prompt.to_string());
        a
    }
}

/// `/bin/zsh -lc "cmd"` → `cmd`: codex wraps every command in the user's shell.
pub fn unwrap_shell(cmd: &str) -> String {
    for sh in ["/bin/zsh -lc ", "/bin/bash -lc ", "/usr/bin/zsh -lc ", "/usr/bin/bash -lc ", "bash -lc ", "zsh -lc ", "sh -c "] {
        if let Some(rest) = cmd.strip_prefix(sh) {
            let r = rest.trim();
            for q in ['"', '\''] {
                if r.len() >= 2 && r.starts_with(q) && r.ends_with(q) {
                    return r[1..r.len() - 1].replace("\\\"", "\"");
                }
            }
            return r.to_string();
        }
    }
    cmd.to_string()
}

/// A collab tool call: `spawn_agent` starts one agent per receiver thread, and any call that
/// reports an agent in a final state (wait, close_agent...) ends it.
fn collab(it: &Value, ev: &mut Vec<Event>) {
    if it["tool"] == "spawn_agent" {
        for r in it["receiver_thread_ids"].as_array().into_iter().flatten().filter_map(|r| r.as_str()) {
            ev.push(Event::SubagentStart {
                id: r.into(),
                name: it["agents_states"][r]["name"].as_str().unwrap_or("agent").into(),
                task: short(it["prompt"].as_str().unwrap_or(""), 120),
            });
        }
    }
    for (r, st) in it["agents_states"].as_object().into_iter().flatten() {
        match st["status"].as_str() {
            Some("completed") => ev.push(Event::SubagentEnd { id: r.clone(), ok: true }),
            Some("errored" | "interrupted" | "shutdown" | "not_found") => ev.push(Event::SubagentEnd { id: r.clone(), ok: false }),
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::AgentKind;
    use crate::registry::Profile;

    #[test]
    fn a_failed_or_declined_patch_names_no_file() {
        let a = Codex;
        let item = |status: &str| {
            format!(
                r#"{{"type":"item.completed","item":{{"id":"i","type":"file_change","status":"{status}","changes":[{{"path":"a.txt","kind":"update"}}]}}}}"#
            )
        };
        assert_eq!(a.parse_line(&item("completed")), vec![Event::Tool("files: a.txt (update)".into())]);
        assert!(a.parse_line(&item("failed")).is_empty());
        assert!(a.parse_line(&item("declined")).is_empty());
        // no status in the item: as before
        let bare = r#"{"type":"item.completed","item":{"id":"i","type":"file_change","changes":[{"path":"a.txt","kind":"add"}]}}"#;
        assert_eq!(a.parse_line(bare), vec![Event::Tool("files: a.txt (add)".into())]);
        // the real shape of a viewed image (exec_events.rs `ThreadItemDetails::ToolCall`): no path
        let img = r#"{"type":"item.completed","item":{"id":"item_4","type":"tool_call","tool":"view_image"}}"#;
        assert_eq!(a.parse_line(img), vec![Event::Tool("view_image".into())]);
        let shell = r#"{"type":"item.completed","item":{"id":"item_0","type":"tool_call","tool":"exec"}}"#;
        assert!(a.parse_line(shell).is_empty(), "the shell has its own command item");
    }

    #[test]
    fn parses_real_stream() {
        let a = Codex;
        assert_eq!(a.parse_line(r#"{"type":"thread.started","thread_id":"01a1e44d"}"#), vec![Event::Session("01a1e44d".into())]);
        let started = r#"{"type":"item.started","item":{"id":"item_0","type":"command_execution","command":"/bin/zsh -lc \"printf 'hi' > hello.txt\"","aggregated_output":"","exit_code":null,"status":"in_progress"}}"#;
        assert_eq!(
            a.parse_line(started),
            vec![Event::ToolCall { id: "item_0".into(), title: "Shell printf 'hi' > hello.txt".into(), input: Value::Null }]
        );
        let ok = r#"{"type":"item.completed","item":{"id":"item_0","type":"command_execution","command":"x","aggregated_output":"hi\n","exit_code":0,"status":"completed"}}"#;
        assert_eq!(a.parse_line(ok), vec![Event::ToolResult { id: "item_0".into(), ok: true, output: "hi\n".into() }]);
        let bad = r#"{"type":"item.completed","item":{"id":"item_2","type":"command_execution","command":"cargo test","aggregated_output":"a\nerror: boom\n","exit_code":101,"status":"failed"}}"#;
        assert!(matches!(&a.parse_line(bad)[0], Event::ToolResult { ok: false, output, .. } if output.contains("boom")));
        assert_eq!(
            a.parse_line(r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"DONE"}}"#),
            vec![Event::Text("DONE".into())]
        );
        let done =
            a.parse_line(r#"{"type":"turn.completed","usage":{"input_tokens":36492,"cached_input_tokens":18048,"output_tokens":90}}"#);
        assert_eq!(done[0], Event::Usage { input_tokens: Some(36492), output_tokens: Some(90), cost_usd: None });
        let failed = a.parse_line(r#"{"type":"turn.failed","error":{"message":"quota"}}"#);
        assert_eq!(failed[0], Event::Result { ok: false, detail: Some("quota".into()), final_text: None });
    }

    #[test]
    fn resume_argv() {
        let p = Profile {
            id: "x".into(),
            agent: AgentKind::Codex,
            acp: None,
            mode: None,
            model: Some("m1".into()),
            effort: Some("high".into()),
            enabled: true,
            strengths: vec![],
            notes: None,
            cost_tier: None,
            class: crate::fusion::Class::Balanced,
            class_defaulted: false,
            roles: vec![],
            extra_args: vec![],
        };
        let c = Codex.command(&Launch { exe: "codex", profile: &p, prompt: "p", images: &[], resume: Some("tid") });
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(
            args,
            ["exec", "resume", "--json", "--skip-git-repo-check", "-m", "m1", "-c", "model_reasoning_effort=\"high\"", "tid", "-"]
        );
    }

    #[test]
    fn spawn_agent_starts_a_subagent_and_a_final_state_ends_it() {
        let a = Codex;
        let spawn = r#"{"type":"item.completed","item":{"id":"item_1","type":"collab_tool_call","tool":"spawn_agent","sender_thread_id":"main","receiver_thread_ids":["sub-1"],"prompt":"List the files here","agents_states":{"sub-1":{"status":"running","message":null}},"status":"completed"}}"#;
        assert_eq!(
            a.parse_line(spawn),
            vec![Event::SubagentStart { id: "sub-1".into(), name: "agent".into(), task: "List the files here".into() }]
        );
        let wait = r#"{"type":"item.completed","item":{"id":"item_2","type":"collab_tool_call","tool":"wait","sender_thread_id":"main","receiver_thread_ids":["sub-1"],"prompt":null,"agents_states":{"sub-1":{"status":"completed","message":"3 files"}},"status":"completed"}}"#;
        assert_eq!(a.parse_line(wait), vec![Event::SubagentEnd { id: "sub-1".into(), ok: true }]);
        let failed = r#"{"type":"item.completed","item":{"id":"item_3","type":"collab_tool_call","tool":"wait","sender_thread_id":"main","receiver_thread_ids":["sub-2"],"agents_states":{"sub-2":{"status":"errored","message":"x"}},"status":"failed"}}"#;
        assert_eq!(a.parse_line(failed), vec![Event::SubagentEnd { id: "sub-2".into(), ok: false }]);
    }
}
