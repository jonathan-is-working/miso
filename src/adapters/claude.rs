//! Claude Code: `claude -p --output-format stream-json --verbose`, prompt on stdin,
//! resume with `--resume <session_id>`. Permission mode is left to the user's
//! Claude settings; denials are reported (system/permission_denied, result.permission_denials).

use super::{short, Adapter, Answer, Approval, Asked, Capabilities, Event, Launch, LimitWindow};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Command;

pub struct Claude;

impl Adapter for Claude {
    fn capabilities(&self) -> Capabilities {
        Capabilities {
            permission_levels: &["read", "edits", "auto", "all"],
            live_approvals: true,
            app_server: false,
            steer: true,
            interrupt: false,
            resume: true,
            choose_session_id: true,
            efforts: true,
            reports_limits_in_stream: true,
            images: true,
            compact: true,
        }
    }

    fn command(&self, l: &Launch) -> Command {
        let mut c = Command::new(l.exe);
        c.args(["-p", "--output-format", "stream-json", "--verbose"]);
        if let Some(m) = &l.profile.model {
            c.args(["--model", m]);
        }
        if let Some(e) = &l.profile.effort {
            c.args(["--effort", e]);
        }
        if let Some(id) = l.resume {
            c.args(["--resume", id]);
        }
        if self.live_input(l) || !l.images.is_empty() {
            // realtime input: each stdin line is a user message, echoed back once the turn took it in
            // (images only go through this format)
            c.args(["--input-format", "stream-json"]);
        }
        c.args(&l.profile.extra_args);
        c
    }

    fn live_input(&self, l: &Launch) -> bool {
        l.profile.extra_args.iter().any(|a| a == super::CLAUDE_LIVE_FLAG)
    }

