use super::*;

/// The work folder under `cwd`. With the default name (`.miso`), a project whose former `.sr`
/// folder holds the work-folder markers (`state/` or `.gitignore`) while `.miso` holds none keeps
/// using `.sr`. A `.miso` that exists only for its `commands/` does not move the work folder.
pub(super) fn work_dir_path(cwd: &std::path::Path, rel: &str) -> PathBuf {
    let marked = |d: &str| cwd.join(d).join("state").exists() || cwd.join(d).join(".gitignore").exists();
    if rel == crate::registry::DEFAULT_WORK_DIR && !marked(rel) && marked(".sr") {
        return cwd.join(".sr");
    }
    cwd.join(rel)
}

/// Create the hidden working folder (ignored by git through its own `.gitignore`).
pub(super) fn ensure_work_dir(cwd: &std::path::Path, rel: &str) -> PathBuf {
    let d = work_dir_path(cwd, rel);
    let _ = std::fs::create_dir_all(&d);
    let gi = d.join(".gitignore");
    if !gi.exists() {
        let _ = std::fs::write(&gi, "# created by miso: contents are not versioned\n*\n");
    }
    d
}

pub(super) fn work_dir_note(dir: &std::path::Path) -> String {
    format!(
        "[Miso — rule] Any working file you create that is not a requested change to the project \
(report, analysis, plan, notes, artifact, draft, script or temporary file) must be written to {} \
(hidden, unversioned folder shared by every agent of this conversation), never elsewhere in the project \
nor in your own artifact folder. Only mention this rule or that folder when you actually create such a file.",
        dir.display()
    )
}

