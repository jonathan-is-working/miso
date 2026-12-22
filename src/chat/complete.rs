//! Input completion: `/` commands, `$` skills, `@` files.
//!
//! Skills are discovered where each CLI reads them (verified 18/11/2026 in headless
//! mode): claude `.claude/skills` (+ `.claude/commands/*.md`), invoked `/name`; codex
//! `.agents/skills` and `~/.codex/skills`, invoked `$name`; agy `.agents/skills`, invoked
//! `/name`. Project and home directories both.

use crate::registry::AgentKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub struct Command {
    pub name: &'static str,
    pub args: &'static str,
    pub help: &'static str,
}

pub const COMMANDS: &[Command] = &[
    Command { name: "help", args: "", help: "commands, prefixes and shortcuts" },
    Command { name: "agent", args: "", help: "choose the agent to use (or Auto) from the start panel" },
    Command {
        name: "worktree",
        args: "[merge [--commit]|remove [--force]|path]",
        help: "this conversation's git worktree: status, merge into the main tree, remove",
    },
    Command {
        name: "model",
        args: "[profile|agent/model/effort|auto]",
        help: "pick a model from the list (or type one), or go back to automatic routing",
    },
    Command { name: "lock", args: "[agent/model|off]", help: "keep the current model (any effort) for the rest of the conversation" },
    Command { name: "models", args: "[refresh]", help: "every native model of claude, codex and agy with the efforts it accepts" },
    Command { name: "new", args: "", help: "new conversation" },
    Command { name: "clear", args: "", help: "new conversation (alias of /new)" },
    Command {
        name: "sessions",
        args: "[list|all]",
        help: "browse saved conversations: preview, search, resume (Ctrl-S); list/all: plain list",
    },
    Command { name: "resume", args: "[id]", help: "resume a saved conversation (alone: the session browser)" },
    Command { name: "usage", args: "", help: "quota left for claude, codex and agy" },
    Command { name: "status", args: "", help: "directory, permissions, selector, native sessions" },
    Command { name: "permissions", args: "[all|read|edits|auto]", help: "what agents may do without asking" },
    Command { name: "eco", args: "", help: "toggle the quota-saving routing (eco) and the last fusion tier" },
    Command { name: "tier", args: "[standard|high|max|eco]", help: "routing tier: how much review a turn gets (Ctrl-F cycles)" },
    Command { name: "fusion", args: "[standard|high|max|eco]", help: "alias of /tier" },
    Command { name: "plan", args: "", help: "plan mode on/off: agents only read and propose (Shift-Tab cycles edits → auto → plan)" },
    Command {
        name: "undo",
        args: "[all]",
        help: "put back what the last turn changed (any agent); files you edited since are kept, `all` takes them too",
    },
    Command { name: "redo", args: "", help: "cancel the last /undo" },
    Command {
        name: "retry",
        args: "",
        help: "after an agent failed (rate limit, login, crash): put its files back, then run the message on another agent",
    },
    Command {
        name: "review",
        args: "[fix|revert] [focus]",
        help: "independent review by other agents (read-only, merged); fix applies the issues, revert undoes stray changes. Not watched: ignored files, folders outside the repo",
    },
    Command { name: "ask", args: "<question>", help: "side question: quick answer from a cheap agent, kept out of the conversation" },
    Command { name: "context", args: "", help: "how full each agent's context window is" },
    Command { name: "compact", args: "[focus]", help: "summarize the last agent's session to free its context (claude, codex)" },
    Command { name: "init", args: "", help: "write AGENTS.md for this project, shared by claude, codex and agy" },
    Command { name: "add-dir", args: "[path]", help: "let the agents work in another directory too" },
    Command { name: "trust", args: "", help: "trust this folder: agents may edit it (remembered)" },
    Command { name: "rename", args: "<title>", help: "rename this conversation" },
    Command { name: "fork", args: "", help: "continue in a copy of this conversation (the original stays as it is)" },
    Command { name: "export", args: "[file]", help: "save the conversation as Markdown" },
    Command { name: "why", args: "", help: "routing details of the last message" },
    Command { name: "diff", args: "", help: "changes in the directory (git status, diff --stat)" },
    Command { name: "copy", args: "", help: "copy the last reply (clipboard via OSC 52)" },
    Command { name: "theme", args: "", help: "pick a colour theme with live preview (or /theme <name>|follow)" },
    Command {
        name: "state",
        args: "[clear]",
        help: "the task state the agents keep (<work_dir>/state/<conversation>.md, .miso by default), handed first to an agent taking over",
    },
    Command {
        name: "tools",
        args: "[compact|full]",
        help: "one summary line per group of reads, searches and commands, or every call in full",
    },
    Command { name: "spinner", args: "[on|off]", help: "Miso's verb on the working line (Watering…, Soldering…)" },
    Command {
        name: "statusline",
        args: "",
        help: "choose and order what the status line shows (or /statusline folder branch model…|reset)",
    },
    Command { name: "vim", args: "[on|off]", help: "vim keys in the input box: Normal / Insert modes (on by default)" },
    Command { name: "companion", args: "[list|on|off|pet|name <name>]", help: "Miso, the pixel-art companion at the top left" },
    Command { name: "skills", args: "", help: "available skills and the agents that have them" },
    Command { name: "native", args: "", help: "open the current agent session in its native TUI (Ctrl-O)" },
    Command { name: "history", args: "", help: "latest tasks of the project" },
    Command { name: "dashboard", args: "", help: "quota and routing dashboard (Ctrl-D)" },
    Command { name: "exit", args: "", help: "quit (Ctrl-Q)" },
    Command { name: "quit", args: "", help: "quit" },
];