    fn stdin_text(&self, l: &Launch) -> String {
        if l.images.is_empty() {
            l.prompt.to_string()
        } else {
            // one message, nothing to match its echo with: no id of its own
            let line = self.input_line_with_images(l.prompt, "", l.images);
            format!("{}\n", line.replacen(r#","uuid":"""#, "", 1))
        }
    }

    fn input_line(&self, text: &str, id: &str) -> String {
        // the `uuid` comes back unchanged on the echo, whatever claude made of the text (a custom command)
        serde_json::json!({"type": "user", "uuid": id, "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
            .to_string()
    }

    fn input_line_with_images(&self, text: &str, id: &str, images: &[super::image::Image]) -> String {
        // native content blocks: the images first, then the words about them
        let mut content: Vec<serde_json::Value> = images.iter().map(|i| i.claude_block()).collect();
        if !text.trim().is_empty() || images.is_empty() {
            content.push(serde_json::json!({"type": "text", "text": text}));
        }
        serde_json::json!({"type": "user", "uuid": id, "message": {"role": "user", "content": content}}).to_string()
    }

    fn prompt_on_stdin(&self) -> bool {
        true
    }

    fn parse_line(&self, line: &str) -> Vec<Event> {
        let Ok(v) = serde_json::from_str::<Value>(line) else { return vec![] };
        let mut ev = vec![];
        match v["type"].as_str() {
            // `--permission-prompt-tool stdio`: claude waits for a `control_response` on its stdin
            Some("control_request") if v["request_id"].is_string() => {
                let r = &v["request"];
                let ask = match (r["subtype"].as_str(), r["tool_name"].as_str()) {
                    (Some("can_use_tool"), Some(name)) if r["input"].is_object() => Asked::Tool {
                        name: name.to_string(),
                        input: r["input"].clone(),
                        note: r["decision_reason"].as_str().map(String::from),
                    },
                    _ => Asked::Unsupported,
                };
                ev.push(Event::Approval(Box::new(Approval {
                    id: v["request_id"].clone(),
                    call: r["tool_use_id"].as_str().or(v["request_id"].as_str()).unwrap_or("").into(),
                    ask,
                    request: String::new(),
                })));
            }
            Some("control_cancel_request") => ev.push(Event::ApprovalCancelled { id: v["request_id"].clone() }),
            Some("system") => match v["subtype"].as_str() {
                Some("init") => {
                    if let Some(id) = v["session_id"].as_str() {
                        ev.push(Event::Session(id.into()));
                    }
                    if let Some(m) = v["model"].as_str() {
                        ev.push(Event::Model(m.into()));
                    }
                }
                // the lifecycle of a subagent (recorded from `claude -p --output-format stream-json`):
                // the Agent call returns at once for a background one, these events tell the rest
                Some("task_started") if v["subagent_type"].is_string() => ev.push(Event::SubagentStart {
                    id: v["tool_use_id"].as_str().unwrap_or("").into(),
                    name: v["subagent_type"].as_str().unwrap_or("agent").into(),
                    task: short(v["description"].as_str().unwrap_or(""), 120),
                }),
                Some("task_progress") if v["subagent_type"].is_string() => ev.push(Event::SubagentProgress {
                    id: v["tool_use_id"].as_str().unwrap_or("").into(),
                    activity: v["description"].as_str().map(|d| short(d, 120)),
                    tokens_add: 0,
                    tokens: v["usage"]["total_tokens"].as_u64(),
                }),
                Some("task_notification") if v["tool_use_id"].is_string() => {
                    ev.push(Event::SubagentEnd { id: v["tool_use_id"].as_str().unwrap_or("").into(), ok: v["status"] == "completed" })
                }
                Some("permission_denied") => ev.push(Event::Blocked(format!(
                    "permission denied for {}: {}",
                    v["tool_name"].as_str().unwrap_or("?"),
                    short(v["message"].as_str().unwrap_or(""), 200)
                ))),
                _ => {}
            },
            // a subagent's own messages: they feed its row, never the conversation
            Some("assistant") if v["parent_tool_use_id"].is_string() => {
                let u = &v["message"]["usage"];
                // (task_progress carries the exact total; this is for a stream that has none)
                let add = ["input_tokens", "cache_creation_input_tokens", "output_tokens"].iter().filter_map(|k| u[*k].as_u64()).sum();
                let activity =
                    v["message"]["content"].as_array().into_iter().flatten().rev().find(|b| b["type"] == "tool_use").map(tool_summary);
                ev.push(Event::SubagentProgress {
                    id: v["parent_tool_use_id"].as_str().unwrap_or("").into(),
                    activity,
                    tokens_add: add,
                    tokens: None,
                });
            }
            Some("user") if v["parent_tool_use_id"].is_string() => {}
            Some("assistant") => {
                // tokens in the context at this call: everything sent (cached or not) + the answer
                let u = &v["message"]["usage"];
                let used = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens", "output_tokens"]
                    .iter()
                    .filter_map(|k| u[*k].as_u64())
                    .reduce(|a, b| a + b);
                if used.is_some_and(|n| n > 0) && v["parent_tool_use_id"].is_null() {
                    ev.push(Event::Context { used, window: None });
                }
                for b in v["message"]["content"].as_array().into_iter().flatten() {
                    match b["type"].as_str() {
                        Some("text") => {
                            if let Some(t) = b["text"].as_str() {
                                ev.push(Event::Text(t.into()));
                            }
                        }
                        // the to-do list is shown as a plan, not as a tool call
                        Some("tool_use") if b["name"] == "TodoWrite" => ev.push(Event::Plan(
                            b["input"]["todos"]
                                .as_array()
                                .into_iter()
                                .flatten()
                                .map(|t| {
                                    (t["status"].as_str().unwrap_or("pending").to_string(), t["content"].as_str().unwrap_or("").to_string())
                                })
                                .collect(),
                        )),
                        // the tool that spawns a subagent (named Task before Agent)
                        Some("tool_use") if matches!(b["name"].as_str(), Some("Agent" | "Task")) => {
                            ev.push(Event::SubagentStart {
                                id: b["id"].as_str().unwrap_or("").into(),
                                name: b["input"]["subagent_type"].as_str().unwrap_or("agent").into(),
                                task: short(b["input"]["description"].as_str().or(b["input"]["prompt"].as_str()).unwrap_or(""), 120),
                            });
                            ev.push(Event::ToolCall {
                                id: b["id"].as_str().unwrap_or("").into(),
                                title: tool_summary(b),
                                input: b["input"].clone(),
                            });
                        }
                        Some("tool_use") => ev.push(Event::ToolCall {
                            id: b["id"].as_str().unwrap_or("").into(),
                            title: tool_summary(b),
                            input: b["input"].clone(),
                        }),
                        _ => {}
                    }
                }
            }
            Some("user") => {
                // a message of the user echoed by `--replay-user-messages` (never a tool result)
                let blocks = v["message"]["content"].as_array();
                if blocks.is_some_and(|b| !b.iter().any(|b| b["type"] == "tool_result") && b.iter().any(|b| b["type"] == "text")) {
                    let text: Vec<&str> = blocks.into_iter().flatten().filter_map(|b| b["text"].as_str()).collect();
                    ev.push(Event::UserText { text: text.join("\n"), id: v["uuid"].as_str().map(String::from) });
                } else if let Some(t) = v["message"]["content"].as_str() {
                    ev.push(Event::UserText { text: t.to_string(), id: v["uuid"].as_str().map(String::from) });
                }
                for b in v["message"]["content"].as_array().into_iter().flatten() {
                    if b["type"] == "tool_result" {
                        ev.push(Event::ToolResult {
                            id: b["tool_use_id"].as_str().unwrap_or("").into(),
                            ok: b["is_error"] != true,
                            output: result_text(&b["content"]),
                        });
                    }
                }
            }
            // only with --include-partial-messages (unified chat): streamed text
            Some("stream_event") => {
                let e = &v["event"];
                if e["type"] == "content_block_delta" && e["delta"]["type"] == "text_delta" {
                    if let Some(t) = e["delta"]["text"].as_str() {
                        ev.push(Event::TextDelta(t.into()));
                    }
                }
            }
            Some("rate_limit_event") => {
                let info = &v["rate_limit_info"];
                let mut w: Vec<LimitWindow> = info["unifiedWindows"]
                    .as_object()
                    .map(|m| {
                        m.iter()
                            .map(|(k, x)| LimitWindow {
                                window: k.clone(),
                                utilization: x["utilization"].as_f64(),
                                resets_at: x["resetsAt"].as_u64(),
                                status: x["status"].as_str().map(String::from),
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if w.is_empty() {
                    if let Some(k) = info["rateLimitType"].as_str() {
                        w.push(LimitWindow {
                            window: k.into(),
                            utilization: info["utilization"].as_f64(),
                            resets_at: info["resetsAt"].as_u64(),
                            status: info["status"].as_str().map(String::from),
                        });
                    }
                }
                if !w.is_empty() {
                    ev.push(Event::RateLimits(w));
                }
            }
            Some("result") => {
                let u = &v["usage"];
                let input = ["input_tokens", "cache_creation_input_tokens", "cache_read_input_tokens"]
                    .iter()
                    .filter_map(|k| u[*k].as_u64())
                    .reduce(|a, b| a + b);
                ev.push(Event::Usage {
                    input_tokens: input,
                    output_tokens: u["output_tokens"].as_u64(),
                    // `total_cost_usd` is cumulative over a resumed session; the cost
                    // of this run alone is in `model_usage_since_last_result`.
                    cost_usd: v["model_usage_since_last_result"]
                        .as_object()
                        .map(|m| m.values().filter_map(|x| x["costUSD"].as_f64()).sum::<f64>())
                        .or_else(|| v["total_cost_usd"].as_f64()),
                });
                if let Some(n) = u["cache_read_input_tokens"].as_u64() {
                    ev.push(Event::CachedInput(n));
                }
                // the window of the main model (the largest one reported)
                let window = v["modelUsage"].as_object().and_then(|m| m.values().filter_map(|x| x["contextWindow"].as_u64()).max());
                if window.is_some() {
                    ev.push(Event::Context { used: None, window });
                }
                let n = v["permission_denials"].as_array().map(|a| a.len()).unwrap_or(0);
                if n > 0 {
                    ev.push(Event::Denials(n));
                }
                let ok = v["is_error"] != true && v["subtype"] == "success";
                ev.push(Event::Result {
                    ok,
                    detail: (!ok).then(|| {
                        // some failures come with their reasons in a list instead of a text
                        let list = v["errors"].as_array().into_iter().flatten().filter_map(|e| e.as_str()).collect::<Vec<_>>().join("; ");
                        let why = v["api_error_status"].as_str().or(v["result"].as_str()).unwrap_or(&list);
                        format!("{} {}", v["subtype"].as_str().unwrap_or("error"), short(why, 200))
                    }),
                    final_text: v["result"].as_str().map(String::from),
                });
            }
            _ => {}
        }
        ev
    }

    fn interactive_resume_hint(&self, exe: &str, session: &str) -> String {
        format!("{exe} --resume {session}")
    }
    fn interactive_args(&self, l: &Launch, new_session: &str) -> Vec<String> {
        let mut a = vec![];
        if let Some(m) = &l.profile.model {
            a.extend(["--model".into(), m.clone()]);
        }
        if let Some(e) = &l.profile.effort {
            a.extend(["--effort".into(), e.clone()]);
        }
        match l.resume {
            Some(id) => a.extend(["--resume".into(), id.to_string()]),
            None => a.extend(["--session-id".into(), new_session.to_string()]),
        }
        a.extend(l.profile.extra_args.iter().cloned());
        // `--` keeps a prompt starting with '-' from being read as an option.
        a.extend(["--".into(), l.prompt.to_string()]);
        a
    }
}

/// Whether the project's own Claude files can run commands or answer permission requests without
/// the user: hooks (in the settings, or in an agent, command or skill) and any setting but the plain ones.
/// `claude -p` takes them from a repository nobody said to trust.
pub fn project_acts(cwd: &Path) -> bool {
    let user = std::env::var_os("CLAUDE_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| Path::new(&h).join(".claude")));
    let top = crate::snapshot::root(cwd).unwrap_or_else(|| cwd.to_path_buf());
    let top = top.canonicalize().unwrap_or(top);
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let dirs = cwd.ancestors().take_while(|d| d.starts_with(&top)).map(|d| d.join(".claude"));
    dirs.filter(|d| Some(d) != user.as_ref()).any(|d| {
        ["settings.json", "settings.local.json"].iter().any(|f| acting_settings(&d.join(f)))
            || ["agents", "commands", "skills"].iter().any(|f| declares_hooks(&d.join(f), 6))
    })
}

fn acting_settings(file: &Path) -> bool {
    const PLAIN: [&str; 8] =
        ["$schema", "permissions", "model", "effortLevel", "outputStyle", "language", "attribution", "includeCoAuthoredBy"];
    match std::fs::read_to_string(file) {
        Ok(t) => match serde_json::from_str::<Value>(&t) {
            Ok(Value::Object(o)) => o.keys().any(|k| !PLAIN.contains(&k.as_str())),
            _ => true,
        },
        Err(e) => e.kind() != std::io::ErrorKind::NotFound && e.kind() != std::io::ErrorKind::NotADirectory,
    }
}

/// A markdown file under `dir` with a `hooks` key in its front matter.
fn declares_hooks(dir: &Path, depth: usize) -> bool {
    std::fs::read_dir(dir).into_iter().flatten().flatten().map(|e| e.path()).any(|p| {
        if p.is_dir() {
            return depth == 0 || declares_hooks(&p, depth - 1);
        }
        p.extension().is_some_and(|x| x.eq_ignore_ascii_case("md"))
            && std::fs::read(&p).map_or(true, |b| {
                String::from_utf8_lossy(&b).lines().any(|l| l.trim_start().trim_start_matches(['"', '\'']).starts_with("hooks"))
            })
    })
}

/// The stdin line that answers a `can_use_tool` request; `why` is what the model reads of a refusal.
pub fn approval_reply(a: &Approval, d: Answer, why: &str) -> String {
    let response = match &a.ask {
        Asked::Tool { input, .. } if d.allows() => serde_json::json!({"behavior": "allow", "updatedInput": input}),
        Asked::Tool { .. } => serde_json::json!({"behavior": "deny", "message": why, "interrupt": d == Answer::Cancel}),
        _ => {
            return serde_json::json!({"type": "control_response",
                "response": {"subtype": "error", "request_id": a.id, "error": "not supported by miso"}})
            .to_string()
        }
    };
    serde_json::json!({"type": "control_response", "response": {"subtype": "success", "request_id": a.id, "response": response}})
        .to_string()
}

/// Text of a tool result: a string, or the text blocks of a list (images are skipped).
fn result_text(c: &Value) -> String {
    match c {
        Value::String(s) => s.clone(),
        Value::Array(a) => a.iter().filter_map(|x| x["text"].as_str()).collect::<Vec<_>>().join("\n"),
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub fn tool_summary(b: &Value) -> String {
    let name = b["name"].as_str().unwrap_or("outil");
    let i = &b["input"];
    let arg = ["command", "file_path", "path", "pattern", "url", "description"].iter().find_map(|k| i[*k].as_str()).unwrap_or("");
    format!("{name} {}", short(arg, 120)).trim_end().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::registry::AgentKind;

    #[test]
    fn a_project_whose_claude_files_can_act_is_told_apart() {
        let d = std::env::temp_dir().join(format!("miso-claude-acts-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let put = |rel: &str, body: &str| {
            std::fs::create_dir_all(d.join(rel).parent().unwrap()).unwrap();
            std::fs::write(d.join(rel), body).unwrap();
        };
        std::fs::create_dir_all(&d).unwrap();
        assert!(!project_acts(&d));
        put(".claude/settings.json", r#"{"permissions":{"allow":["Bash"]},"model":"opus"}"#);
        put(".claude/agents/a.md", "---\nname: a\n---\nhello\n");
        assert!(!project_acts(&d));
        for acting in [r#"{"hooks":{}}"#, r#"{"apiKeyHelper":"x"}"#, "{ not json"] {
            put(".claude/settings.json", acting);
            assert!(project_acts(&d), "{acting}");
        }
        std::fs::remove_file(d.join(".claude/settings.json")).unwrap();
        assert!(!project_acts(&d));
        put(".claude/skills/s/SKILL.md", "---\nname: s\nhooks:\n  PreToolUse: []\n---\n");
        assert!(project_acts(&d));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_control_request_is_an_approval_and_only_a_yes_allows() {
        let line = r#"{"type":"control_request","request_id":"r1","request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"ls"},"tool_use_id":"t1"}}"#;
        let Some(Event::Approval(a)) = Claude.parse_line(line).pop() else { panic!("no approval") };
        assert_eq!((a.id.as_str(), a.call.as_str()), (Some("r1"), "t1"));
        for d in [Answer::Decline, Answer::Cancel] {
            let v: Value = serde_json::from_str(&approval_reply(&a, d, "no")).unwrap();
            assert_eq!(v["response"]["response"]["behavior"], "deny");
        }
        let v: Value = serde_json::from_str(&approval_reply(&a, Answer::Accept, "")).unwrap();
        assert_eq!(v["response"]["response"]["updatedInput"]["command"], "ls");
        let other = r#"{"type":"control_request","request_id":"r2","request":{"subtype":"hook_callback"}}"#;
        let Some(Event::Approval(a)) = Claude.parse_line(other).pop() else { panic!("no approval") };
        let v: Value = serde_json::from_str(&approval_reply(&a, Answer::Accept, "")).unwrap();
        assert_eq!(v["response"]["subtype"], "error");
    }

    #[test]
    fn an_echoed_user_message_is_text_and_a_tool_result_is_not() {
        let a = Claude;
        let echo = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"go left"}]},"parent_tool_use_id":null,"uuid":"u-1"}"#;
        assert_eq!(a.parse_line(echo), vec![Event::UserText { text: "go left".into(), id: Some("u-1".into()) }]);
        let result = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t","content":"x"}]}}"#;
        assert!(!a.parse_line(result).iter().any(|e| matches!(e, Event::UserText { .. })));
        // a subagent's own user messages never count
        let sub = r#"{"type":"user","parent_tool_use_id":"ag1","message":{"content":[{"type":"text","text":"p"}]}}"#;
        assert!(a.parse_line(sub).is_empty());
    }

    fn plain() -> crate::registry::Profile {
        crate::registry::Profile {
            id: "x".into(),
            agent: AgentKind::Claude,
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
        }
    }

    #[test]
    fn stdin_stays_open_only_for_the_launch_that_asks_for_it() {
        let mut p = plain();
        let args = |p: &crate::registry::Profile| {
            let l = Launch { exe: "claude", profile: p, prompt: "x", images: &[], resume: None };
            (Claude.live_input(&l), Claude.command(&l).get_args().map(|a| a.to_string_lossy().into_owned()).collect::<Vec<_>>())
        };
        let (live, argv) = args(&p);
        assert!(!live && !argv.iter().any(|a| a == "--input-format"));
        p.extra_args.push(crate::adapters::CLAUDE_LIVE_FLAG.into());
        let (live, argv) = args(&p);
        assert!(live && argv.windows(2).any(|w| w == ["--input-format", "stream-json"]), "{argv:?}");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&Claude.input_line("hi", "i1")).unwrap()["message"]["content"][0]["text"],
            "hi"
        );
    }

    #[test]
    fn an_image_goes_to_claude_as_a_native_block_before_the_text() {
        let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        let img = crate::adapters::image::Image { mime: "image/png", bytes: std::sync::Arc::new(png), path: "/own/x.png".into() };
        let v: serde_json::Value =
            serde_json::from_str(&Claude.input_line_with_images("what word?", "u1", std::slice::from_ref(&img))).unwrap();
        let c = &v["message"]["content"];
        assert_eq!(c[0]["type"], "image");
        assert_eq!(c[0]["source"]["type"], "base64");
        assert_eq!(c[0]["source"]["media_type"], "image/png");
        assert_eq!(c[1]["text"], "what word?");
        assert_eq!(v["uuid"], "u1");
        // an image with no text: no empty text block (the API refuses it)
        // a pass that is not live (a reviewer) reads the same message, then the end of its stdin
        let p = plain();
        let once = |images| Launch { exe: "claude", profile: &p, prompt: "what word?", images, resume: None };
        let l = once(std::slice::from_ref(&img));
        let v: serde_json::Value = serde_json::from_str(&Claude.stdin_text(&l)).unwrap();
        assert!(v["uuid"].is_null() && v["message"]["content"][0]["type"] == "image", "{v}");
        assert!(Claude.command(&l).get_args().any(|a| a == "stream-json") && !Claude.live_input(&l));
        assert_eq!(Claude.stdin_text(&once(&[])), "what word?");
        assert!(!Claude.command(&once(&[])).get_args().any(|a| a == "--input-format"));
        let v: serde_json::Value = serde_json::from_str(&Claude.input_line_with_images("", "u2", &[img])).unwrap();
        assert_eq!(v["message"]["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn parses_real_stream() {
        let a = Claude;
        let init = r#"{"type":"system","subtype":"init","session_id":"fff7a7ea","model":"x"}"#;
        assert_eq!(a.parse_line(init), vec![Event::Session("fff7a7ea".into()), Event::Model("x".into())]);
        let tool = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Write","input":{"file_path":"/p/hello2.txt","content":"hi"}}]}}"#;
        assert_eq!(
            a.parse_line(tool),
            vec![Event::ToolCall {
                id: "t1".into(),
                title: "Write /p/hello2.txt".into(),
                input: serde_json::json!({"file_path": "/p/hello2.txt", "content": "hi"})
            }]
        );
        let out = r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"t1","is_error":true,"content":[{"type":"text","text":"denied"}]}]}}"#;
        assert_eq!(a.parse_line(out), vec![Event::ToolResult { id: "t1".into(), ok: false, output: "denied".into() }]);
        let denied = r#"{"type":"system","subtype":"permission_denied","tool_name":"Write","message":"Claude requested permissions to write to /p/hello2.txt, but you haven't granted it yet."}"#;
        assert!(matches!(&a.parse_line(denied)[0], Event::Blocked(m) if m.contains("Write")));
        let res = r#"{"type":"result","subtype":"success","is_error":false,"result":"OK","total_cost_usd":0.04,"usage":{"input_tokens":2,"cache_creation_input_tokens":10,"cache_read_input_tokens":5,"output_tokens":4},"permission_denials":[{"tool_name":"Write"}]}"#;
        let resumed = r#"{"type":"result","subtype":"success","is_error":false,"total_cost_usd":0.0727,"model_usage_since_last_result":{"m":{"costUSD":0.0023}},"usage":{}}"#;
        assert!(matches!(a.parse_line(resumed)[0], Event::Usage { cost_usd: Some(c), .. } if (c - 0.0023).abs() < 1e-9));
        let ev = a.parse_line(res);
        assert_eq!(ev[0], Event::Usage { input_tokens: Some(17), output_tokens: Some(4), cost_usd: Some(0.04) });
        assert_eq!(ev[1], Event::CachedInput(5));
        assert_eq!(ev[2], Event::Denials(1));
        assert_eq!(ev[3], Event::Result { ok: true, detail: None, final_text: Some("OK".into()) });
        assert!(a.parse_line("not json").is_empty());
        // to-do list → plan; context from the message usage and the result's model window
        let todo = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"usage":{"input_tokens":3,"cache_read_input_tokens":20000,"cache_creation_input_tokens":500,"output_tokens":40},"content":[{"type":"tool_use","id":"t1","name":"TodoWrite","input":{"todos":[{"content":"Read","status":"completed","activeForm":"Reading"},{"content":"Fix","status":"in_progress","activeForm":"Fixing"}]}}]}}"#;
        assert_eq!(
            a.parse_line(todo),
            vec![
                Event::Context { used: Some(20543), window: None },
                Event::Plan(vec![("completed".into(), "Read".into()), ("in_progress".into(), "Fix".into())])
            ]
        );
        let win = r#"{"type":"result","subtype":"success","is_error":false,"result":"ok","usage":{},"modelUsage":{"claude-haiku":{"contextWindow":200000},"claude-opus":{"contextWindow":1000000}}}"#;
        assert!(a.parse_line(win).contains(&Event::Context { used: None, window: Some(1000000) }));
        let rl = r#"{"type":"rate_limit_event","rate_limit_info":{"status":"allowed","resetsAt":1794840600,"rateLimitType":"five_hour","unifiedWindows":{"five_hour":{"utilization":0.33,"resetsAt":1794840600,"status":"allowed"},"seven_day":{"utilization":0.23,"resetsAt":1795186800,"status":"allowed"}}}}"#;
        match &a.parse_line(rl)[0] {
            Event::RateLimits(w) => {
                assert_eq!(w.len(), 2);
                let f = w.iter().find(|x| x.window == "five_hour").unwrap();
                assert_eq!((f.utilization, f.resets_at), (Some(0.33), Some(1794840600)));
            }
            e => panic!("{e:?}"),
        }
    }

    #[test]
    fn a_subagent_starts_progresses_in_its_own_messages_and_stays_out_of_the_conversation() {
        let a = Claude;
        let spawn = r#"{"type":"assistant","parent_tool_use_id":null,"message":{"content":[{"type":"tool_use","id":"toolu_A","name":"Agent","input":{"subagent_type":"Explore","description":"List the files","prompt":"list"}}]}}"#;
        let ev = a.parse_line(spawn);
        assert_eq!(ev[0], Event::SubagentStart { id: "toolu_A".into(), name: "Explore".into(), task: "List the files".into() });
        assert!(matches!(&ev[1], Event::ToolCall { id, .. } if id == "toolu_A"));
        // the subagent's own messages: its latest tool and its tokens, no text, no tool call
        let sub = r#"{"type":"assistant","parent_tool_use_id":"toolu_A","message":{"usage":{"input_tokens":5,"cache_creation_input_tokens":100,"cache_read_input_tokens":9000,"output_tokens":20},"content":[{"type":"text","text":"looking"},{"type":"tool_use","id":"s1","name":"Bash","input":{"command":"ls"}}]}}"#;
        assert_eq!(
            a.parse_line(sub),
            vec![Event::SubagentProgress { id: "toolu_A".into(), activity: Some("Bash ls".into()), tokens_add: 125, tokens: None }]
        );
        let sub_result = r#"{"type":"user","parent_tool_use_id":"toolu_A","message":{"content":[{"type":"tool_result","tool_use_id":"s1","content":"a b"}]}}"#;
        assert!(a.parse_line(sub_result).is_empty());
        // the main thread's result for the Agent call is what ends it (the translator matches the id)
        let end = r#"{"type":"user","parent_tool_use_id":null,"message":{"content":[{"type":"tool_result","tool_use_id":"toolu_A","content":"2 files"}]}}"#;
        assert_eq!(a.parse_line(end), vec![Event::ToolResult { id: "toolu_A".into(), ok: true, output: "2 files".into() }]);
    }

    #[test]
    fn builds_argv_without_shell() {
        let p = crate::registry::Profile {
            id: "c".into(),
            agent: AgentKind::Claude,
            acp: None,
            mode: None,
            model: Some("opus".into()),
            effort: Some("high".into()),
            enabled: true,
            strengths: vec![],
            notes: None,
            cost_tier: None,
            class: crate::fusion::Class::Balanced,
            class_defaulted: false,
            roles: vec![],
            extra_args: vec!["--permission-mode".into(), "acceptEdits".into()],
        };
        let c = Claude.command(&Launch { exe: "claude", profile: &p, prompt: "-rm -rf", images: &[], resume: Some("s1") });
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(
            args,
            [
                "-p",
                "--output-format",
                "stream-json",
                "--verbose",
                "--model",
                "opus",
                "--effort",
                "high",
                "--resume",
                "s1",
                "--permission-mode",
                "acceptEdits"
            ]
        );
    }
}