pub(super) fn agents_text(a: &[AgentKind]) -> String {
    a.iter()
        .map(|k| match k {
            AgentKind::Antigravity => "agy".to_string(),
            k => k.to_string(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Keep only the profiles of `agents` (skill routing); the reference follows.
pub(super) fn restrict(cfg: &mut Config, agents: &[AgentKind]) {
    for p in &mut cfg.profiles {
        if !agents.contains(&p.agent) {
            p.enabled = false;
        }
    }
    if !cfg.profiles.iter().any(|p| p.enabled && p.id == cfg.reference) {
        if let Some(p) = cfg.profiles.iter().find(|p| p.enabled) {
            cfg.reference = p.id.clone();
        }
    }
}

pub(super) fn base64(data: &[u8]) -> String {
    const T: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut s = String::new();
    for c in data.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..4 {
            if i <= c.len() {
                s.push(T[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                s.push('=');
            }
        }
    }
    s
}

// ───────────────────────── context hand-off ─────────────────────────

pub(super) fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        format!("{} […]", s.chars().take(max).collect::<String>())
    } else {
        s.to_string()
    }
}

/// Text excerpt of finished exchanges (and shell commands), newest kept first within
/// `budget` characters. Returns the excerpt and the number of items it contains.
pub(super) fn handoff(entries: &[Entry], budget: usize) -> (String, usize) {
    let mut blocks: Vec<String> = vec![];
    for e in entries {
        match e {
            Entry::Shell { cmd, output, code } => {
                blocks.push(format!(
                    "### Command run by the user\n$ {cmd}\n```\n{}\n```\n(code {})\n",
                    truncate_chars(output.trim_end(), 3000),
                    code.map(|c| c.to_string()).unwrap_or("?".into())
                ));
            }
            Entry::Turn { user, skill, reply } => {
                if matches!(reply.state, State::Routing | State::Running) || reply.superseded {
                    continue;
                }
                if reply.aside {
                    // a side pass stays out of the conversation; a finished review leaves a line
                    if let Some(n) = &reply.review_note {
                        blocks.push(format!("### Review\n{n}\n"));
                    }
                    continue;
                }
                let who = reply.decision.as_ref().map(|d| format!("{} ({})", d.profile.id, d.profile.label())).unwrap_or("no agent".into());
                let asked = match skill {
                    Some(s) => format!("[skill {}] {user}", s.name),
                    None => user.clone(),
                };
                let mut b = format!("### User\n{}\n\n### Reply — {who}\n", truncate_chars(asked.trim(), 4000));
                let text = reply.text();
                if !text.is_empty() {
                    b.push_str(&truncate_chars(&text, 4000));
                    b.push('\n');
                }
                let tools: Vec<&String> =
                    reply.parts.iter().filter_map(|p| if let Part::Tool(t) = p { Some(&t.title) } else { None }).collect();
                if !tools.is_empty() {
                    b.push_str("Actions:\n");
                    for t in tools.iter().take(15) {
                        b.push_str(&format!("- {t}\n"));
                    }
                    if tools.len() > 15 {
                        b.push_str(&format!("- … ({} more)\n", tools.len() - 15));
                    }
                }
                match reply.state {
                    State::Failed if text.is_empty() => {
                        b.push_str(&format!("(no reply: {})\n", reply.error.as_deref().unwrap_or("failed")))
                    }
                    State::Interrupted => b.push_str("(reply interrupted by the user)\n"),
                    _ => {}
                }
                blocks.push(b);
            }
        }
    }
    let mut kept: Vec<String> = vec![];
    let mut size = 0;
    for b in blocks.iter().rev() {
        let n = b.chars().count();
        if size + n > budget && !kept.is_empty() {
            break;
        }
        size += n;
        kept.push(truncate_chars(b, budget));
    }
    kept.reverse();
    let omitted = blocks.len() - kept.len();
    let mut out = String::new();
    if omitted > 0 {
        out.push_str(&format!("[… {omitted} older exchange(s) omitted]\n\n"));
    }
    out.push_str(&kept.join("\n"));
    (out, kept.len())
}

/// `~`, `~/x`, an absolute path, or a path relative to `cwd`.
pub(super) fn expand_home(raw: &str, cwd: &std::path::Path) -> PathBuf {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_default());
    match raw {
        "~" => home,
        r if r.starts_with("~/") => home.join(&r[2..]),
        r => cwd.join(r),
    }
}

/// Told once to each agent: where else it may look and work.
pub(super) fn dirs_note(dirs: &[PathBuf]) -> String {
    let list: Vec<String> = dirs.iter().map(|d| tilde(d)).collect();
    format!(
        "[Miso] Besides the current directory you may read and work in: {}. When the user mentions files, \
repositories or configuration outside this project, look for them there (e.g. ~/Code, ~/.config) before saying they are not available.",
        list.join(", ")
    )
}

/// Longest task state handed over (characters, about 1.5k tokens).
pub(super) const STATE_MAX: usize = 6000;

/// How the agents keep the task state: a small structured file, rewritten (not appended), with
/// what a successor needs and nothing it can read elsewhere (code, logs, the conversation).
pub(super) fn state_rule(path: &std::path::Path) -> String {
    format!(
        "[Miso — state] Several agents share this conversation and may take over from you. Keep the task state in {}: \
when a turn changes files, makes a decision or hits a dead end, rewrite that file (do not append) in at most 40 short lines; \
skip it for questions and small talk. Sections, omit the empty ones:\n\
# State: <the task in one line>\n\
## Goal: the user's intent and constraints, in their own words\n\
## Decisions: decision — why\n\
## Done: what, with the key files\n\
## Failed, do not retry: approach — exact error or reason\n\
## Open: blockers, questions for the user\n\
## Next: the very next step first\n\
No code, logs, file contents or conversation history: only what the next agent needs to continue. \
Do not mention this file unless asked.",
        path.display()
    )
}

/// Characters of conversation excerpt for an agent: `max`, or less when its own window is
/// nearly full (a tenth of the room left, about 4 characters a token, 4000 at least).
pub(super) fn context_budget(max: usize, ctx: Option<(Option<u64>, Option<u64>)>) -> usize {
    match ctx {
        Some((Some(used), Some(window))) if window > used => (((window - used) * 4 / 10) as usize).clamp(4000.min(max), max),
        Some((Some(_), Some(_))) => 4000.min(max),
        _ => max,
    }
}

/// Files changed since the first turn the agent missed (from that turn's `/undo` snapshot).
pub(super) fn changed_since(cwd: &std::path::Path, missed: &[Entry]) -> Vec<(char, String)> {
    let snap = missed.iter().find_map(|e| match e {
        Entry::Turn { reply, .. } => reply.snap.clone(),
        _ => None,
    });
    snap.and_then(|s| snapshot::changed(cwd, &s).ok()).unwrap_or_default()
}

/// What an agent taking over reads first: the task state, the files changed since its last
/// turn, then the latest exchanges (the most important at the start, the request at the end).
pub(super) fn handover(state: Option<&str>, files: &[(char, String)], excerpt: &str, handed: usize) -> (String, usize) {
    let mut out = String::new();
    if let Some(st) = state {
        out.push_str(&format!("### Task state (kept by the agents)\n{st}\n\n"));
    }
    if !files.is_empty() {
        out.push_str("### Files changed since your last turn\n");
        for (st, path) in files.iter().take(40) {
            let what = match st {
                'A' => "added",
                'D' => "deleted",
                _ => "modified",
            };
            out.push_str(&format!("- {path} ({what})\n"));
        }
        if files.len() > 40 {
            out.push_str(&format!("- … {} more\n", files.len() - 40));
        }
        out.push('\n');
    }
    if handed > 0 {
        out.push_str("### Latest exchanges\n");
        out.push_str(excerpt);
    }
    let n = handed + usize::from(state.is_some()) + usize::from(!files.is_empty());
    (out, n)
}

pub(super) use crate::fusion::signals::is_continuation;

/// Message sent to the agent: skill invocation first (claude and agy only expand a slash
/// skill at the start of the message), then the context excerpt, then the message.
pub(super) fn build_prompt(user: &str, skill: Option<&Skill>, kind: AgentKind, excerpt: &str, handed: usize, had_session: bool) -> String {
    let ctx = (handed > 0).then(|| {
        let when = if had_session { "since your last reply" } else { "before you joined the conversation" };
        format!(
            "[Miso — context] This conversation is shared between several coding agents \
(claude, codex, agy) working in the same directory. Here is what happened {when}, \
with other agents or user commands. Do not redo their work; check the files if needed.\n\n\
{excerpt}\n[End of context]"
        )
    });
    let inv = skill.map(|s| format!("{} {user}", s.invocation(kind)).trim_end().to_string());
    match (inv, ctx) {
        (Some(i), Some(c)) => format!("{i}\n\n{c}"),
        (Some(i), None) => i,
        (None, Some(c)) => format!("{c}\n\nUser message:\n{user}"),
        (None, None) => user.to_string(),
    }
}

/// Add a standing instruction; after the skill invocation, which must stay first.
pub(super) fn with_note(prompt: &str, note: &str, skill_first: bool) -> String {
    if skill_first {
        match prompt.split_once("\n\n") {
            Some((inv, rest)) => format!("{inv}\n\n{note}\n\n{rest}"),
            None => format!("{prompt}\n\n{note}"),
        }
    } else {
        format!("{note}\n\n{prompt}")
    }
}

/// Request given to the selector: the new message, plus the end of the conversation so
/// that "do it" or "continue" can be routed sensibly.
pub(super) fn routing_request(entries: &[Entry], msg: &str) -> String {
    let turns: Vec<(&String, &Reply)> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Turn { user, reply, .. } if reply.decision.is_some() => Some((user, reply)),
            _ => None,
        })
        .collect();
    let Some((_, last)) = turns.last() else { return msg.to_string() };
    let mut s = format!("{msg}\n\n---\nRouting context (not the request) — latest exchanges of the current conversation:\n");
    for (u, r) in turns.iter().rev().take(3).rev() {
        let id = r.decision.as_ref().map(|d| d.profile.id.as_str()).unwrap_or("?");
        s.push_str(&format!("- user: {}\n- reply ({id}): {}\n", adapters::short(u, 200), adapters::short(&r.text(), 200)));
    }
    let id = last.decision.as_ref().map(|d| d.profile.id.as_str()).unwrap_or("?");
    s.push_str(&format!(
        "Last configuration used: {id}. The same agent keeps its whole memory, even with another model or effort; \
another agent only gets an excerpt of the conversation."
    ));
    s
}

