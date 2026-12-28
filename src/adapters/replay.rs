//! Replays real CLI outputs recorded in `tests/fixtures/` (see the README there) through the
//! adapters, to catch drift between the parsers and what the CLIs really print.

use super::{for_agent, Event};
use crate::registry::AgentKind;

fn replay(kind: AgentKind, dir: &str, case: &str) -> Vec<Event> {
    let path = format!("{}/tests/fixtures/{dir}/{case}.jsonl", env!("CARGO_MANIFEST_DIR"));
    let raw = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    let adapter = for_agent(kind);
    let mut all = vec![];
    for line in raw.lines() {
        all.extend(adapter.parse_line(line));
    }
    all
}

fn session(ev: &[Event]) -> Option<&str> {
    ev.iter().find_map(|e| if let Event::Session(s) = e { Some(s.as_str()) } else { None })
}
fn texts(ev: &[Event]) -> Vec<&str> {
    ev.iter().filter_map(|e| if let Event::Text(t) = e { Some(t.as_str()) } else { None }).collect()
}
fn result(ev: &[Event]) -> Option<(bool, Option<&str>)> {
    ev.iter().rev().find_map(|e| match e {
        Event::Result { ok, final_text, .. } => Some((*ok, final_text.as_deref())),
        _ => None,
    })
}
fn usage(ev: &[Event]) -> Option<(Option<u64>, Option<u64>)> {
    ev.iter().find_map(|e| match e {
        Event::Usage { input_tokens, output_tokens, .. } => Some((*input_tokens, *output_tokens)),
        _ => None,
    })
}

#[test]
fn claude_reply_ok() {
    let ev = replay(AgentKind::Claude, "claude", "reply_ok");
    assert_eq!(session(&ev), Some("b968a044-c5e1-4010-9a6a-cf3b4c5dae64"));
    assert!(ev.iter().any(|e| matches!(e, Event::Model(m) if m.starts_with("claude-"))));
    assert_eq!(texts(&ev), ["ok"]);
    assert!(matches!(result(&ev), Some((true, _))));
    assert!(usage(&ev).is_some_and(|(i, o)| i.is_some_and(|i| i > 0) && o == Some(4)));
    assert!(ev.iter().any(|e| matches!(e, Event::RateLimits(w) if w.iter().any(|x| x.window == "five_hour"))));
}

/// A real turn with a background Explore subagent (claude 2.1.352, haiku): the start, the progress
/// with the exact token total and the end all come from the `task_*` system events, and the
/// subagent's own messages never become conversation.
#[test]
fn claude_subagent() {
    let ev = replay(AgentKind::Claude, "claude", "subagent");
    let starts: Vec<_> = ev
        .iter()
        .filter_map(
            |e| if let Event::SubagentStart { id, name, task } = e { Some((id.as_str(), name.as_str(), task.as_str())) } else { None },
        )
        .collect();
    assert!(starts.iter().all(|s| *s == ("toolu_01CSemtxAcXLcXgbBRvaWTVC", "Explore", "Count files in working folder")), "{starts:?}");
    assert!(!starts.is_empty());
    let totals: Vec<u64> =
        ev.iter().filter_map(|e| if let Event::SubagentProgress { tokens: Some(t), .. } = e { Some(*t) } else { None }).collect();
    assert_eq!(totals, [15549, 16767]);
    assert!(ev.iter().any(|e| matches!(e, Event::SubagentProgress { activity: Some(a), .. } if a.starts_with("Running List all files"))));
    assert!(ev.iter().any(|e| matches!(e, Event::SubagentEnd { id, ok: true } if id == "toolu_01CSemtxAcXLcXgbBRvaWTVC")));
    // the subagent's Bash call and its handback are not the main agent's tool calls
    assert!(!ev
        .iter()
        .any(|e| matches!(e, Event::ToolCall { title, .. } if title.starts_with("Bash") || title.starts_with("SubagentHandback"))));
    // the Agent call itself returned at once ("Async agent launched"): that is not the end
    assert!(ev.iter().any(|e| matches!(e, Event::ToolResult { output, .. } if output.starts_with("Async agent launched"))));
    assert_eq!(texts(&ev).len(), 2);
    assert!(texts(&ev)[1].contains("4 files"));
}

