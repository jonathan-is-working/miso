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

![Miso terminal dashboard](assets/screenshots/dash.png)
<sub><code>miso dash</code> - live quota gauges across Claude, Codex, and Antigravity, model usage, runs, and routing stats.</sub>

</div>

---

## ✨ Features

- **Three ways to work** - Use the Codex terminal UI backed by Miso (`miso`), jump into an agent's native terminal UI (`miso embed`), or run one-shot scripts (`miso run`).
- **Automatic model routing** - Picks the right agent and model for each prompt based on your live remaining quotas.
- **Fusion routing (default)** - Routes by capability first: each request gets the cheapest agent class (`fast`, `balanced`, `frontier`, set per profile) that fits it, and the agent already holding the conversation is kept when it is capable (continuity: no selector call, it delegates to its own native subagents; it is left only for quota, failure or a class it cannot reach, see `[routing] continuity` and the `continuity_rule` table). `miso route` and `/why` say why. `routing.mode = "eco"` (or `--eco`, `/eco`) brings back the quota-saving routing: one pass, the cheapest capable configuration.
- **Review tiers** - `standard` (default) is a single pass. `high` and `max` review a turn that wrote files, with **read-only verified reviewers**: a *cascade* (a judge from another agent reads the diff, then a stronger agent takes over or the main revises) or a *critique* (critics from other model families, in parallel, whose findings are merged). Reviewers run in read-only mode and Miso snapshots the tree around them: if one writes anyway, the files named by its own successful write tools are put back and flagged (a concurrent edit of yours to such a file can still be reverted; the snapshot id is printed so you can recover it). A rejected draft is put back. At `max`, a high-risk text answer is critiqued too. The class a request needs and the review a turn gets come from an editable rule table (`routing.table`, or `~/.config/miso/fusion-table.toml`; the embedded one is `src/fusion/table.toml`), and every decision names its rule. A review that cannot be staffed falls back to one agent with `fallback: <reason>`; `max` can use up to three critics (`[routing.max]`); `miso stats` counts rules, fallbacks and skipped reviewers. **Cost:** each review is extra passes, so more quota and more time on the turns that get one (`routing.review_min_lines` and `routing.max_passes` bound it, and `routing.learn` skips reviews a judge nearly always accepts). Pick the tier in the model picker (`miso · standard | high | max | eco`), with `--tier` / `--eco`, or in `[routing]`.
- **Agent health and failover** - An agent that hits a rate limit, a login failure, a crash or a timeout is kept out of routing for a while; `miso route` and `miso doctor` list the ones cooling down. A failed turn is re-run on another agent when nothing was written.
- **Local learning, no telemetry** - `miso stats` shows, from your own history only, how each profile and review pattern performed.
- **Seamless handoffs** - Keeps your active session going and carries context over whenever you switch agents.
- **The Codex terminal UI** - `miso` runs the stock Codex TUI against Miso's own app-server: live Markdown, diffs, `/diff`, the model picker and the resume picker.
- **Live quota dashboard** - Track usage across Claude, Codex, and Antigravity locally without sharing credentials.

---

## 🚀 Quick Start

**Prerequisites:** Rust ≥ 1.88, Linux or macOS, the `codex` CLI (0.179, it draws the interface), and at least one logged-in CLI (`claude`, `codex`, or `agy`).

```sh
git clone https://github.com/jonathan-is-working/miso.git
cd miso
cargo install --path . --locked

mkdir -p ~/.config/miso
cp config.example.toml ~/.config/miso/config.toml   # edit models & profiles
miso doctor                                         # verify CLIs, models, selector
miso                                                # the Codex UI, routed by Miso, in any repo
```

Configuration lookup order: `--config <file>` → `$MISO_CONFIG` (the older `$SR_CONFIG` still works) → `./miso.toml` → `~/.config/miso/config.toml`. A `./miso.toml` found in a project chooses models and routing only, since anyone can put that file in a repository. It adjusts the model, effort or class of your own profiles, or just names them in `reference` and rules; it cannot add a profile nor enable one you disabled. `[cli]`, `[[acp]]`, `[selector]`, `[native_router]`, `[ui]`, `routing.table`, a profile's `extra_args` and `mode`, and looser permissions are taken from your own file instead. Miso warns about what it ignored. Name it with `--config` (after the sub-command) to trust it whole. See [`config.example.toml`](config.example.toml) for profiles, permissions, sticky routing, and selector setup (CLI subscription or Anthropic/OpenAI-compatible API).

