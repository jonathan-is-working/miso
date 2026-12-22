<div align="center">

# 🌱 Miso

**Route every coding prompt to the right CLI agent: Claude Code, Codex, or Antigravity.**
_A local-first Rust router and terminal UI that picks, runs, and supervises your native coding-agent subscriptions._

[![CI](https://img.shields.io/github/actions/workflow/status/jonathan-is-working/miso/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=white&label=CI)](https://github.com/jonathan-is-working/miso/actions/workflows/ci.yml)
[![Rust](https://img.shields.io/badge/Rust-1.88%2B-dea584?style=for-the-badge&logo=rust&logoColor=white)](https://www.rust-lang.org/)
[![License](https://img.shields.io/badge/License-MIT%20%2F%20Apache--2.0-blue?style=for-the-badge)](#-license)
[![Platform](https://img.shields.io/badge/Platform-Linux%20%7C%20macOS-555?style=for-the-badge&logo=linux&logoColor=white)](#-quick-start)
[![PRs Welcome](https://img.shields.io/badge/PRs-welcome-brightgreen?style=for-the-badge)](CONTRIBUTING.md)

<p align="center">
  <a href="#-preview">Preview</a> •
  <a href="#-features">Features</a> •
  <a href="#-quick-start">Quick Start</a> •
  <a href="#%EF%B8%8F-commands">Commands</a> •
  <a href="#-contributing">Contributing</a> •
  <a href="#-license">License</a>
</p>

</div>

---

## 🖼️ Preview

<div align="center">

![Miso unified conversation UI](assets/screenshots/chat.png)
<sub>Unified inline chat with the Miso pixel-art companion, multi-agent routing, second-opinion <code>/review</code>, and slash completion.</sub>

<br /><br />

![Miso terminal dashboard](assets/screenshots/dash.png)
<sub><code>miso dash</code> - live quota gauges across Claude, Codex, and Antigravity, model usage, runs, and routing stats.</sub>

</div>

---

## ✨ Features

- **Three ways to work** - Use one unified chat (`miso`), jump into an agent's native terminal UI (`miso embed`), or run one-shot scripts (`miso run`).
- **Automatic model routing** - Picks the right agent and model for each prompt based on your live remaining quotas.
- **Agent picker** - A new conversation starts with a panel: Auto, or one installed agent and its model, with quota left. Your last choice is preselected, `/agent` reopens it, `chat.picker = false` turns it off.
- **Git worktree per conversation** - `chat.worktree = "ask"` or `"always"` (or `miso --worktree`) runs a new conversation on its own branch `miso/<id>` in a worktree under the state folder, so your tree stays untouched. `/worktree` shows its diff, `/worktree merge [--commit]` merges it into the main tree (only if clean, conflicts are aborted), `/worktree remove [--force]` deletes it, `/worktree path` prints it. Nothing is deleted automatically, and `--resume` reopens the conversation in its worktree.
- **Seamless handoffs** - Keeps your active session going and carries context over whenever you switch agents.
- **Rich terminal chat** - Live Markdown, colored diffs, approval prompts, `/undo` snapshots, and vim keybindings.
- **Live quota dashboard** - Track usage across Claude, Codex, and Antigravity locally without sharing credentials.

---

## 🚀 Quick Start

**Prerequisites:** Rust ≥ 1.88, Linux or macOS, and at least one logged-in CLI (`claude`, `codex`, or `agy`).

```sh
git clone https://github.com/jonathan-is-working/miso.git
cd miso
cargo install --path . --locked

mkdir -p ~/.config/miso
cp config.example.toml ~/.config/miso/config.toml   # edit models & profiles
miso doctor                                         # verify CLIs, models, selector
miso                                                # start unified chat in any repo
```

Configuration lookup order: `--config <file>` → `$MISO_CONFIG` (the older `$SR_CONFIG` still works) → `./miso.toml` → `~/.config/miso/config.toml`. See [`config.example.toml`](config.example.toml) for profiles, permissions, sticky routing, and selector setup (CLI subscription or Anthropic/OpenAI-compatible API).

Permission levels (`chat.permissions`: `read`, `edits`, `auto`, `all`) are enforced by each CLI, and each CLI supports only some of them (claude: all four; codex and agy: `read`, `edits`, `all`). A level an agent lacks runs as the nearest stricter one it has. If it only has looser ones, it runs as the nearest looser one and Miso warns (chat notice, `miso route`). Set `chat.strict_permissions = true` to stop routing to such an agent instead; `miso route` gives the reason. `miso doctor` prints the agent by level table (native, stricter, looser).

Obvious routes are resolved locally, without a selector call. Each `[[rule]]` has `contains` (case-insensitive substrings, any of them) and a `profile`; rules are checked in order and the first admissible match wins. Otherwise, if exactly one agent has at least `avoid_below_pct` (default 20) percent quota left, it is chosen. Anything else goes to the selector. `miso route` shows the reason of each decision.

---

## ⌨️ Commands

| Command | Description |
| :--- | :--- |
| `miso` | Start a unified multi-agent conversation in the current directory |
| `miso --agent <agent[/model[/effort]]>` | Start on that agent and skip the start panel |
| `miso --worktree` | Run this conversation in its own git worktree |
| `miso --resume [id]` | Resume the latest (or specified) saved conversation and native sessions |
| `miso sessions [--all \| --list]` | Browse or list saved conversations across projects |
| `miso embed` | Route once, then run the selected native CLI inside an embedded terminal |
| `miso dash [--once] [--no-live]` | Open the interactive TUI dashboard (or print a text snapshot with `--once`) |
| `miso run "<prompt>"` | Headless run with automatic routing (`--profile` or `--agent/--model/--effort` to override). With `--tier high\|max` the change is reviewed like in the chat (see [Headless and CI](#headless-and-ci)) |
| `miso continue "<prompt>"` | Continue the current project's task natively with zero selector calls |
| `miso route "<prompt>"` | Preview routing decision and quota checks without launching an agent (also lists agents cooling down) |
| `miso models [--refresh]` | List native models and supported reasoning efforts across all CLIs |
| `miso profiles` · `miso doctor` | Inspect configured profiles and verify installed CLIs and selector; clears an agent held out for a login failure once its login check passes |
| `miso status` · `miso history` | Inspect the current project's task state and recent runs |
| `miso stats [--days N] [--json] [--project]` | What the local history says about the routing: per profile (success, median duration, cost, undo and override rates), per review pattern (accept rate, escalations, extra cost) and per kind of request. Local data only |
| `miso stats --reset [--yes]` | Forget the history the learning reads (asks first; a copy stays in `tasks.json.bak`; the latest task of each project is kept for `miso continue`) |

An agent that hits a rate limit, a login failure or crashes is kept out of the routing for a while (`health.json` in the state directory, next to `tasks.json`). In the chat, if it fails before touching any file, the same message is re-run once on another agent; if files changed, miso leaves them and offers `/retry` (puts the failed attempt's files back, keeps your own edits, then re-routes). `miso run` does the same failover only when the agent called no tool.

Inside `miso`, type `/help` for slash commands (`/agent`, `/worktree`, `/model`, `/lock`, `/usage`, `/review`, `/undo`, `/retry`, `/context`, `/compact`, `/theme`, `/companion`, `/vim`), `@` for fuzzy file completion, `$` for skills, `!` for inline shell commands, `Shift-Tab` to cycle permission modes, `Ctrl-S` for sessions, `Ctrl-D` for the dashboard, and `Ctrl-O` to jump into the active agent's native TUI.

### Headless and CI

`miso run` can review its own work without a terminal. The review is opt-in, because it costs quota and can put files back: it runs with `miso run --tier high "..."` (or `max`) on the command line, or with `[routing] headless_review = true`. A configured `tier = "high"` alone routes accordingly but does not review `miso run` (a note on stderr says so). A run that wrote files in a git repository is read by a judge (cascade) or by critics (critique, in parallel when `routing.parallel_critics` is on), then escalated to a stronger agent or revised, exactly as in the chat. Reviewers run read-only and miso checks the working tree afterwards. Outside a git repository there is nothing to read the change from: no review, with a note. Progress goes to stderr (`◆ judge codex-mid: revise · 2 issues`), the agent's text to stdout. Each pass is recorded in `tasks.json` with its role and verdict. When a rejected draft is put back, miso prints its snapshot id and a ready `git restore --source <snapshot> -- <files>` command on stderr (also in the json report as `draft_snapshot`), whatever happened to the escalation that followed.

| Flag | Effect |
|---|---|
| `--output-format text\|json` | `text` (default) streams the agent's output. `json` prints one object on stdout at the end and sends everything else to stderr: `tier`, `pattern`, `plan` (`main`, `judge`, `escalate`, `critics`), `passes` (`role`, `profile`, `status`, `verdict`, `issues`, `usage`, `duration_ms`), `final_text`, `changed_files`, `notes`, `draft_snapshot` (`start`, `end`, `files`, or null) |
| `--usage-output-file <path>` | Write the token and cost totals, then those of each pass, as JSON |

Exit codes, for CI:

| Code | Meaning |
|---|---|
| `0` | Finished: accepted, nothing to review, or only remarks (nit, low, medium) that nobody acts on |
| `1` | The main run failed |
| `3` | Only when a review ran. Actionable issues remain: a critical or high issue, or a reject, that no revision or escalation fixed (it failed, or no agent was available) |
| `130` | Interrupted (Ctrl-C) |

```sh
miso run --tier high --output-format json --usage-output-file usage.json "fix the flaky test" > result.json || echo "exit $?"
```

---

## 🔌 ACP agents

Any agent that speaks the [Agent Client Protocol](https://agentclientprotocol.com) (JSON-RPC over stdio) can be added from the configuration, without a parser of its own. Declare it with `[[acp]]` and point a profile at it with `agent = "acp:<name>"`:

```toml
[[acp]]
name = "agy"
command = ["agy", "acp"]                       # argv, never a shell string
modes = { read = "plan", edits = "accept-edits", auto = "auto" }   # optional: level -> session mode

[[profile]]
id = "agy-acp"
agent = "acp:agy"
model = "gemini-4-neon-high"                   # optional: a model id the agent advertises
```

- `miso run --agent acp:agy "..."`, routing and the conversation use it like the other agents. `miso doctor` and `miso models` start each ACP agent, ask what it supports and list its models and modes (no prompt, no quota).
- Miso declares no filesystem and no terminal capability: the agent uses its own tools. Text, tool calls, plans and token usage are streamed; `Esc` sends `session/cancel`; a conversation resumes with `session/load` when the agent advertises `loadSession`.
- Permissions are honest: only the levels with a configured `modes` entry (plus `all`) count as enforced by the agent; for the others miso warns. Permission requests go to the approval panel in the conversation. In `miso run` they are answered by the `permissions` level: `read` grants reads and searches, `edits` and `auto` add edits, `all` grants everything. Anything else is refused and reported.
- Checked with `agy acp`. `gemini --acp` 0.67.0 starts and initializes, but its session is refused by Google for personal accounts, which `miso doctor` reports.
- Not supported yet: steering a running turn, and file or terminal requests from the agent.

---

## 🤝 Contributing

Issues and pull requests are welcome! See [CONTRIBUTING.md](CONTRIBUTING.md) for local verification checks and architectural guidelines.

---

## 📜 License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

| Component | License | Reference |
| :--- | :--- | :--- |
| PTY key encoding & `vt100` color mapping (adapted from [Agentdeck](https://github.com/alexander-matthew/agentdeck)) | MIT | [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md) |

<div align="center">
  <sub>Runs locally on Linux and macOS with your existing CLI subscriptions.</sub>
</div>