/// A real turn with agy's `research` subagent (agy 1.6.3, Gemini Helium): launched by an
/// `invoke_subagent` step of type `subagent`, ended by the `system_message` step that brings its
/// answer back.
#[test]
fn agy_subagent() {
    let ev = replay(AgentKind::Antigravity, "antigravity", "subagent");
    let start = ev
        .iter()
        .position(|e| matches!(e, Event::SubagentStart { name, task, .. } if name == "research" && task == "Workspace File Lister"));
    let end = ev.iter().position(|e| matches!(e, Event::SubagentEnd { id, ok: true } if id == "<oldest>"));
    assert!(start.is_some() && end.is_some() && start < end, "{ev:?}");
    assert!(matches!(result(&ev), Some((true, Some(t))) if t.contains("4 files")));
}

/// Two parallel agy subagents (the real `subagent` shape with a second one): each handback ends
/// one agent, the first handback leaves the other one working.
#[test]
fn agy_parallel_subagents_end_one_by_one() {
    let ev = replay(AgentKind::Antigravity, "antigravity", "subagent_parallel");
    let starts = ev.iter().filter(|e| matches!(e, Event::SubagentStart { .. })).count();
    let ends: Vec<usize> =
        ev.iter().enumerate().filter(|(_, e)| matches!(e, Event::SubagentEnd { id, .. } if id == "<oldest>")).map(|(i, _)| i).collect();
    assert_eq!((starts, ends.len()), (2, 2), "{ev:?}");
    assert!(!ev.iter().any(|e| matches!(e, Event::SubagentEnd { id, .. } if id == "*")));
    assert!(ends[0] < ends[1]);
}

/// A real turn where codex 0.179 (luna) spawned its `fast_explorer`: `codex exec --json` only
/// reports the spawn (no type, no prompt, no progress, no end), so the agent is known by its thread id.
#[test]
fn codex_subagent() {
    let ev = replay(AgentKind::Codex, "codex", "subagent");
    assert_eq!(
        ev.iter()
            .filter(
                |e| matches!(e, Event::SubagentStart { id, name, .. } if id == "01a2a2df-8d86-79c3-a17f-141b4e8fb8cd" && name == "agent")
            )
            .count(),
        1,
        "{ev:?}"
    );
    assert!(!ev.iter().any(|e| matches!(e, Event::SubagentEnd { .. })));
    assert_eq!(texts(&ev), ["There are 4 files in this folder."]);
}

#[test]
fn claude_read_file() {
    let ev = replay(AgentKind::Claude, "claude", "read_file");
    assert!(session(&ev).is_some());
    assert!(ev.iter().any(|e| match e {
        Event::ToolCall { title, .. } | Event::Tool(title) => title.contains("hello.txt"),
        _ => false,
    }));
    assert!(ev.iter().any(|e| matches!(e, Event::ToolResult { ok: true, output, .. } if output.contains("banana"))));
    assert!(texts(&ev).iter().any(|t| t.contains("banana")));
    assert!(matches!(result(&ev), Some((true, _))));
    assert!(usage(&ev).is_some());
    let limits: Vec<_> = ev.iter().filter_map(|e| if let Event::RateLimits(w) = e { Some(w) } else { None }).collect();
    assert_eq!(limits.len(), 2);
    let seven = limits[0].iter().find(|w| w.window == "seven_day").expect("seven_day window");
    assert_eq!(seven.utilization, Some(0.76));
    assert_eq!(seven.resets_at, Some(1797001200));
}

#[test]
fn codex_reply_ok() {
    let ev = replay(AgentKind::Codex, "codex", "reply_ok");
    assert_eq!(session(&ev), Some("01a26087-96c8-7c41-9092-fd79050697c2"));
    assert_eq!(texts(&ev), ["ok"]);
    assert_eq!(usage(&ev), Some((Some(20800), Some(5))));
    assert!(matches!(result(&ev), Some((true, _))));
    // `codex exec --json` carries no quota information: nothing may be invented
    assert!(!ev.iter().any(|e| matches!(e, Event::RateLimits(_))));
}

