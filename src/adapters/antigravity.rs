//! Antigravity: the `agy` CLI in print mode,
//! `agy --print=<prompt> --output-format stream-json`, resume with
//! `--conversation <id>`. No SDK, no Gemini API, no bridge.

use super::{short, Adapter, Capabilities, Event, Launch};
use serde_json::Value;
use std::process::Command;

pub struct Antigravity;

impl Adapter for Antigravity {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            permission_levels: &["read", "edits", "all"],
            live_approvals: false,
            app_server: false,
            steer: false,
            interrupt: false,
            resume: true,
            choose_session_id: false,
            efforts: true,
            reports_limits_in_stream: false,
            images: false,
            compact: false,
        }
    }

    fn command(&self, l: &Launch) -> Command {
        let mut c = Command::new(l.exe);
        // `--flag=value` keeps a prompt starting with '-' from being read as a flag.
        c.arg(format!("--print={}", l.prompt));
        c.args(["--output-format", "stream-json"]);
        if let Some(m) = &l.profile.model {
            c.arg(format!("--model={m}"));
        }
        if let Some(e) = &l.profile.effort {
            c.arg(format!("--effort={e}"));
        }
        if let Some(id) = l.resume {
            c.arg(format!("--conversation={id}"));
        }
        c.args(&l.profile.extra_args);
        c
    }

    fn prompt_on_stdin(&self) -> bool {
        false
    }

    fn parse_line(&self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
        let mut ev = vec![];
        match v["event"].as_str() {
            Some("init") => {
                if let Some(id) = v["conversation_id"].as_str() {
                    ev.push(Event::Session(id.into()));
                }
                if let Some(m) = v["init"]["model"].as_str() {
                    ev.push(Event::Model(m.into()));
                }
            }
            Some("step_update") => {
                let s = &v["step_update"];
                let state = s["state"].as_str().unwrap_or("");
                match s["step_type"].as_str() {
                    Some("agent_response") => {
                        if let Some(t) = s["text_delta"].as_str() {
                            ev.push(Event::TextDelta(t.into()));
                        }
                    }
                    // a subagent (`invoke_subagent`): launched at once, it works in the background; the
                    // result comes back as a `system_message` step, which is what ends it; that step names
                    // no subagent (see the test), so the oldest running one ends
                    Some("subagent") => {
                        let conv = s["conversation_id"].as_str().unwrap_or("");
                        for (i, a) in s["subagent_info"]["subagents"].as_array().into_iter().flatten().enumerate() {
                            let id = format!("{conv}#{}#{i}", s["step_index"]);
                            match state {
                                "ACTIVE" => ev.push(Event::SubagentStart {
                                    id,
                                    name: a["type_name"].as_str().unwrap_or("agent").into(),
                                    task: short(a["role"].as_str().or(a["initial_prompt"].as_str()).unwrap_or(""), 120),
                                }),
                                "DONE" | "" => {}
                                _ => ev.push(Event::SubagentEnd { id, ok: false }),
                            }
                        }
                    }
                    Some("system_message") if state == "DONE" => {
                        ev.push(Event::SubagentEnd { id: crate::adapters::OLDEST_SUBAGENT.into(), ok: true })
                    }
                    Some("tool") => {
                        let name = s["tool_name"].as_str().unwrap_or("outil");
                        let params = &s["tool_info"]["parameters"];
                        let arg = params.as_object().and_then(|o| o.values().find_map(|v| v.as_str())).unwrap_or("");
                        match state {
                            "ACTIVE" => ev.push(Event::Tool(format!("{name} {}", short(arg, 120)).trim_end().into())),
                            "DONE" => {}
                            other => ev.push(Event::Warning(format!("{name}: state {other}"))),
                        }
                    }
                    _ => {
                        if !matches!(state, "ACTIVE" | "DONE" | "") {
                            ev.push(Event::Warning(format!("step {}: state {state}", s["step_type"].as_str().unwrap_or("?"))));
                        }
                    }
                }
            }
            Some("result") => {
                let r = &v["result"];
                let u = &r["usage"];
                ev.push(Event::Usage {
                    input_tokens: u["input_tokens"].as_u64(),
                    output_tokens: u["output_tokens"].as_u64(),
                    cost_usd: None,
                });
                // actions auto-denied because headless mode cannot ask (e.g. shell commands)
                for d in r["denied_actions"].as_array().into_iter().flatten() {
                    ev.push(Event::Blocked(format!(
                        "permission denied: {} ({})",
                        d["display_name"].as_str().unwrap_or("?"),
                        d["action"].as_str().unwrap_or("?")
                    )));
                }
                let status = r["status"].as_str().unwrap_or("UNKNOWN");
                let ok = status == "SUCCESS";
                ev.push(Event::Result {
                    ok,
                    detail: (!ok).then(|| format!("statut {status}")),
                    final_text: r["response"].as_str().map(String::from),
                });
            }
            _ => {}
        }
        ev
    }

    fn interactive_resume_hint(&self, exe: &str, session: &str) -> String {
        format!("{exe} --conversation {session}")
    }
    fn interactive_args(&self, l: &Launch, _new_session: &str) -> Vec<String> {
        // `--flag=value` keeps a prompt starting with '-' from being read as a flag.
        let mut a = vec![format!("--prompt-interactive={}", l.prompt)];
        if let Some(m) = &l.profile.model {
            a.push(format!("--model={m}"));
        }
        if let Some(e) = &l.profile.effort {
            a.push(format!("--effort={e}"));
        }
        if let Some(id) = l.resume {
            a.push(format!("--conversation={id}"));
        }
        a.extend(l.profile.extra_args.iter().cloned());
        a
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::AgentKind;
    use crate::registry::Profile;

    #[test]
    fn parses_real_stream() {
        let a = Antigravity;
        assert_eq!(
            a.parse_line(r#"{"event":"init","conversation_id":"4496d06a","init":{"model":"m"}}"#),
            vec![Event::Session("4496d06a".into()), Event::Model("m".into())]
        );
        let tool = r#"{"event":"step_update","step_update":{"conversation_id":"d","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/p/hello.txt"}}}}"#;
        assert_eq!(a.parse_line(tool), vec![Event::Tool("write_file /p/hello.txt".into())]);
        let delta = r#"{"event":"step_update","step_update":{"state":"ACTIVE","step_type":"agent_response","text_delta":"OK"}}"#;
        assert_eq!(a.parse_line(delta), vec![Event::TextDelta("OK".into())]);
        let res = a.parse_line(r#"{"event":"result","result":{"conversation_id":"d","status":"SUCCESS","response":"OK\n","usage":{"input_tokens":9738,"output_tokens":1}}}"#);
        assert_eq!(res[0], Event::Usage { input_tokens: Some(9738), output_tokens: Some(1), cost_usd: None });
        assert_eq!(res[1], Event::Result { ok: true, detail: None, final_text: Some("OK\n".into()) });
        let denied = a.parse_line(r#"{"event":"result","result":{"status":"SUCCESS","response":"","usage":{},"denied_actions":[{"action":"command","display_name":"Bash"}]}}"#);
        assert_eq!(denied[1], Event::Blocked("permission denied: Bash (command)".into()));
    }

    #[test]
    fn invoke_subagent_starts_a_subagent_and_the_returned_result_ends_it() {
        let a = Antigravity;
        let active = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"ACTIVE","step_type":"subagent","tool_name":"invoke_subagent","subagent_info":{"subagents":[{"type_name":"research","role":"Workspace File Lister","initial_prompt":"List all files"}]}}}"#;
        assert_eq!(
            a.parse_line(active),
            vec![Event::SubagentStart { id: "c#2#0".into(), name: "research".into(), task: "Workspace File Lister".into() }]
        );
        // the launch is acknowledged at once: not an end
        let done = r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":2,"state":"DONE","step_type":"subagent","tool_name":"invoke_subagent","subagent_info":{"subagents":[{"type_name":"research","conversation_id":"sub"}]}}}"#;
        assert!(a.parse_line(done).is_empty());
        let back =
            r#"{"event":"step_update","step_update":{"conversation_id":"c","step_index":4,"state":"DONE","step_type":"system_message"}}"#;
        assert_eq!(a.parse_line(back), vec![Event::SubagentEnd { id: "<oldest>".into(), ok: true }]);
    }

    #[test]
    fn the_recorded_handback_step_names_nobody_so_the_oldest_subagent_ends() {
        // In the recorded stream the `system_message` step that hands a subagent's result back has
        // only the conversation, the step index, the state and a duration: nothing says which
        // subagent it is (the child's own conversation id shows up on the launch step only). If
        // agy ever adds a field here, this test tells: match on it, keep oldest-first as fallback.
        let text = include_str!("../../tests/fixtures/antigravity/subagent.jsonl");
        let step: serde_json::Value = text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["step_update"]["step_type"] == "system_message")
            .unwrap();
        let mut keys: Vec<&str> = step["step_update"].as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort();
        assert_eq!(keys, ["conversation_id", "duration_seconds", "state", "step_index", "step_type"]);
    }

    #[test]
    fn prompt_with_leading_dash_stays_a_value() {
        let p = Profile {
            id: "a".into(),
            agent: AgentKind::Antigravity,
            acp: None,
            mode: None,
            model: None,
            effort: None,
            enabled: true,
            strengths: vec![],
            notes: None,
            cost_tier: None,
            class: crate::fusion::Class::Balanced,
            class_defaulted: false,
            roles: vec![],
            extra_args: vec![],
        };
        let c = Antigravity.command(&Launch { exe: "agy", profile: &p, prompt: "--help me", images: &[], resume: Some("c1") });
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(args, ["--print=--help me", "--output-format", "stream-json", "--conversation=c1"]);
    }
}