Permission levels (`chat.permissions`: `read`, `edits`, `auto`, `all`, and `ask` below) are enforced by each CLI, and each CLI supports only some of them (claude: all four; codex and agy: `read`, `edits`, `all`). A level an agent lacks runs as the nearest stricter one it has. If it only has looser ones, it runs as the nearest looser one and Miso warns (`miso route`). Set `chat.strict_permissions = true` to stop routing to such an agent instead; `miso route` gives the reason. `miso doctor` prints the agent by level table (native, stricter, looser).

**Approvals.** With `chat.permissions = "ask"`, the TUI shows the Codex approval panel when Claude or Codex needs permission: accept once (`y`), accept for the session (`a`: same command or same file, in this thread, until you quit), decline (`d`: the agent carries on without it) or cancel (`Esc`: the turn stops). For a file change the panel has no decline: refusing stops the turn. Anything else, closing the TUI included, is a refusal, and nothing is ever approved by waiting. Claude asks for what your own Claude settings do not already allow. If the project's `.claude` files hold hooks, or settings that can run commands, Claude is started without the project's settings (a hook could say yes in your place) and Miso says so; its project instructions may not be loaded then. Codex works in its `workspace-write` sandbox and only asks to leave it (network, protected paths), so edits inside the project are not asked about. Antigravity cannot ask: it runs as `edits`, with a warning. Review passes stay read-only and never ask. `ask` is for the TUI: there is nobody to answer `miso run`.

When an agent takes a conversation over, it is told the turns it did not see, as much as its context has room for: up to about 16 000 tokens, less when its own session is already large (a quarter of its window stays free). An agent that comes back is only told what it missed. Set `chat.context_chars` to anything but its default (24000) for a fixed limit in characters; 0 turns the handoff off. Well-known secret shapes are masked. If something had to be left out or shortened, a complete record is written to `<state>/serve/threads/<id>.md`, readable by you only, and the agent is told where it is.

The other `[chat]` keys (`work_dir`, `picker`, `notify`, `add_dirs`, `state_file`, `codex_app_server`, `network` and the like) belonged to the former built-in chat: they are still accepted, so existing configurations load, but they are ignored. `MISO_CONFIG` and `MISO_STATE_DIR` choose the configuration file and the state folder (the former `SR_CONFIG` and `SR_STATE_DIR` still work).

Obvious routes are resolved locally, without a selector call. Each `[[rule]]` has `contains` (case-insensitive substrings, any of them) and a `profile`; rules are checked in order and the first admissible match wins. Otherwise, if exactly one agent has at least `avoid_below_pct` (default 20) percent quota left, it is chosen. Anything else goes to the selector. `miso route` shows the reason of each decision.

---

## ⌨️ Commands