pub fn command(name: &str) -> Option<&'static Command> {
    COMMANDS.iter().find(|c| c.name == name)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub agents: Vec<AgentKind>,
}

impl Skill {
    /// How `agent` invokes it at the start of a message.
    pub fn invocation(&self, agent: AgentKind) -> String {
        match agent {
            AgentKind::Codex => format!("${}", self.name),
            _ => format!("/{}", self.name),
        }
    }
}

fn home() -> PathBuf {
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default()
}

/// Frontmatter `name` / `description` of a SKILL.md (folded `>` / `|` values supported).
fn frontmatter(text: &str) -> (Option<String>, String) {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return (None, first_line(text));
    }
    let (mut name, mut desc) = (None, String::new());
    let mut in_desc = false;
    for l in lines {
        if l.trim() == "---" {
            break;
        }
        if in_desc && (l.starts_with(' ') || l.starts_with('\t')) {
            if !desc.is_empty() {
                desc.push(' ');
            }
            desc.push_str(l.trim());
            continue;
        }
        in_desc = false;
        if let Some(v) = l.strip_prefix("name:") {
            name = Some(v.trim().trim_matches(['"', '\'']).to_string());
        } else if let Some(v) = l.strip_prefix("description:") {
            let v = v.trim();
            if matches!(v, ">" | "|" | ">-" | "|-" | "") {
                in_desc = true;
            } else {
                desc = v.trim_matches(['"', '\'']).to_string();
            }
        }
    }
    (name, desc)
}

fn first_line(text: &str) -> String {
    text.lines().map(str::trim).find(|l| !l.is_empty() && *l != "---").unwrap_or("").trim_start_matches('#').trim().to_string()
}

fn add(out: &mut Vec<Skill>, name: String, description: String, agent: AgentKind) {
    if name.is_empty() || name.contains(char::is_whitespace) {
        return;
    }
    match out.iter_mut().find(|s| s.name == name) {
        Some(s) => {
            if !s.agents.contains(&agent) {
                s.agents.push(agent);
            }
            if s.description.is_empty() {
                s.description = description;
            }
        }
        None => out.push(Skill { name, description, agents: vec![agent] }),
    }
}

fn scan_skills(dir: &Path, agent: AgentKind, out: &mut Vec<Skill>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let md = e.path().join("SKILL.md");
        let Ok(text) = std::fs::read_to_string(&md) else { continue };
        let (name, desc) = frontmatter(&text);
        let name = name.unwrap_or_else(|| e.file_name().to_string_lossy().to_string());
        add(out, name, desc, agent);
    }
}

fn scan_commands(dir: &Path, agent: AgentKind, out: &mut Vec<Skill>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let p = e.path();
        if p.extension().and_then(|x| x.to_str()) != Some("md") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&p) else { continue };
        let (_, desc) = frontmatter(&text);
        let name = p.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
        add(out, name, desc, agent);
    }
}