#[test]
fn codex_read_file() {
    let ev = replay(AgentKind::Codex, "codex", "read_file");
    assert!(session(&ev).is_some());
    assert!(ev.iter().any(|e| matches!(e, Event::ToolCall { title, .. } if title == "Shell head -n 1 hello.txt")));
    assert!(ev.iter().any(|e| matches!(e, Event::ToolResult { ok: true, output, .. } if output.contains("banana"))));
    assert_eq!(texts(&ev).last().copied(), Some("banana"));
    assert!(usage(&ev).is_some());
    assert!(matches!(result(&ev), Some((true, _))));
}

#[test]
fn agy_reply_ok() {
    let ev = replay(AgentKind::Antigravity, "antigravity", "reply_ok");
    assert_eq!(session(&ev), Some("85532921-2db2-4fca-a17d-5b0984cc0ffb"));
    assert!(ev.iter().any(|e| matches!(e, Event::TextDelta(_))));
    let (ok, text) = result(&ev).expect("result");
    assert!(ok);
    assert!(text.is_some_and(|t| !t.is_empty()));
    assert!(usage(&ev).is_some_and(|(i, o)| i.is_some() && o.is_some()));
    assert!(!ev.iter().any(|e| matches!(e, Event::RateLimits(_))));
}

#[test]
fn agy_read_file() {
    let ev = replay(AgentKind::Antigravity, "antigravity", "read_file");
    assert_eq!(session(&ev), Some("13e20b68-d5f5-4f3a-9252-fdd880232e36"));
    assert!(ev.iter().any(|e| matches!(e, Event::Tool(t) if t.starts_with("run_command ls"))));
    assert!(matches!(result(&ev), Some((true, Some(_)))));
    assert!(usage(&ev).is_some());
}

#[test]
fn every_fixture_line_parses_without_panic() {
    for (kind, dir) in [(AgentKind::Claude, "claude"), (AgentKind::Codex, "codex"), (AgentKind::Antigravity, "antigravity")] {
        for case in ["reply_ok", "read_file"] {
            assert!(!replay(kind, dir, case).is_empty(), "{dir}/{case} produced no event");
        }
    }
}

fn acp(case: &str) -> Vec<Event> {
    replay(AgentKind::Acp, "acp", case)
}

#[test]
fn acp_agy_prompt_turn() {
    let ev = acp("agy_prompt");
    assert_eq!(session(&ev), Some("00000000-0000-4000-8000-000000000001"));
    assert!(ev.contains(&Event::Model("gemini-4-neon-high".into())));
    let text: String = ev.iter().filter_map(|e| if let Event::TextDelta(t) = e { Some(t.as_str()) } else { None }).collect();
    assert_eq!(text, "Content of [a.txt](file:///tmp/work/a.txt): `hello`\n\nCreated [b.txt](file:///tmp/work/b.txt) containing `x`.");
    // two tool calls, each with its result, matched by id
    let calls: Vec<(&str, &str)> = ev
        .iter()
        .filter_map(|e| if let Event::ToolCall { id, title, .. } = e { Some((id.as_str(), title.as_str())) } else { None })
        .collect();
    assert_eq!(calls, [("call_1", "File a.txt"), ("call_2", "File b.txt")]);
    let results: Vec<(&str, bool, &str)> = ev
        .iter()
        .filter_map(|e| if let Event::ToolResult { id, ok, output } = e { Some((id.as_str(), *ok, output.as_str())) } else { None })
        .collect();
    assert_eq!(results.len(), 2);
    assert_eq!(results[0], ("call_1", true, "Showing lines 1-1 of 1\n1: hello"));
    assert_eq!(results[1].0, "call_2");
    assert!(results[1].1 && results[1].2.contains("edited /tmp/work/b.txt"), "{results:?}");
    // context window and token usage of the turn; thoughts are not shown
    assert!(ev.contains(&Event::Context { used: Some(12532), window: Some(1_048_576) }));
    assert_eq!(usage(&ev), Some((Some(16410), Some(836))));
    assert_eq!(result(&ev), Some((true, None)));
}

#[test]
fn acp_gemini_account_error_is_a_failed_result() {
    let ev = acp("gemini_session_error");
    // initialize alone says nothing to show; the refused session ends the turn as a failure
    match result(&ev) {
        Some((false, _)) => {}
        other => panic!("{other:?}"),
    }
    let detail = ev.iter().find_map(|e| if let Event::Result { detail: Some(d), .. } = e { Some(d.as_str()) } else { None });
    assert!(detail.is_some_and(|d| d.contains("no longer supported")), "{detail:?}");
}