/// The latest finished exchanges for the selector of a fusion tier, oldest first: user text,
/// reply text and the files the tool calls mention (the selector prompt shortens them).
pub(super) fn routing_exchanges(entries: &[Entry]) -> Vec<crate::fusion::Exchange> {
    let turns: Vec<&Reply> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Turn { reply, .. } if reply.decision.is_some() => Some(reply),
            _ => None,
        })
        .collect();
    let users: Vec<&String> = entries
        .iter()
        .filter_map(|e| match e {
            Entry::Turn { user, reply, .. } if reply.decision.is_some() => Some(user),
            _ => None,
        })
        .collect();
    turns
        .iter()
        .zip(users)
        .rev()
        .take(3)
        .rev()
        .map(|(r, u)| {
            let mut files: Vec<String> = vec![];
            for p in &r.parts {
                if let Part::Tool(t) = p {
                    for f in crate::fusion::signals::extract_paths(&t.title) {
                        if !files.contains(&f) {
                            files.push(f);
                        }
                    }
                }
            }
            files.truncate(8);
            crate::fusion::Exchange { user: (*u).clone(), reply: r.text(), files }
        })
        .collect()
}

// ───────────────────────── rendering ─────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    use crate::registry::Profile;

    fn decision(id: &str, agent: AgentKind) -> Decision {
        Decision {
            profile: Profile {
                id: id.into(),
                agent,
                acp: None,
                mode: None,
                model: Some("m".into()),
                effort: None,
                enabled: true,
                strengths: vec![],
                notes: None,
                cost_tier: None,
                class: crate::fusion::Class::Balanced,
                class_defaulted: false,
                roles: vec![],
                extra_args: vec![],
            },
            source: Source::Llm,
            reason: "r".into(),
            selector_usage: None,
            selector_called: true,
            review_worth: false,
            class_rule: None,
        }
    }

    fn turn(user: &str, id: &str, agent: AgentKind, text: &str, tools: &[&str]) -> Entry {
        let mut r = Reply::new();
        r.decision = Some(decision(id, agent));
        r.parts.push(Part::Text(text.into()));
        for t in tools {
            r.parts.push(Part::Tool(Tool::plain(t)));
        }
        r.end(State::Done);
        Entry::Turn { user: user.into(), skill: None, reply: r }
    }

    #[test]
    fn a_side_pass_is_not_handed_over_except_a_review_note() {
        let mut ask = turn("side question", "c", AgentKind::Claude, "SECRET ANSWER", &[]);
        let mut review = turn("/review", "x", AgentKind::Codex, "{\"verdict\":\"revise\"} LONG TEXT", &[]);
        if let (Entry::Turn { reply: a, .. }, Entry::Turn { reply: r, .. }) = (&mut ask, &mut review) {
            a.aside = true;
            r.aside = true;
            r.review_note = Some("review by codex: revise, 2 issues".into());
        }
        let es = vec![turn("do it", "c", AgentKind::Claude, "Done.", &[]), ask, review];
        let (x, n) = handoff(&es, 10_000);
        assert_eq!(n, 2);
        assert!(!x.contains("SECRET ANSWER") && !x.contains("LONG TEXT"), "{x}");
        assert!(x.contains("### Review\nreview by codex: revise, 2 issues"), "{x}");
    }

    #[test]
    fn handoff_keeps_newest_within_budget() {
        let es = vec![
            turn("hi", "claude-haiku-low", AgentKind::Claude, "Hi!", &[]),
            Entry::Shell { cmd: "ls".into(), output: "a\nb\n".into(), code: Some(0) },
            turn("refactor", "codex-default", AgentKind::Codex, "Done.", &["shell: cargo test"]),
        ];
        let (x, n) = handoff(&es, 10_000);
        assert_eq!(n, 3);
        assert!(x.contains("### User\nhi"));
        assert!(x.contains("$ ls\n```\na\nb\n```"));
        assert!(x.contains("Reply — codex-default (codex / m / (default effort))\nDone.\nActions:\n- shell: cargo test"));
        let (x, n) = handoff(&es, 120);
        assert_eq!(n, 1);
        assert!(x.starts_with("[… 2 older exchange(s) omitted]"), "{x}");
        let mut es = es;
        es.push(Entry::Turn { user: "running".into(), skill: None, reply: Reply::new() });
        assert_eq!(handoff(&es, 10_000).1, 3);
    }

    #[test]
    fn prompt_puts_skill_first() {
        let s = Skill { name: "sr-echo".into(), description: String::new(), agents: vec![AgentKind::Claude, AgentKind::Codex] };
        assert_eq!(build_prompt("go", Some(&s), AgentKind::Codex, "", 0, false), "$sr-echo go");
        assert_eq!(build_prompt("", Some(&s), AgentKind::Claude, "", 0, false), "/sr-echo");
        let p = build_prompt("go", Some(&s), AgentKind::Claude, "X", 1, true);
        assert!(p.starts_with("/sr-echo go\n\n[Miso — context]"), "{p}");
        let p = build_prompt("go", None, AgentKind::Claude, "X", 1, false);
        assert!(p.ends_with("User message:\ngo"));
    }

    #[test]
    fn routing_request_adds_recent_context() {
        assert_eq!(routing_request(&[], "hi"), "hi");
        let es = vec![turn("hi", "claude-haiku-low", AgentKind::Claude, "Hi!", &[])];
        let r = routing_request(&es, "do it");
        assert!(r.starts_with("do it\n\n---\nRouting context"));
        assert!(r.contains("- reply (claude-haiku-low): Hi!"));
    }

    #[test]
    fn routing_exchanges_keep_the_last_three_with_their_files() {
        assert!(routing_exchanges(&[]).is_empty());
        let es: Vec<Entry> = (0..4)
            .map(|i| turn(&format!("u{i}"), "c", AgentKind::Claude, &format!("r{i}"), &["edit src/a.rs", "edit src/a.rs", "shell: ls"]))
            .collect();
        let x = routing_exchanges(&es);
        assert_eq!(x.iter().map(|e| e.user.as_str()).collect::<Vec<_>>(), ["u1", "u2", "u3"]);
        assert_eq!((x[2].reply.as_str(), x[2].files.clone()), ("r3", vec!["src/a.rs".to_string()]));
        // eco keeps its own request text
        assert!(routing_request(&es, "go").contains("Routing context"));
    }

    #[test]
    fn restrict_keeps_skill_agents() {
        let mut cfg =
            Config::parse("reference = \"a\"\n[[profile]]\nid = \"a\"\nagent = \"claude\"\n[[profile]]\nid = \"b\"\nagent = \"codex\"\n")
                .unwrap();
        restrict(&mut cfg, &[AgentKind::Codex]);
        assert_eq!(cfg.reference, "b");
        assert!(!cfg.profiles[0].enabled);
    }

    #[test]
    fn work_dir_note_and_placement() {
        let tmp = std::env::temp_dir().join(format!("sr-wd-{}", std::process::id()));
        let d = ensure_work_dir(&tmp, ".miso");
        assert_eq!(d, tmp.join(".miso"));
        assert_eq!(std::fs::read_to_string(d.join(".gitignore")).unwrap().lines().last(), Some("*"));
        let _ = std::fs::remove_dir_all(&tmp);
        // a project with the former `.sr` folder and no `.miso` keeps it
        std::fs::create_dir_all(tmp.join(".sr/state")).unwrap();
        assert_eq!(ensure_work_dir(&tmp, ".miso"), tmp.join(".sr"));
        assert!(!tmp.join(".miso").exists());
        // `.miso` that only holds commands/ does not take the work folder away from `.sr`
        std::fs::create_dir_all(tmp.join(".miso/commands")).unwrap();
        assert_eq!(work_dir_path(&tmp, ".miso"), tmp.join(".sr"));
        std::fs::remove_dir_all(tmp.join(".miso")).unwrap();
        // an explicit other name is respected
        assert_eq!(ensure_work_dir(&tmp, ".work"), tmp.join(".work"));
        // once `.miso` holds its own state, it wins
        std::fs::create_dir_all(tmp.join(".miso/state")).unwrap();
        assert_eq!(ensure_work_dir(&tmp, ".miso"), tmp.join(".miso"));
        let _ = std::fs::remove_dir_all(&tmp);
        assert_eq!(with_note("/sr-echo go\n\nctx", "N", true), "/sr-echo go\n\nN\n\nctx");
        assert_eq!(with_note("/sr-echo", "N", true), "/sr-echo\n\nN");
        assert_eq!(with_note("salut", "N", false), "N\n\nsalut");
    }
}
