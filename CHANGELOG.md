# Changelog

All notable changes to Miso are listed here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[Semantic Versioning](https://semver.org/).

## [Unreleased]

### Added

- **Fusion decision table.** The class a request needs and the review a turn gets come from an ordered rule table (`src/fusion/table.toml`, `version = 1`, first match wins, each list ends with a catch-all) instead of code. Replace it with `routing.table = "<path>"` or `~/.config/miso/fusion-table.toml`; it is validated at startup (unknown tier, kind, class, pattern, field or placeholder, duplicate ids, missing catch-all) and a broken file names the file and the rule. Every decision carries the id of the rule that fired: in `/why` and `miso route`, in the plan reason, on the task (`class_rule`, `pattern_rule`) and per rule in `miso stats`. The embedded table reproduces the former behaviour; eco does not use it.
- **Fallback to one agent.** A cascade or critique that cannot be staffed (no judge or critic, no other model family, reviewers cooling down or out of quota, none able to run read-only) runs as a single pass with the reason `fallback: <reason>`, in the chat, `miso run` and `miso route`. Fallbacks and the reviewers left out are recorded on the task and counted per reason in `miso stats` (text and `--json`). A reviewer whose agent is under `min_remaining_pct` of quota is no longer used as a last resort.
- **Three critics at `max`.** `[routing.high]` and `[routing.max]` set `critics` and `max_passes` per tier (defaults: high 2 in 4, max 3 in 5; the flat `routing.critics` and `max_passes` still apply when changed). The third critic is another model of a family that is not the main's. `max_passes >= critics + 2` is checked per tier. Behaviour change: `max` now asks for up to three critics by default.
- **Quota as a cost in learning.** Within a class, fusion candidates are ordered by quality (1 - failed, suspect, undone or overridden over the last 30 days, neutral under 5 runs) times the quota left on the agent, divided by the profile's token use relative to its class; judges and critics break ties the same way. `/why` shows the scores (`rank: a 0.82 > b 0.61 (quota 35%)`). Eco never reads it.
- **`miso serve` and `miso ui` (experimental).** A Codex-compatible app-server backed by the router: `miso ui` runs the stock Codex TUI against it (isolated `CODEX_HOME`), with the tiers and profiles in its model picker, commands, file changes and `/diff`. No approvals and a single pass per turn for now (see the README).
- **Fusion routing, now the default.** Requests are routed by the class they need (`fast`, `balanced`, `frontier`), from signals read in the request (kind, scope, risk, continuation); quota is a soft constraint and the agent holding the conversation is kept when it is capable. The selector also gets the last three exchanges and may answer `review_worth`. `[routing]` configures it (`mode`, `tier`, `review_min_lines`, `review_rounds`, `max_passes`, `review_diff_chars`, `critics`, `parallel_critics`, `learn`, `headless_review`). Profiles gain `class` and `roles`, and `cost_tier` is validated; `miso doctor` shows the class.
- **Tiers `eco`, `standard`, `high`, `max`.** `/eco`, `/tier`, `/fusion` and `Ctrl-F` in the chat (shown in the status line), `--eco` and `--tier` on `miso`, `miso run`, `miso route` and `miso stats`. `eco` is the previous quota-saving routing, unchanged (pinned by a table of 20 prompts). `standard` is one pass. `high` and `max` review a turn that wrote files, which costs extra passes (more quota and time) on the turns they review.
- **Cascade and critique reviews.** In a cascade, a judge from another agent reads the diff; on a reject the draft is put back and a stronger agent takes over. In a critique, critics from other model families read it (in parallel with `parallel_critics`, verdicts merged and attributed), then the main revises. At `max`, a high-risk text answer is critiqued too. Reviewers run read-only and the working tree is checked after each pass: a reviewer that wrote has its changes undone and flagged. Passes fold into one line under the reply (`Ctrl-T` unfolds them), `/undo` undoes a reviewed turn as a whole, `/redo` brings back a rejected draft that was put back, and a message sent during a review is queued.
- **`/review [fix|revert]`** rebuilt on the same read-only verified passes: structured verdicts from other families, `fix` applies the issues, `revert` undoes stray changes.
- **`/why`** shows the tier, signals, plan, each role's choice and verdict, and the cost and duration of every pass. `miso route --tier high "<prompt>"` shows the review a prompt would get without running anything.
- **Agent health and failover.** Rate limits, login failures, crashes and timeouts put an agent on a cooldown (`health.json`) that keeps it out of every tier; `miso route` and `miso doctor` list them. In the chat, a turn that failed before writing is re-run once on another agent; if files changed, `/retry` puts them back and re-routes. `miso run` fails over only when no tool was called.
- **Headless review in `miso run`.** `--tier high|max` (or `routing.headless_review = true`) reviews the change like the chat, with progress on stderr and, when a rejected draft was put back, its snapshot and a `git restore` command. `--output-format json` prints one report on stdout; `--usage-output-file <path>` writes token and cost totals per pass. Exit codes are in `miso run --help`.
- **Desktop notifications** (`chat.notify = true`) at the end of a long or reviewed turn and on an approval request (OSC 777, `notify-send` as a fallback).
- **Dashboard Fusion panel**: pattern split, judge accept rate, escalations and the extra cost of each pattern.
- **`MISO_CONFIG`, `MISO_STATE_DIR` and `MISO_COMPANION_PIXELS`** environment variables; the `SR_*` names still work.
- `config.example.toml` documents every option, and a test parses it.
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

- **Breaking:** the default routing is now `fusion` at tier `standard`, which routes by capability. For the previous quota-saving behaviour, set `routing.mode = "eco"` (or use `--eco`, or `/eco` in a session). `high` and `max` are opt-in and cost extra review passes.
- **Breaking:** the configuration is rejected when `routing.max_passes` is less than `routing.critics + 2`, since a turn needs room for the main, every critic and a revision.
- **Breaking:** `miso run` exits with code 3 only when a review ran and actionable issues (critical or high, or a reject) remain. Without a review the codes are 0, 1 and 130.
- **Breaking:** agents now run in their own process group, which is killed as a whole on timeout or interrupt, including a grandchild that holds the pipes. A process that detaches itself with `setsid` still escapes it.
- Snapshots are anchored under `refs/miso/snapshots/` (was `refs/sr/snapshots/`). Existing snapshots stay restorable. Pruning counts both namespaces and only removes a snapshot older than 30 days that is also beyond the newest 200. A rejected draft put back is anchored under `refs/miso/drafts/` so the printed `git restore` command survives pruning and `git gc`; drafts older than 30 days are dropped (or `git update-ref -d <ref>`).
- The default working folder is `.miso` (was `.sr`). A project whose `.sr` holds the work-folder markers (`state/` or `.gitignore`) and whose `.miso` holds none keeps using `.sr` (a `.miso` that only has `commands/` does not move it); prompt commands are read from `.miso/commands` then `.sr/commands`.
- Quota readings are cached for 45 s.
- A clean exit with no end event is marked suspect by the supervisor.
- A permission level a CLI does not support now runs as the nearest stricter level, or warns when only looser ones exist. agy at `edits` now uses `--mode=accept-edits` (edits only, no commands).
- The chat module is split into focused files. No behaviour change.

### Fixed

- `/undo` waits for the end snapshot, `/redo` keeps later edits, and `/undo` no longer reverts edits made after a resume.
- A review never starts from a fresh snapshot or through a stale writer, an unchecked reviewer discards only its own verdict, and a reviewer's changes are reverted only for the files named by its own successful write tools (a call is classified by its tool name, never by a path; failed calls name nothing). A concurrent edit of yours to such a file can still be reverted: the snapshot id of the tree is printed for recovery.
- A reviewer's verdict is read from its own fenced block, not from an object quoted in the diff; availability failures are classified only from messages a CLI prints.
- The selector sends the agy prompt on stdin rather than argv.
- Snapshot trees are safe under concurrent use, and keep the index mtime so same-second rewrites are seen.
- An ACP turn is refused when the session mode for the permission level cannot be set, instead of running in the agent's default mode.
- ACP `delete` and `move` requests are no longer approved by a "don't ask again" rule given for edits.
- An interrupt sent between ACP session creation and the prompt is no longer lost.
- Picking an ACP agent's default model no longer fails when several profiles target that agent.
- A resumed conversation stays in its worktree when the state directory path contains a symlink. `/new` now says where the previous worktree's changes are.