pub fn discover_skills(root: &Path) -> Vec<Skill> {
    let h = home();
    let mut out = vec![];
    for base in [root, h.as_path()] {
        scan_skills(&base.join(".claude/skills"), AgentKind::Claude, &mut out);
        scan_commands(&base.join(".claude/commands"), AgentKind::Claude, &mut out);
        scan_skills(&base.join(".agents/skills"), AgentKind::Codex, &mut out);
        scan_skills(&base.join(".agents/skills"), AgentKind::Antigravity, &mut out);
    }
    scan_skills(&h.join(".codex/skills"), AgentKind::Codex, &mut out);
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

/// Project files for `@` (git-aware, cached a few seconds).
pub struct FileIndex {
    root: PathBuf,
    files: Vec<String>,
    at: Option<Instant>,
}

impl FileIndex {
    pub fn new(root: &Path) -> FileIndex {
        FileIndex { root: root.to_path_buf(), files: vec![], at: None }
    }

    pub fn files(&mut self) -> &[String] {
        if self.at.is_none_or(|t| t.elapsed() > Duration::from_secs(15)) {
            self.files = list_files(&self.root);
            self.at = Some(Instant::now());
        }
        &self.files
    }
}

fn list_files(root: &Path) -> Vec<String> {
    let git = std::process::Command::new("git")
        .args(["ls-files", "-co", "--exclude-standard"])
        .current_dir(root)
        .stderr(std::process::Stdio::null())
        .output();
    if let Ok(o) = git {
        if o.status.success() {
            let mut v: Vec<String> = String::from_utf8_lossy(&o.stdout).lines().map(String::from).take(50_000).collect();
            // directories too, so `@src/` works
            let mut dirs: Vec<String> = v.iter().filter_map(|f| f.rsplit_once('/').map(|(d, _)| format!("{d}/"))).collect();
            dirs.sort();
            dirs.dedup();
            v.extend(dirs);
            return v;
        }
    }
    let mut v = vec![];
    walk(root, root, 0, &mut v);
    v
}

fn walk(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 6 || out.len() > 20_000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if name.starts_with('.') || matches!(name.as_str(), "target" | "node_modules" | "dist" | "build" | "__pycache__") {
            continue;
        }
        let p = e.path();
        let rel = p.strip_prefix(root).map(|r| r.to_string_lossy().to_string()).unwrap_or(name);
        if p.is_dir() {
            out.push(format!("{rel}/"));
            walk(root, &p, depth + 1, out);
        } else {
            out.push(rel);
        }
    }
}

/// Fuzzy score (higher is better), None when `q` is not a subsequence of `cand`.
pub fn score(q: &str, cand: &str) -> Option<i64> {
    if q.is_empty() {
        return Some(0); // stable sort keeps the natural order
    }
    let ql = q.to_lowercase();
    let cl = cand.to_lowercase();
    let base = cl.rsplit('/').find(|s| !s.is_empty()).unwrap_or(&cl);
    if base.starts_with(&ql) {
        return Some(3000 - cand.len() as i64);
    }
    if let Some(i) = cl.find(&ql) {
        return Some(2000 - i as i64 - cand.len() as i64);
    }
    let mut it = cl.chars().enumerate();
    let mut gaps = 0i64;
    let mut last = None;
    for qc in ql.chars() {
        let (i, _) = it.find(|(_, c)| *c == qc)?;
        if let Some(l) = last {
            gaps += (i - l - 1) as i64;
        }
        last = Some(i);
    }
    Some(1000 - gaps * 5 - cand.len() as i64)
}

pub fn best<'a, T>(q: &str, items: &'a [T], key: impl Fn(&T) -> &str, n: usize) -> Vec<&'a T> {
    let mut v: Vec<(i64, &T)> = items.iter().filter_map(|it| score(q, key(it)).map(|s| (s, it))).collect();
    // what was typed in full comes first (`/state` before `/statusline`)
    v.sort_by_key(|a| std::cmp::Reverse((key(a.1).eq_ignore_ascii_case(q), a.0)));
    v.into_iter().take(n).map(|(_, it)| it).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frontmatter_folded() {
        let (n, d) = frontmatter("---\nname: caveman-help\ndescription: >\n  Quick card.\n  One-shot.\n---\nbody");
        assert_eq!(n.as_deref(), Some("caveman-help"));
        assert_eq!(d, "Quick card. One-shot.");
        let (n, d) = frontmatter("---\nname: \"x\"\ndescription: Test skill.\n---\n");
        assert_eq!((n.as_deref(), d.as_str()), (Some("x"), "Test skill."));
        assert_eq!(frontmatter("# Titre\ntexte").1, "Titre");
    }

    #[test]
    fn fuzzy_prefers_basename_and_contiguous() {
        let files = vec!["src/chat/mod.rs".to_string(), "src/main.rs".to_string(), "README.md".to_string()];
        let r = best("main", &files, |s| s.as_str(), 3);
        assert_eq!(r[0], "src/main.rs");
        let r = best("chmod", &files, |s| s.as_str(), 3);
        assert_eq!(r[0], "src/chat/mod.rs");
        assert!(score("zzz", "README.md").is_none());
        let cmds = vec!["statusline".to_string(), "state".to_string()];
        assert_eq!(best("state", &cmds, |s| s.as_str(), 2)[0], "state");
    }

    #[test]
    fn skill_invocation_per_agent() {
        let s = Skill { name: "sr-echo".into(), description: String::new(), agents: vec![AgentKind::Claude, AgentKind::Codex] };
        assert_eq!(s.invocation(AgentKind::Codex), "$sr-echo");
        assert_eq!(s.invocation(AgentKind::Claude), "/sr-echo");
    }
}