| Command | Description |
| :--- | :--- |
| `miso ["<prompt>"]` · `miso ui [-- <codex args>]` | The Codex terminal UI backed by Miso, in the current directory (an optional prompt is the first message) |
| `miso resume [id]` (or `miso --resume [id]`) · `miso sessions` | `codex resume`: the latest (or the given) Codex session · the session picker |
| `miso --worktree[=NAME]` · `miso run --worktree[=NAME]` · `miso worktree` | Work in a git worktree of its own, then list, diff, merge, remove it or open a pull request (see [Worktrees](#worktrees)) |
| `miso serve` | Only the app-server, for any Codex TUI (see [Codex UI front-end](#%EF%B8%8F-codex-ui-front-end)) |
| `miso attach [--thread ID] [--list [--json]] [--exit-on-end] [<agent-id>\|main]` | Follow one agent of a served thread live, read-only (see [Following an agent](#following-an-agent)) |
| `miso embed` | Route once, then run the selected native CLI inside an embedded terminal |
| `miso view <path>[:N]` | Full-screen viewer for a PDF, picture (SVG, GIF, WebP, HEIC...), markdown, CSV/TSV, source file or folder, in [kitty](#kitty-integration) |
| `miso diff [--staged] [<path>...]` | Uncommitted changes side by side in nvim, file by file |
| `miso kitty-setup [--dry-run]` | Write the kitty config the two above and the drop-down terminal use (with backups) |
| `miso dash [--once] [--no-live]` | Open the interactive TUI dashboard (or print a text snapshot with `--once`) |
| `miso --tier <standard\|high\|max\|eco>` · `miso --eco` | Start at that routing tier for this invocation, whatever `[routing]` says |
| `miso run "<prompt>"` | Headless run with automatic routing (`--profile` or `--agent/--model/--effort` to override). With `--tier high\|max` the change is reviewed, and `--output-format json` / `--usage-output-file` give a machine-readable result (see [Headless and CI](#headless-and-ci)) |
| `miso continue "<prompt>"` | Continue the current project's task natively with zero selector calls |
| `miso route [--tier T \| --eco] "<prompt>"` | Preview routing decision and quota checks without launching an agent (also lists agents cooling down). With a review tier it also shows the review the prompt would get: pattern and roles |
| `miso models [--refresh]` | List native models and supported reasoning efforts across all CLIs |
| `miso refresh-models` | Re-read the models of every CLI (and refresh the native model router's files); `/refresh-models` in the TUI |
| `miso profiles` · `miso doctor` | Inspect configured profiles and verify installed CLIs and selector; clears an agent held out for a login failure once its login check passes |
| `miso status` · `miso history` | Inspect the current project's task state and recent runs |
| `miso stats [--days N] [--json] [--project]` | What the local history says about the routing: per profile (success, median duration, cost, undo and override rates), per review pattern (accept rate, escalations, extra cost) and per kind of request. Local data only |
| `miso stats --reset [--yes]` | Forget the history the learning reads (asks first; a copy stays in `tasks.json.bak`; the latest task of each project is kept for `miso continue`) |

An agent that hits a rate limit, a login failure or crashes is kept out of the routing for a while (`health.json` in the state directory, next to `tasks.json`). `miso run` re-runs a failed message on another agent only when the agent called no tool. In the TUI, a message whose agent is out of quota, logged out or crashes goes on its own to the next agent, with the conversation, as long as nothing was changed (it had only read files, and started no subagent) and the model was not picked by hand. If it had started to work, Miso stops there and says so: "continue" hands the conversation and the list of changed files to another agent.

### Worktrees

A conversation can have its own folder and branch (`miso/<name>`), shared by every agent it moves between, so that several of them work on one repository without stepping on each other.

```sh
miso --worktree                             # each new conversation gets one ([chat] worktree = "always" makes it the default)
miso --worktree=fix-login                   # create or reopen a named one
miso run --worktree "..."                   # hand a task off in isolation

miso worktree                               # list
miso worktree diff <name>
miso worktree merge <name> --commit "..."   # into the branch it started from; a conflict merges nothing
miso worktree pr <name> --fill              # push and open a pull request with gh; asks first
miso worktree remove <name>                 # refuses to lose uncommitted or unmerged work without --force
```

A worktree starts from HEAD: the uncommitted changes of your checkout are not in it, and Miso says how many there are. The git-ignored files named in `.worktreeinclude` (such as `.env`; one path per line, `*` within a component) are copied. One made for a conversation that never had a message is removed on its own; the others stay until you remove them. Removing one also deletes its git-ignored files, such as build output. While an agent works in one, it is neither removed nor merged. Merging needs git 2.38 or later. They live in Miso's state folder, and `miso resume` and `miso attach` find their conversations from the repository. Codex at the level `edits` probably cannot commit from inside a worktree, since the git data is in the main repository: `miso worktree merge --commit` does it for it.

### Fusion tiers

| Tier | Passes | Use it for |
| :--- | :--- | :--- |
| `eco` | One, on the cheapest capable configuration | Saving quota; the behaviour of earlier versions |
| `standard` (default) | One, on the cheapest sufficient class | Everyday work |
| `high` | Main on at least a `balanced` class, then a review when the change is worth it (`review_min_lines` written lines, a high-risk request, 3 or more files, or the selector's call) | Changes you want read by another agent |
| `max` | Main on a `frontier` class, every written change reviewed, plus a critique of high-risk text answers | Risky code (auth, migrations, concurrency, `unsafe`) |

A review is a **cascade** when the main is below the top class (a judge from another agent reads the diff; if it rejects, the draft is put back and a stronger agent takes over) and a **critique** when the main is already top class (critics from other model families read the diff, in parallel by default, and the main revises). A reviewer is always from another **model vendor** than the author: Claude served by Antigravity never reviews Claude Code. When a reviewer asks for a revision, issues of medium severity and up are fixed; when it accepts, only high and critical ones are. Smaller remarks are shown, not acted on.

Each answer in the Codex UI opens with a line (`◆ fusion·high · cascade · codex-mini → judge claude-sonnet ✓ accept`) saying which agent took it and how a review went. `miso route` shows the tier, the signals read from the request, the plan and each role's choice without running anything. The slash commands, key bindings and panels of the Codex UI are the Codex ones: see its `/help`.

### Headless and CI

`miso run` can review its own work without a terminal. The review is opt-in, because it costs quota and can put files back: it runs with `miso run --tier high "..."` (or `max`) on the command line, or with `[routing] headless_review = true`. A configured `tier = "high"` alone routes accordingly but does not review `miso run` (a note on stderr says so). A run that wrote files in a git repository is read by a judge (cascade) or by critics (critique, in parallel when `routing.parallel_critics` is on), then escalated to a stronger agent or revised, exactly as in the Codex UI. Reviewers run read-only and miso checks the working tree afterwards. Outside a git repository there is nothing to read the change from: no review, with a note. Progress goes to stderr (`◆ judge codex-mid: revise · 2 issues`), the agent's text to stdout. Each pass is recorded in `tasks.json` with its role and verdict. When a rejected draft is put back, miso prints its snapshot id and a ready `git restore --source <snapshot> -- <files>` command on stderr (also in the json report as `draft_snapshot`), whatever happened to the escalation that followed.

| Flag | Effect |
|---|---|
| `--output-format text\|json` | `text` (default) streams the agent's output. `json` prints one object on stdout at the end and sends everything else to stderr: `tier`, `pattern`, `plan` (`main`, `judge`, `escalate`, `critics`), `passes` (`role`, `profile`, `status`, `verdict`, `issues`, `usage`, `duration_ms`), `final_text`, `changed_files`, `notes`, `draft_snapshot` (`start`, `end`, `files`, or null) |
| `--usage-output-file <path>` | Write the token and cost totals, then those of each pass, as JSON |

Exit codes, for CI:

| Code | Meaning |
|---|---|
| `0` | Finished: accepted, nothing to review, or only remarks that nobody acts on (nit and low, or medium beside an accept) |
| `1` | The main run failed |
| `3` | Only when a review ran. Actionable issues remain: a critical or high issue, a medium one with a request for a revision, or a reject, that no revision or escalation fixed (it failed, or no agent was available) |
| `130` | Interrupted (Ctrl-C) |

```sh
miso run --tier high --output-format json --usage-output-file usage.json "fix the flaky test" > result.json || echo "exit $?"
```

---

## kitty integration

Miso uses [kitty](https://sw.kovidgoyal.net/kitty/) features to keep a whole workflow in the terminal. Everything degrades to plain text or `git` elsewhere.

**`miso view <path>[:N]`** is a full-screen viewer (`q` / `Esc` quits, `y` copies the path, `/` searches text, `:N` jumps).

| Kind | What you get | Keys |
| :--- | :--- | :--- |
| PDF | pages rendered by `pdftoppm` (poppler) and drawn with the kitty graphics protocol; cached under the state directory by path and modification time | `j`/`k` or `PgDn`/`PgUp` page, `g`/`G` first/last, `:N` page, `/` text search (`pdftotext`, page by page) then `n`/`N` to the next/previous page with a match (`match 2/5 · page 7`), `+` fit width (then `j`/`k` scroll), `-` fit page |
| Pictures | PNG as is; JPEG, SVG, WebP, HEIC... converted by ImageMagick (`magick`) | `+` / `-` zoom; an animated GIF plays in a loop (kitty animation protocol; a GIF over 300 frames shows its first frame) |
| Markdown | headings, lists, quotes, code blocks, links and emphasis, wrapped to the width; tables as aligned tables like CSV | `j`/`k`, `/`, `n`/`N` |
| CSV / TSV | aligned table with a pinned header and row numbers | `h`/`l` scroll columns |
| Source and text | line numbers; `file:12` or `file#L12` opens at that line | `h`/`l` scroll sideways |
| Folders | list; `Enter` opens, `Backspace` goes up | `j`/`k` |

Outside kitty, PDFs and pictures print a notice naming the export command; text, tables and folders still work, and a pipe (`miso view notes.md | less`) gets plain text.

**Export, for scripts and the TUI.** `miso view --export-pages doc.pdf --dir out [--first N --last M] [--width PX]` writes one PNG per page and prints one absolute path per line (cached: an unchanged PDF is not rendered again). `miso view --export logo.svg --dir out` converts a picture to PNG and prints its path.

**`miso diff [--staged] [<path>...]`**, or `/diff` in the chat (kitty), opens the uncommitted changes in nvim (0.12 or later, its own `DiffTool`): HEAD on the left, your files on the right, the list of the files below; untracked files, deletions and renames included. `Tab` and `Shift-Tab` go to the next and the previous file, `Enter` opens the one under the cursor in the list, `]c` and `[c` go from change to change, `q` quits. The right side is the real file: edit it and `:w`. Removed lines have a light red under them and `-` in the margin, added ones a light green and `+`, with a stronger tint under the words that changed; the code keeps the colours of your theme. With `--staged` it is a copy of the index. Your nvim configuration is loaded and not modified. Without a recent nvim it runs `git diff` through git's pager; outside kitty, `/diff` shows the diff in the chat. `--dir <folder>` names the repository, `--list` only prints the names of the changed files.

**`miso kitty-setup [--dry-run]`** writes into the kitty config folder (`$KITTY_CONFIG_DIRECTORY`, else `~/.config/kitty`), after a timestamped `.bak-` copy of any file it changes, and does nothing when run again:

- `open-actions.conf`: a managed block, first match wins. PDFs and pictures open in `miso view` (a `#3` fragment, from the caption of a page shown in the transcript, opens it at that page); markdown and tables open in `miso view` at the line of a `#12` or `#L12` fragment; any other `file://` link with a `#12` or `#L12` fragment (what a clicked `src/main.rs:42` becomes) opens in `nvim +42` in an overlay. Put your own entries after it.
- `kitty.conf`: only the lines not set yet, `allow_remote_control socket-only`, `listen_on unix:@kitty` (needed by tools that drive kitty windows; the trade-off is explained in the output: any process of yours on the machine can then control kitty) and a `ctrl+shift+p>n` mapping that opens `path:line` hits in nvim.
- `miso-quick.sh`: `kitten quick-access-terminal --detach --instance-group miso -o edge=top -o lines=30 miso`, a drop-down Miso toggled by running it again. The output prints the `gsettings` commands that bind it to a global shortcut on GNOME; they are not run.

Reload with `ctrl+shift+F5` or restart kitty.

---

## 🖥️ Codex UI front-end

`miso serve` is a Codex-compatible app-server backed by Miso's router, so the stock Codex TUI can be Miso's front-end: the TUI draws the conversation, Miso routes each turn and the `claude` / `codex` / `agy` CLIs run it.

```sh
miso                          # same as `miso ui`: serve on a free loopback port, then run `codex --remote` against it
miso ui -- --no-alt-screen    # extra arguments go to codex
miso serve --listen ws://127.0.0.1:0   # only the server (port 0: a free port, printed at start)
MISO_TOKEN=<token> codex --remote ws://127.0.0.1:PORT --remote-auth-token-env MISO_TOKEN   # any Codex TUI (0.179); `miso serve` prints the line
```

- The TUI runs with its own `CODEX_HOME` (`~/.miso/codex-home`, `MISO_CODEX_HOME` to change it): your `~/.codex` is never read or written. `MISO_CODEX_BIN` points to another TUI executable (see Miso TUI below).
- The model picker lists `miso · standard | high | max | eco` (the tier, Miso picks the agent) and each enabled profile (a manual choice). The status line shows at its far right which model took the turn (`Miso → GPT-6.2-Sol · low`; the reason is in the serve debug log); a thread keeps one native session per agent, so follow-ups resume.
- Commands, file changes, plans, token usage, `/diff` and interrupt (Esc) are translated from the agents' events.
- **Fusion in the TUI.** With the model `miso · high` or `miso · max` (or `[routing] tier = "high"|"max"`, the default model of the picker), a turn that wrote files in a git repository is reviewed like `miso run --tier high`: the main pass streams as usual, then the plan (`◆ fusion·high · cascade — ... · judge a, escalate b`), each judge or critic as one dim line (`◇ judge codex-default: revise · 2 issues (high)` and its issues), an escalation or revision under a header (`◆ escalate claude-sonnet`) that streams like a normal pass, a line when a rejected draft was put back (with its snapshot and `git restore` command) and a final summary (`◆ fusion·high · cascade · main → judge x reject (2 issues) → draft put back → escalated to y`). Reviewers run read-only and the working tree is checked after each pass. Esc stops the whole chain. A profile picked by hand is a single pass. Every pass is recorded in `tasks.json` (role, verdict, tier, `chain_id`), so `miso stats` and learning include served turns.
- **Messages while a turn runs.** Send a message while the agent works (Enter in the composer): it is delivered to the agent, shown as a user message where the agent took it in, and survives a resume. Claude Code and Codex take it live; the others hold it until the turn ends.

  | Agent | A message sent during a turn |
  | :--- | :--- |
  | Claude Code | Written to its stdin (`--input-format stream-json`, messages echoed back with `--replay-user-messages`); it takes the message at its next tool boundary, so a long command finishes first. Images work as for a prompt (their paths). |
  | Codex | `turn/steer` of `codex app-server`, which runs served turns (`[chat] codex_app_server = true`, the default; `codex exec` is the automatic fallback when the server cannot start or does not answer, for review passes, for a profile with arguments other than `-c`, and when `CODEX_API_KEY` is the only login). The message is injected at once, even while a command runs. Your login and `config.toml` are read as before, never written. |
  | Antigravity (and any agent that takes no input mid-turn) | Queued by the UI ("will be sent when the turn ends") and sent as the next turn, in order. |
  | A review pass (judge, critic, escalate) | Queued for the next turn, so a reviewer never reads it; the main pass of a fusion turn takes it. |

  A Claude turn is over once its `result` came and every message was echoed back and no background subagent works; a message that arrives after the last tool boundary becomes a further turn of the same stdin, so the turn never ends early and never hangs (it waits 20 s for an echo that does not come, then closes the stdin; a background subagent keeps the stdin open for as long as it works, up to 30 min of silence, because a closed stdin makes claude drop its background work after 10 min and exit as if done; Esc ends it). Every message carries its own id (`uuid` for claude, `clientUserMessageId` for codex) and its echo is matched by it, in any order, so a `/command` or a custom command is found too; messages go to codex one after the other. A message whose delivery got no answer is reported as possibly delivered, not as lost. Esc stops the agent and its children; a message it had not taken in is not shown as sent (the UI keeps it), and one the agent died before taking in is written back into the conversation. Only the main thread's notifications count for codex: a subagent's own turns never end or speak for the turn. A subagent is not messaged by Miso: the main agent decides whether to pass the message on.
- **Images.** A pasted or attached image (also several, one without text, in a message sent while a turn runs) is read when the message arrives and handed to the agent: claude gets a base64 image block on its stream-json input, codex a `localImage` input item (`-i` when it runs through `codex exec`), and Antigravity the path of Miso's copy, which it opens with its own file tool. The agent is never given access to the file's folder, and Miso's own copy is removed when the turn ends. PNG, JPEG, GIF and WebP are sent as they are; anything else is converted, and an image over about 3.7 MB is shrunk, when ImageMagick is installed (otherwise it is reported in the conversation and the words still go). Reviewers read the request as words and are told an image went with it; remote image URLs are not fetched.
- **Pictures in the transcript (Miso TUI, kitty).** An image pasted in the draft shows as a framed card at the right, just above the prompt; once sent, the images of a message are framed cards side by side. The pictures an agent reads (Claude Code, and Codex through its app-server) are framed cards too, side by side when it reads several in a row, and so are the first three pages it asked for of a PDF (needs `pdftoppm`). The border lights up under the pointer. Several pictures share one line, with each name (or PDF page) on its card. Click a picture to enlarge it, click again or press `Esc` to reduce it, `←` and `→` for the other pictures.
- **Usage.** The status line of the isolated home shows `5h NN% left` and `weekly NN% left` from the quota of the agent that holds the thread (before any turn: the reference profile's agent): claude's 5 h and weekly windows, codex's primary and secondary, agy's buckets. `account/rateLimits/read` answers from Miso's readings and `account/rateLimits/updated` is pushed after every turn, with the exact reset times the agent reported. The status line is written once to `config.toml` of the isolated home (`[tui] status_line`); edit it there.
- **History.** Threads with at least one turn are kept in `<state>/serve/threads/`. The resume picker (`miso ui -- resume`, `/resume`) lists them (by folder, searchable), reopens one with its items, and the next message resumes the agent's native session, also after a restart (the profile and context size of the last turn are kept too, so continuity still keeps the holder). The images of a thread are kept in `<state>/serve/attachments/<thread>/`, so their previews are still there when it is reopened.
- **Cost safety.** `[routing] catalog = "off"` keeps routing to your own `[[profile]]` entries: by default (`"augment"`) every model the native CLIs offer is also a candidate, so a config with only a cheap profile can still be routed to a stronger model. This applies to the Codex UI, `miso run`, `miso route` and `miso serve`.
- **Safety.** Every connection must present a random per-run bearer token (`miso ui` passes it itself; `miso serve` prints it, `MISO_SERVE_TOKEN` sets it) and a handshake with an `Origin` header (a web page) is refused. `command/exec` only runs reading git commands (`diff`, `status`, `ls-files`, `rev-parse`, `log`, `show`) that miso builds itself, ignoring the client's environment and options, in a folder of the server. When `miso ui` ends (or `miso serve` gets SIGINT/SIGTERM) the running agents are interrupted, given a few seconds to finish (reviewer guard checks included), then killed. A reject puts back only the files the main pass's own write tools named (the other changes are reported and left alone), and one reviewed turn runs at a time per repository.
- `MISO_SERVE_TRACE=1` logs every frame under the state directory (`serve/serve-trace.jsonl`); unknown methods go to `serve/serve-debug.log`.

Limits: approvals reach the TUI only with `[chat] permissions = "ask"`, and the TUI's permission switcher changes nothing; a review shows its passes as commentary lines (no collapsible group); a review pass takes no message while it runs (it is queued); plugins, skills and apps are stubbed (empty or an error); history keeps the items of each turn but not the agents' own transcripts (the native session does); the status line shows the usage of the thread's agent under the name of the `codex` bucket, the only one the client reads; the server is meant for loopback only; ACP profiles are not supported.

---

### Miso TUI

`miso ui` runs the Miso build of the Codex terminal UI: a local, modified copy of the Apache-2.0 [openai/codex](https://github.com/openai/codex) TUI (tag `rust-v0.179.0`) with the Miso name, accent colour and a model picker in three steps (family Miso / Claude / Codex / Agy, then the model, then the reasoning level; type to filter, Esc goes back).

- **Build.** `scripts/build-tui.sh` builds `vendor/codex` (gitignored, local branch `miso`; the script clones the tag and applies `tui/miso-codex.patch` on a fresh checkout) and installs `~/.miso/bin/miso-tui` (`MISO_TUI_DEST` to change it). `--fast` builds without optimisation, much quicker for trying a change; sccache is used when installed. The first build takes a while (a Rust 1.99 toolchain, installed for that folder only, and about 14 GB of build output and git dependencies).
- **Lookup.** `MISO_CODEX_BIN`, then `~/.miso/bin/miso-tui`, then a `miso-tui` next to the `miso` executable, then `codex` on PATH. With the stock `codex`, `miso ui` prints one line and works as before (no family step).
- **Tool activity.** A finished turn keeps its `Ran …`, `Explored …` and `Edited …` rows in the transcript, in order between the agent's messages, each with a chevron. `Ctrl+O` cycles three levels without moving focus first, while a turn runs or after it, in a resumed thread too: *collapsed* (one `Worked for 12s` row per turn), *grouped* (one row per run of tool calls; the default) and *detailed* (every group open with the commands and their output). A footer hint names the level; the last one picked is remembered in `~/.miso/codex-home/miso-detail-level`, except *detailed*, which lasts for the session only (the next one starts *grouped*), and without it the level follows `[tui] collapse_turn_details` of `~/.miso/codex-home/config.toml` (`false`: grouped, `true`: collapsed). To open one row only, press `F4`, move with the arrows and press `Enter`. A click on a row opens or closes it too. Diffs and commands stay folded, running ones included, until you open them or pick *detailed*. `Ctrl+O` is bound to the new global action `cycle_details`; copying the last response moved to `Alt+C` (`[tui.keymap.global] copy`, `cycle_details`; your own bindings still win). The resume picker keeps its own `Ctrl+O`. `miso ui` writes `collapse_turn_details = false` into the config it created and, once, turns a `true` an earlier version had written there into `false`; a file you wrote yourself is left as it is.

### Following an agent

In the Miso TUI, a click on a Claude subagent opens it as a read-only chat that updates live, and `Esc` goes back to the main chat; for Codex, Antigravity and the review passes the click opens the live log as before.

`miso attach` is a read-only live viewer of one agent of a `miso ui` / `miso serve` thread, in any terminal: a header kept on the first line (`● name · agent · model · 12s · ↓ 1.2k tokens`) over a scrolling coloured log (assistant text, `▸ Bash ls` calls, dim truncated results, errors in red), and `✓ finished (12s · 1.2k tokens)` at the end. It stays open until `q` (`--exit-on-end` leaves 3 seconds after the end; with no terminal it leaves at the end). Files are polled 4 times a second and never written.

```
miso attach                     # newest thread of this folder, a small chooser of its agents
miso attach main                # the main pass
miso attach pass-judge-0        # a review pass (the id the agents panel shows)
miso attach --thread 019b… <id> # another thread (an id or a unique prefix)
miso attach --list --json       # the rows, for scripts: id, name, kind, agent, state, started, ended, transcript, miso_log, elapsedMs
```

While a thread is served, `<state>/serve/agents/<thread>.json` lists its agents (written atomically at each start and end; a running row also carries the `pid` of the serving process and a `heartbeat` refreshed every 2 s: `miso attach` shows `✗ lost (server gone)` when that process is dead or the heartbeat is older than 10 s) and `<state>/serve/agents/<thread>/<id>.jsonl` logs the main pass (`main`) and each review pass with what the adapters parse (text, tool calls and results, usage). What can be followed live depends on the CLI:

| Agent | Native subagents | Passes Miso runs (main, judge, critic, escalate) |
| :--- | :--- | :--- |
| Claude Code | Its own transcript, `~/.claude/projects/<folder>/<session>/subagents/agent-*.jsonl` (found by the tool call id, `$CLAUDE_CONFIG_DIR` honoured): text, calls, results, tokens | Miso's log |
| Codex | Its rollout file, `~/.codex/sessions/**/rollout-*-<thread id>.jsonl`: messages, calls, results, tokens | Miso's log |
| Antigravity | No readable transcript (conversations are in a database): its activity and tokens from Miso's log of the pass | Miso's log |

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
