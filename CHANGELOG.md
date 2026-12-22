# Changelog

All notable changes to Miso are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- **Adaptive gating (`routing.learn`, on by default).** From the last 30 days of local history, with at least 10 samples: a review is skipped when the judge accepted more than 90% of similar turns (same kind of request, same class of main), and a profile that failed or was undone in more than 30% of its runs is dropped when another of its class is available, or ranked after the others. Fusion tiers only; eco is unchanged. Each decision says why in `/why`.
- **`miso stats`.** Per profile, per review pattern and per kind of request, from the local task history (`--days`, `--json`, `--project`). Tasks and runs now also record the tier, pattern, kind of request, the role and verdict of each pass, and two implicit signals: a turn undone with `/undo` within the next 2 user turns, and a turn whose agent or model the user switched by hand before sending anything else. Nothing leaves the machine.
- **`miso stats --reset`.** Forgets the task history the learning reads, after a y/N question (`--yes` skips it) and a copy in `tasks.json.bak`. The latest task of each project stays so `miso continue` still works. The history is local; there is no network telemetry.
- **Agent picker at startup.** A new conversation opens on a panel: "Auto" (the router picks per message) or one installed agent, with its models and remaining quota. The last choice is remembered per project. `/agent` reopens it, `miso --agent <a>[/<model>[/<effort>]]` skips it, `chat.picker = false` turns it off.
- **ACP agents.** Any agent that speaks the Agent Client Protocol can be added with `[[acp]]` (`name`, `command`, `env`, `modes`) and targeted with `agent = "acp:<name>"`. Works in `miso run`, `miso continue` (session resume), the chat, the picker, `/model`, `miso models` and `miso doctor`. Tested with `agy acp`.
- **Git worktree per conversation.** `chat.worktree = "ask" | "always"` or `miso --worktree` runs a conversation on its own `miso/<id>` branch. `/worktree` shows its diff; `/worktree merge [--commit]`, `remove [--force]` and `path` manage it. Nothing is deleted automatically, and `--resume` reopens the conversation in its worktree.
- **Local routing before the selector LLM.** `[[rule]]` entries (`contains`, `profile`) route matching prompts directly, and an agent that is the only one above `avoid_below_pct` (default 20) is picked without an LLM call. Every decision shows its reason in `miso route`.
- **Capabilities per adapter.** Each CLI declares what it supports (live approvals, steer, interrupt, images, compact, resume, session id choice), and the chat reads that instead of the agent's name.
- **`strict_permissions`.** When true, an agent that would run looser than `chat.permissions` is left out of routing. `miso doctor` shows an agent by permission level table.
- Replay tests on recorded, scrubbed outputs of claude, codex, agy and ACP agents (`tests/fixtures/`).
- `rustfmt.toml`, so `cargo fmt --check` passes.

### Changed

- A permission level a CLI does not support now runs as the nearest stricter level, or warns when only looser ones exist. agy at `edits` now uses `--mode=accept-edits` (edits only, no commands).
- The chat module is split into focused files. No behaviour change.

### Fixed

- An ACP turn is refused when the session mode for the permission level cannot be set, instead of running in the agent's default mode.
- ACP `delete` and `move` requests are no longer approved by a "don't ask again" rule given for edits.
- An interrupt sent between ACP session creation and the prompt is no longer lost.
- Picking an ACP agent's default model no longer fails when several profiles target that agent.
- A resumed conversation stays in its worktree when the state directory path contains a symlink. `/new` now says where the previous worktree's changes are.
