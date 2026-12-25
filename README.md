<div align="center">

# 🌱 Miso

**Route every coding prompt to the right CLI agent: Claude Code, Codex, or Antigravity.**

[![CI](https://github.com/jonathan-is-working/miso/actions/workflows/ci.yml/badge.svg)](https://github.com/jonathan-is-working/miso/actions/workflows/ci.yml)
[![Rust 1.88+](https://img.shields.io/badge/Rust-1.88%2B-b7410e)](#install)
[![License: MIT or Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue)](#license)

Miso is a local-first router and terminal UI, written in Rust, that picks, runs and supervises your native coding-agent subscriptions.
One conversation, three agents, and your remaining quota taken into account.

![The Miso chat: a bug fix by Claude, then a second-opinion review by Codex, with slash command completion](assets/screenshots/chat.png)

</div>

## Features

- **Stop choosing a model by hand.** Each prompt is routed to an agent, model and effort using your live remaining quotas, and `miso route "<prompt>"` shows why.
- **Switch agents without starting over.** Miso keeps the active session going and hands the context to the next agent: a short task state, the files changed and the latest exchanges.
- **Keep your working tree untouched.** `miso --worktree` runs a conversation on its own branch `miso/<id>`, which you inspect and merge with `/worktree`.
- **Watch all your quotas in one place.** `miso dash` shows Claude, Codex and Antigravity gauges, model usage, runs and routing decisions, without Miso reading any credential.

## Install

You need Linux or macOS, [Rust](https://rustup.rs) 1.88 or later, and at least one logged-in CLI (`claude`, `codex` or `agy`).

```sh
git clone https://github.com/jonathan-is-working/miso.git
cd miso
cargo install --path . --locked
mkdir -p ~/.config/miso
cp config.example.toml ~/.config/miso/config.toml
```

Edit the models and profiles in that file, then check the CLIs, models and selector:

```sh
miso doctor
```

`cargo uninstall miso` removes the program.

## Start a conversation

In any repository:

```sh
miso
```

There are three ways to work: this unified chat, an agent's own terminal UI (`miso embed`), or one-shot scripts (`miso run`). A new conversation starts with a panel: Auto, or one installed agent and its model, with the quota left. Your last choice is preselected, `/agent` reopens it and `chat.picker = false` turns it off. The chat renders Markdown live, colors diffs, asks for approvals, has `/undo` snapshots and vim keybindings.

![The dashboard of miso dash: quota gauges, model usage and recent runs](assets/screenshots/dash.png)

## Before you run it

The default is `chat.permissions = "all"`: no sandbox, nothing asked, and agents act as you. Set `read`, `edits` or `auto` to restrict them. Agents write their working files in a `.sr/` folder of the project, which git ignores.

Permission levels (`chat.permissions`: `read`, `edits`, `auto`, `all`) are enforced by each CLI, and each CLI supports only some of them (claude: all four; codex and agy: `read`, `edits`, `all`). A level an agent lacks runs as the nearest stricter one it has. If it only has looser ones, it runs as the nearest looser one and Miso warns (chat notice, `miso route`). Set `chat.strict_permissions = true` to stop routing to such an agent instead; `miso route` gives the reason. `miso doctor` prints the agent by level table (native, stricter, looser).

## Commands

| Command | Description |
| :--- | :--- |
| `miso` | Start a unified multi-agent conversation in the current directory |
| `miso --agent <agent[/model[/effort]]>` | Start on that agent and skip the start panel |
| `miso --worktree` | Run this conversation in its own git worktree |
| `miso --resume [id]` | Resume the latest (or specified) saved conversation and native sessions |
| `miso sessions [--all \| --list]` | Browse or list saved conversations across projects |
| `miso embed` | Route once, then run the selected native CLI inside an embedded terminal |
| `miso dash [--once] [--no-live]` | Open the interactive TUI dashboard (or print a text snapshot with `--once`) |
| `miso run "<prompt>"` | Headless run with automatic routing (`--profile` or `--agent/--model/--effort` to override) |
| `miso continue "<prompt>"` | Continue the current project's task natively with zero selector calls |
| `miso route "<prompt>"` | Preview routing decision and quota checks without launching an agent |
| `miso models [--refresh]` | List native models and supported reasoning efforts across all CLIs |
| `miso profiles` · `miso doctor` | Inspect configured profiles and verify installed CLIs and selector |
| `miso status` · `miso history` | Inspect the current project's task state and recent runs |

Inside `miso`, type `/help` for slash commands (`/agent`, `/worktree`, `/model`, `/lock`, `/usage`, `/review`, `/undo`, `/context`, `/compact`, `/theme`, `/companion`, `/vim`), `@` for fuzzy file completion, `$` for skills, `!` for inline shell commands, `Shift-Tab` to cycle permission modes (edits, auto, plan), `Ctrl-S` for sessions, `Ctrl-D` for the dashboard, and `Ctrl-O` to jump into the active agent's native TUI.

### Worktrees

Set `chat.worktree = "ask"` or `"always"` to use them without `--worktree`. `/worktree` shows the diff, `/worktree merge [--commit]` merges into the main tree (only if clean, conflicts are aborted), `/worktree remove [--force]` deletes it and `/worktree path` prints it. Nothing is deleted automatically, and `--resume` reopens the conversation in its worktree.

## How routing decides

Configuration lookup order: `--config <file>` → `$SR_CONFIG` → `./miso.toml` → `~/.config/miso/config.toml`. See [`config.example.toml`](config.example.toml) for profiles, permissions, sticky routing, and selector setup (CLI subscription or Anthropic/OpenAI-compatible API).

Obvious routes are resolved locally, without a selector call. Each `[[rule]]` has `contains` (case-insensitive substrings, any of them) and a `profile`; rules are checked in order and the first admissible match wins. Otherwise, if exactly one agent has at least `avoid_below_pct` (default 20) percent quota left, it is chosen. Anything else goes to the selector. `miso route` shows the reason of each decision.

## Add more agents over ACP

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

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for local checks and architecture rules.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

The PTY key encoding and `vt100` color mapping are adapted from [Agentdeck](https://github.com/alexander-matthew/agentdeck) (MIT), see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
