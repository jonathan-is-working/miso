# Using Miso

## Start a conversation

In any repository:

```sh
miso
```

There are three ways to work: this unified chat, an agent's own terminal UI (`miso embed`), or one-shot scripts (`miso run`). A new conversation starts with a panel: Auto, or one installed agent and its model, with the quota left. Your last choice is preselected, `/agent` reopens it and `chat.picker = false` turns it off. The chat renders Markdown live, colors diffs, asks for approvals, has `/undo` snapshots and vim keybindings.

![The dashboard of miso dash: quota gauges, model usage and recent runs](../assets/screenshots/dash.png)

`miso dash` shows Claude, Codex and Antigravity gauges, model usage, runs and routing decisions, without Miso reading any credential. `miso route "<prompt>"` shows why a prompt would go to an agent. `cargo uninstall miso` removes the program.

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

`miso --worktree` runs a conversation on its own branch `miso/<id>`, which you inspect and merge with `/worktree`. Set `chat.worktree = "ask"` or `"always"` to use them without `--worktree`. `/worktree` shows the diff, `/worktree merge [--commit]` merges into the main tree (only if clean, conflicts are aborted), `/worktree remove [--force]` deletes it and `/worktree path` prints it. Nothing is deleted automatically, and `--resume` reopens the conversation in its worktree.
