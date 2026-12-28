# Plan 001: Add delta context handoff and redacted greppable thread history in `miso serve`

> **Executor instructions**: Follow this plan step by step. Run every
> verification command and confirm the expected result before moving to the
> next step. If anything in the "STOP conditions" section occurs, stop and
> report — do not improvise. When done, update the status row for this plan
> in `plans/README.md` — unless a reviewer dispatched you and told you they
> maintain the index.
>
> **Drift check (run first)**: `git diff --stat 8dc92e4..HEAD -- src/serve/history.rs src/serve/mod.rs src/serve/turn.rs src/serve/exec.rs src/serve/translate.rs src/registry.rs`
> If any in-scope file changed since this plan was written, compare the
> "Current state" excerpts against the live code before proceeding; on a
> mismatch, treat it as a STOP condition.

## Amendments after the re-audit (2026-12-24, approved) — they win over the text below

1. **`seen` follows the native session, not the turn.** After an escalation to another agent, the agent that wrote the draft must be told that turn again; the one that took over only counts as knowing the conversation because its prompt now carries the handoff. A put-back draft also takes the turn back from its author. A new session starts at 0.
2. **Interrupted turns count as seen** once the agent had started to answer (else each Esc makes the next turn repeat what its session holds). Failed ones do not.
3. **The budget is a fixed `context_chars` (24000).** `ctx_tokens` adds up every call of a turn (3.7 M seen), it is not a context size. The prompt and the block stay under 120 kB: agy takes them as one argument.
4. **Miso's `↩`, `◇`, `✗`, `⚠` and escalation lines are kept**, so that a rejected draft is not read as done.
5. **The `.md` transcript is written at a handoff only**, when turns are omitted OR an output/answer is shortened; never for an ephemeral thread. Thread files are `0600`, older ones included.
6. **Redaction is limited to known shapes** (prefixes, PEM, JWT, URL credentials, `Bearer`, upper-case `*_KEY=`-like names).
7. A turn that does not fit is told in brief (request, last answer, files) before being omitted. `git_changed_files` is dropped: the agent can run `git status`.

## Status

- **Priority**: P1
- **Effort**: M
- **Risk**: MED
- **Depends on**: none
- **Category**: direction
- **Planned at**: commit `8dc92e4`, 2026-12-24

## Why this matters

When `miso` migrated from its former built-in `chat/` TUI to `miso serve` + `miso-tui`, cross-agent context handoff was lost. Today in `src/serve/turn.rs`, whenever routing switches from one CLI subscription to another (`claude` ↔ `codex` ↔ `agy`) — due to quota exhaustion, failure, capability escalation, or manual model switch — the new agent receives **only the latest user message** (`main_prompt`), starting completely cold; and if a later turn returns to an earlier agent (`A → B → A`), `A` resumes its stale native session with zero awareness of what `B` said, ran, or edited in between.

Meanwhile, `miso serve` already persists structured turns (`userMessage`, `agentMessage`, `commandExecution` with `exitCode` & `aggregatedOutput`, and `fileChange`) in `Thread.turns`, and `fusion::Input` already declares `exchanges`, `changed_files`, and `handoff_chars` fields that `src/serve/exec.rs` leaves empty.

Landing this plan gives Miso T3-Code-grade cross-provider continuity inside its unified terminal TUI:
1. Per-agent `seen` turn tracking (`delta_since_target_last_seen` on return, `full_thread_summary` on first visit).
2. Budgeted structured handoff including user prompts, assistant answers, **command executions (with exit codes & bounded outputs)**, and **changed files**.
3. A redacted, `0600`-permissioned markdown transcript `<state>/serve/threads/<id>.md` plus explicit omitted turn numbers so the incoming agent can `grep`/read missed details on demand without needing an MCP server.
4. Wiring `exchanges`, `changed_files`, and `handoff_chars` into `fusion::Input` so routing and the selector actually see recent conversation context.

## Current state

- **Relevant files**:
  - `src/serve/history.rs` — defines `Stored` (persisted as `<state>/serve/threads/<id>.json`), `save`, `load`, `all`, `keep_images`, `user_text`.
  - `src/serve/mod.rs` — defines in-memory `Thread` (lines 42–107), `Thread::stored`/`from_stored`, and `start_turn` (lines 1085–1160) where `turn_json` is pushed into `t.turns` and persisted via `persist(&sh, &id, t)`.
  - `src/serve/turn.rs` — `run_turn` (lines 480–626) builds `main_prompt` from `request` only (lines 529–534), runs `run_pass`, updates `t.sessions[kind]`, `t.holder`, `t.last_profile`, `t.ctx_tokens` (lines 595–602).
  - `src/serve/exec.rs` — `Holding` (lines 830–837) and `route_with_images` (lines 859–895), which constructs `fusion::Input` with only `holder_profile` and `holder_ctx`, leaving `exchanges`, `changed_files`, and `handoff_chars` at defaults.
  - `src/serve/translate.rs` — builds the `Value` items stored inside each element of `t.turns`: `userMessage` (`content`), `agentMessage` (`phase`: `"final_answer"` | `"commentary"`, `text`), `commandExecution` (`command`, `status`, `exitCode`, `aggregatedOutput` capped at `OUTPUT_MAX = 4000`), `fileChange` (`changes`: `[{path, kind: {type}, diff}]`, `status`), `collabAgentToolCall`, `imageView`.
  - `src/registry.rs` — `ChatConfig::context_chars` (lines 553–556, default `24000` at line 619) is already parsed from `[chat] context_chars` and currently ignored.
  - `src/fusion/mod.rs` — `Exchange { user, reply, files }` and `Input { exchanges, changed_files, handoff_chars, holder_ctx, ... }` (lines 136–163).

- **Live code excerpts (verified at `8dc92e4`)**:

`src/serve/history.rs:10-32`:
```rust
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Stored {
    pub id: String,
    pub cwd: String,
    pub name: Option<String>,
    pub model: Option<String>,
    pub created: u64,
    pub updated: u64,
    /// The first message of the user.
    pub preview: String,
    /// Native session id per agent (claude, codex, antigravity, acp order of `AgentKind`).
    pub sessions: Vec<Option<String>>,
    pub holder: Option<AgentKind>,
    #[serde(default)]
    pub last_profile: Option<String>,
    #[serde(default)]
    pub ctx_tokens: Option<u64>,
    /// Turns as the client shows them, items included.
    pub turns: Vec<Value>,
}
```

`src/serve/turn.rs:527-535`:
```rust
    // images: part of the input for the agents that take them, the path of Miso's copy for agy
    let had_images = !images.is_empty();
    let native = exec::takes_images(kind);
    let main_prompt = if had_images && !native {
        let paths: Vec<String> = images.iter().map(|i| i.path.display().to_string()).collect();
        format!("{request}\nAttached images (read these files): {}", paths.join(", "))
    } else {
        request.to_string()
    };
```

`src/serve/exec.rs:887-895`:
```rust
    let holding = holder.filter(|_| cfg.chat.sticky && !manual.is_set());
    let input = fusion::Input {
        holder_profile: holding.as_ref().and_then(|h| h.profile.clone()),
        holder_ctx: (holding.as_ref().and_then(|h| h.tokens), None),
        ..fusion::Input::default()
    };
    let prefer =
        holding.map(|h| h.agent).map(|agent| crate::Prefer { agent, keep: None, min_left: cfg.chat.sticky_min_pct / 100.0, lock: None });
    crate::decide_with(cfg, cwd, request, &manual, false, prefer.as_ref(), tier, &input)
```

- **Repo conventions to match**:
  - Atomic disk writes via `.tmp` + `std::fs::rename` (see `src/serve/history.rs:42-50`).
  - Unix file mode `0o600` for sensitive per-thread files on disk (see `src/adapters/image.rs` and `src/serve/history.rs:193`).
  - Pure formatting/selection functions with zero I/O separated from file persistence so unit tests run purely in memory (see `src/fusion/verdict.rs` and `src/fusion/prompts.rs`).
  - Zero new external crates (`Cargo.toml` has no `regex` crate — implement secret redaction with pure Rust string/byte scanning or add no new dependencies so `--locked` continues to pass without touching `Cargo.lock`!).
  - Backward-compatible serde fields: every new field on `history::Stored` MUST have `#[serde(default)]` and a test verifying old JSON still deserializes (see `src/serve/mod.rs:1246-1248`).
  - Slash commands stay first: if the user's `request` starts with `/` (a skill or slash command), place `request` BEFORE the `[Miso — context]` block so target CLIs still recognize the slash command; otherwise place the context block before the user request (or clearly delimited so slash commands are never broken).

## Commands you will need

| Purpose | Command | Expected on success |
|---------|---------|---------------------|
| Unit + E2E tests | `cargo test --locked` | exit 0, all tests pass |
| Serve tests only | `cargo test --locked --test serve` | exit 0, all pass |
| Lint | `cargo clippy --all-targets --locked -- -D warnings` | exit 0, zero warnings |
| Release build | `cargo build --release --locked` | exit 0 |

## Scope

**In scope** (the only files you should create or modify):
- `src/serve/handoff.rs` (create)
- `src/serve/history.rs`
- `src/serve/mod.rs`
- `src/serve/turn.rs`
- `src/serve/exec.rs`
- `src/registry.rs` (doc comment update on `ChatConfig::context_chars` and default budget check only — keep backward-compatible default or documented adjustment)
- `tests/serve.rs` (add integration test for cross-agent switch & return delta handoff)
- `plans/README.md` (status row update only)

**Out of scope** (do NOT touch):
- `src/fusion/continuity.rs`, `src/fusion/table.toml`, `src/fusion/signals.rs` — handled in Plan 002.
- `src/fusion/orchestrator.rs`, `src/fusion/prompts.rs`, `src/fusion/verdict.rs` — handled in Plan 003.
- `Cargo.toml` / `Cargo.lock` — do NOT add external crates (implement secret redaction in pure std Rust).
- `src/adapters/*` — do NOT modify CLI flags or wire protocols.
- `tui/*` or `codex-miso` — zero UI/client changes needed; `miso-tui` receives normal notifications.

## Git workflow

- Branch: create a dedicated branch from `feat/miso-ui` (e.g. `feat/serve-handoff`) or commit directly on the user's chosen branch if instructed.
- Commit per logical step using lowercase Conventional Commits in English:
  - `feat(serve): persist per-agent seen turn indices in thread history`
  - `feat(serve): add pure delta handoff builder and redacted thread markdown`
  - `feat(serve): inject delta handoff on cross-agent switches and wire fusion input`
  - `test(serve): cover cross-agent delta handoff and return-to-holder continuity`
- Do NOT push or open a PR unless instructed by the user.

## Steps

### Step 1: Add per-agent `seen` tracking to `history::Stored` and `Thread`

1. In `src/serve/history.rs`:
   - Add `#[serde(default)] pub seen: Vec<usize>` to `Stored` (ordered like `sessions`: `[claude, codex, antigravity, acp]`; each entry holds the number of completed turns in `turns` that agent has already seen — i.e., exclusive end index into `turns`).
   - Add a helper `pub fn transcript_path(state: &Path, id: &str) -> Option<PathBuf>` returning `Some(dir(state).join(format!("{id}.md")))` when `valid_id(id)` is true (and `None` otherwise, preventing path traversal).
2. In `src/serve/mod.rs`:
   - Add `pub mod handoff;` to the module list at the top.
   - Add `seen: [usize; 4]` to `Thread`.
   - Update `Thread::stored` to write `seen: self.seen.to_vec()` and `Thread::from_stored` to populate `seen` from `s.seen` (defaulting missing slots to `0`; if a legacy thread has `s.seen.is_empty()` and `s.holder == Some(h)`, initialize `seen[h as usize] = s.turns.len()` so upgrading an existing thread does not spuriously replay everything to its current holder!).
   - Initialize `seen: [0; 4]` wherever a new `Thread` is constructed (check `thread/start` and any test helpers in `src/serve/mod.rs`).

**Verify**: `cargo test --locked -- serve::history serve::tests` → exit 0, all existing tests pass (including legacy JSON deserialization test in `src/serve/mod.rs`).

### Step 2: Implement `src/serve/handoff.rs` (pure delta builder + secret redaction + markdown transcript)

Create `src/serve/handoff.rs` with clean, pure, unit-tested functions and minimal file I/O:

1. **Secret redaction (`pub fn redact(text: &str) -> String`)**:
   - Pure Rust std implementation (no `regex` crate). Mask common secret patterns with `[REDACTED]`:
     - PEM private key blocks (`-----BEGIN ... PRIVATE KEY-----` through `-----END ... PRIVATE KEY-----`).
     - Known token prefixes followed by ≥ 12 token chars (`[A-Za-z0-9._-]`): `sk-`, `pk-`, `rk-`, `ghp_`, `gho_`, `ghu_`, `ghs_`, `ghr_`, `github_pat_`, `AKIA`, `AIza`, `xoxb-`, `xoxp-`, `xoxa-`, `xoxr-`, `xoxs-`.
     - JWTs: `eyJ` followed by 2 dot-separated base64url segments (`eyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}`).
     - URL credentials (`://user:pass@` → `://[REDACTED]@`).
     - Key-value assignments where key contains `api_key`, `apikey`, `secret`, `token`, `password`, or `passwd` followed by `=` or `:` and a non-whitespace value of ≥ 6 chars (replace value with `[REDACTED]`, being careful not to corrupt code like `token: Option<String>` or `ctx_tokens = 40000` — require quoted/alphanumeric-plus-symbol secret-like values or skip pure digits/type names).
2. **Structured turn extraction (`extract_turn(index: usize, turn: &Value) -> TurnSummary`)**:
   - Inspects `turn["items"]` as produced by `Translator::history_turn()` (`src/serve/translate.rs`):
     - `userMessage`: joins `text` parts + notes `localImage` paths.
     - `agentMessage`: keeps `phase == "final_answer"` (and skips noisy status/commentary lines like `◆ fusion·...` or `◇ judge ...`, OR keeps concise `✗`/`⚠` errors).
     - `commandExecution`: captures `(command, exitCode, aggregatedOutput)` — skip purely empty read-only noise if needed, keep failed commands and substantive outputs (bounded, e.g., ≤ 1,500 chars per command in handoff, ≤ 3,000 chars in full `.md`).
     - `fileChange`: collects deduplicated `(kind, path)` list from `item["changes"]`.
     - Turn-level `status` (`failed` / `interrupted`) and `error["message"]`.
   - Also expose `pub fn recent_exchanges(turns: &[Value], max: usize) -> Vec<crate::fusion::Exchange>` (last `max` turns, typically 3, with `user`, `reply`, `files`) and `pub fn last_turn_changed_files(turns: &[Value]) -> usize` for `fusion::Input`.
3. **Budgeted delta builder (`pub fn build_handoff(...) -> Option<Handoff>`)**:
   - Inputs:
     - `turns: &[Value]`
     - `from: usize` (`seen[target_agent]`, clamped to `turns.len()`)
     - `budget_chars: usize` (from `cfg.chat.context_chars`, dynamically reduced if target `ctx_tokens` is known and large; minimum floor `4_000.min(budget_chars)`)
     - `transcript_file: Option<&Path>` (path to `<state>/serve/threads/<id>.md`)
     - `git_changed_files: &[String]` (optional list of currently modified/untracked files in `cwd` when switching)
   - If `from >= turns.len()`: returns `None` (target agent is already up to date — zero overhead!).
   - Strategy label: `if from == 0 { "full_thread_summary" } else { "delta_since_target_last_seen" }`.
   - Packing algorithm (modeled on T3 Code's `selectHistory` + old Miso's newest-first packing):
     - Format each turn `i` in `from..turns.len()` as a compact redacted block (`### Turn {i+1}\n**User:** ...\n**Files changed:** ...\n**Commands:** ...\n**Assistant:** ...`), with per-field caps (e.g. user ≤ 4,000 chars, assistant ≤ 4,000 chars, up to 6 commands per turn, command output ≤ 1,200 chars).
     - Pack blocks **newest-first** within `budget_chars` (always keeping at least the newest turn, truncated to `budget_chars` if alone).
     - When `from == 0` and Turn 1 was omitted, reserve up to `1,200` chars to preserve Turn 1's original user goal at the top so the incoming agent never loses the overall objective.
     - Collect `omitted_turns: Vec<usize>` (1-based turn numbers omitted due to budget).
   - Output `Handoff { prompt_block: String, chars: usize, omitted_turns: Vec<usize>, strategy: &'static str }`:
     - Wrapped in `[Miso — context handoff ({strategy})]` … `[End of Miso context]`.
     - If `omitted_turns` is non-empty and `transcript_file` is `Some(path)`, append:
       `Omitted turns: <list>. Full redacted history is at <path> — do NOT read it whole; grep or read specific "### Turn N" sections only if you need details.`
     - Even when nothing was omitted, include a one-line pointer to `transcript_file` if present.
     - Avoid emitting any leading `/` on its own line inside the handoff block (prevents triggering target CLI slash commands, a documented T3 Code bug with Antigravity!).
4. **Prompt assembly (`pub fn attach_handoff(request: &str, handoff: &Handoff) -> String`)**:
   - If `request.trim_start().starts_with('/')`: return `format!("{request}\n\n{}", handoff.prompt_block)` so slash commands remain at position 0.
   - Otherwise: return `format!("{}\n\nUser request:\n{request}", handoff.prompt_block)`.
5. **Redacted markdown transcript writer (`pub fn write_transcript(state: &Path, id: &str, turns: &[Value]) -> Result<PathBuf, String>`)**:
   - Renders every turn in `turns` with `redact(...)` and writes atomically (`.md.tmp` → `.md`) with Unix `0o600` permissions via `std::os::unix::fs::PermissionsExt` (inside `#[cfg(unix)]`).

**Verify**: `cargo test --locked serve::handoff` → exit 0, all new unit tests pass.

### Step 3: Wire `fusion::Input` in `src/serve/exec.rs` and handoff injection in `src/serve/turn.rs` + `src/serve/mod.rs`

1. In `src/serve/exec.rs`:
   - Extend `Holding` (or pass a `RouteContext` struct alongside `holder: Option<Holding>` — keep `route()` test helper compatible!) with:
     - `exchanges: Vec<fusion::Exchange>`
     - `changed_files: usize`
     - `handoff_chars: Option<usize>`
   - Populate `fusion::Input { exchanges, changed_files, handoff_chars, holder_profile, holder_ctx, .. }` in `route_with_images` (lines 888–892).
2. In `src/serve/turn.rs`:
   - Before calling `exec::route_with_images`, snapshot from `lock(&sh.threads).get(id)`:
     - `exchanges = super::handoff::recent_exchanges(&t.turns, 3)`
     - `changed_files = super::handoff::last_turn_changed_files(&t.turns)`
     - `turns_snapshot = t.turns.clone()`
     - `seen_snapshot = t.seen`
   - After routing picks `kind = decision.profile.agent`:
     - Compute `from = seen_snapshot[kind as usize].min(turns_snapshot.len())`.
     - Only inject a handoff when `from < turns_snapshot.len()` (i.e., `turns_snapshot` has turns this agent has NOT seen yet — which covers both cold cross-agent switch `from == 0` AND returning to a previously used agent `A → B → A` where `0 < from < turns_snapshot.len()`, while staying a total **no-op** on consecutive same-agent turns!).
     - Ensure `<state>/serve/threads/<id>.md` exists (written on turn completion in `src/serve/mod.rs` — and lazily written if missing on resumed older threads).
     - Build the handoff via `super::handoff::build_handoff(...)` with `sh.cfg.chat.context_chars` and attach it to `main_prompt` via `super::handoff::attach_handoff(&main_prompt, &handoff)`.
     - Log a concise debug line (`debug_log(sh, &format!("handoff: {} -> {} ({} chars, {} omitted)", handoff.strategy, kind, handoff.chars, handoff.omitted_turns.len()))`).
   - Note on `t.seen` update:
     - Update `t.seen[kind as usize]` **only when `main.status == Status::Finished`** (so a failed or interrupted pass does not falsely mark turns as seen!). Set `t.seen[kind as usize] = next_turn_index` — specifically, because `turn_json` is pushed into `t.turns` right after `run_turn` returns in `src/serve/mod.rs:1143`, either:
       - return `(main.status, kind)` (or record `finished_agent: Option<AgentKind>`) from `run_turn` so `src/serve/mod.rs` sets `t.seen[kind as usize] = t.turns.len()` immediately *after* `t.turns.push(turn_json)`, AND also handle `Escalate` in `ServeRunner::run` (if an escalation pass on another agent finishes, update that agent's `seen` appropriately!).
       - Double-check this indexing carefully with a unit & integration test! Setting `t.seen[kind as usize] = t.turns.len()` right after `t.turns.push(turn_json)` is crystal-clear and eliminates off-by-one bugs.
3. In `src/serve/mod.rs`:
   - In `start_turn` (right after `t.turns.push(turn_json); persist(&sh, &id, t);` at lines 1143–1145), call `handoff::write_transcript(&sh.state_dir, &id, &t.turns)` (ignoring errors with `debug_log`, never crashing the turn).
4. In `src/registry.rs`:
   - Update the doc comment on `ChatConfig` (lines 542–545) to note that `context_chars` is now actively used by `miso serve` handoffs (keep default `24000` or bump only if justified and all existing `registry` unit tests stay green — **recommended: keep default `24000` or make sure any change updates existing tests cleanly; `24000` chars ≈ 6k tokens, or `48000` chars ≈ 12k tokens; check existing `registry.rs` tests first!**).

**Verify**:
- `cargo test --locked` → exit 0
- `cargo clippy --all-targets --locked -- -D warnings` → exit 0

### Step 4: Add integration tests in `tests/serve.rs`

Model after existing multi-turn WebSocket tests in `tests/serve.rs` using local fake CLIs (`tests/fake/`):
1. **Cold switch (`A → B`)**: Turn 1 runs on `claude` (executes a command + modifies a file + answers). Turn 2 switches to `codex` (e.g. via model pick or quota/continuity). Assert that:
   - The prompt received by fake `codex` contains `[Miso — context handoff (full_thread_summary)]`, Turn 1's user request, command output, changed file path, assistant answer, and the path to `<state>/serve/threads/<id>.md`.
   - `<state>/serve/threads/<id>.md` exists on disk with `0o600` permissions (on Unix) and has any fake secret (e.g., `sk-testsecretvalue123456`) redacted to `[REDACTED]`.
2. **Same-agent follow-up (`B → B`)**: Turn 3 stays on `codex`. Assert fake `codex` receives **no** `[Miso — context handoff` block (resumes native session cleanly).
3. **Return to earlier agent (`A → B → A`)**: Turn 4 switches back to `claude`. Assert fake `claude` receives `[Miso — context handoff (delta_since_target_last_seen)]` containing Turns 2 and 3, and **NOT** replaying Turn 1 (which `claude` already saw!).
4. **Slash command preservation**: Turn 5 switches agent with `/review foo`. Assert prompt starts with `/review foo`, followed by the handoff block.

**Verify**: `cargo test --locked --test serve` → exit 0, all new and existing tests pass.

## Test plan

- **Unit tests in `src/serve/handoff.rs`**:
  - `redact_masks_common_secrets_without_corrupting_normal_code` (PEM, `sk-`, `ghp_`, `AIza`, `AKIA`, JWT, URL creds, `api_key=...`, plus normal Rust code like `let token = 42;` untouched).
  - `delta_strategy_full_vs_incremental` (`from == 0` → `full_thread_summary`; `from > 0` → `delta_since_target_last_seen`; `from == turns.len()` → `None`).
  - `budget_packs_newest_first_preserves_turn_1_goal_and_lists_omitted_turns`.
  - `extract_turn_keeps_command_outputs_and_file_changes_and_skips_noise`.
  - `attach_handoff_keeps_slash_commands_first_and_escapes_leading_slashes`.
  - `write_transcript_writes_redacted_0600_file_and_rejects_bad_ids`.
- **Unit test in `src/serve/history.rs` / `src/serve/mod.rs`**:
  - Legacy `Stored` JSON without `seen` loads cleanly and initializes `seen[holder] = turns.len()`.
- **Integration tests in `tests/serve.rs`**:
  - `cross_agent_switch_injects_delta_handoff_and_redacted_transcript` (covers `A → B`, `B → B`, `B → A`, slash command, secret redaction).
- **Verification**: `cargo test --locked && cargo clippy --all-targets --locked -- -D warnings` → exit 0.

## Done criteria

Machine-checkable. ALL must hold:

- [ ] `cargo clippy --all-targets --locked -- -D warnings` exits 0
- [ ] `cargo test --locked` exits 0, including all new unit tests in `serve::handoff` and integration tests in `tests/serve.rs`
- [ ] `cargo build --release --locked` exits 0
- [ ] `git status --short` shows only files listed in Scope (no changes to `Cargo.toml`/`Cargo.lock` or out-of-scope modules)
- [ ] No live secrets appear in tests or generated transcripts (`[REDACTED]` verified)
- [ ] `plans/README.md` status row for Plan 001 updated

## STOP conditions

Stop and report back (do not improvise) if:

- The live code in `src/serve/{history,mod,turn,exec,translate}.rs` does not match the excerpts in "Current state".
- Updating `t.seen` interacts unexpectedly with `turn/steer` (e.g., steered mid-turn user messages appended inside a single `turn_json`) and requires changing `Translator::user_message` semantics.
- A secret redaction pattern breaks existing tests or mangles valid code identifiers/diffs in a way that cannot be cleanly disambiguated without a regex crate.
- Any verification command fails twice after a reasonable fix attempt.

## Maintenance notes

- **Interaction with Plan 002**: Plan 002 adds `last_turn_at` to `history::Stored`/`Thread` and consumes `fusion::Input.exchanges` wired here. Keep `Stored` backward-compatible (`#[serde(default)]`).
- **Interaction with `Escalation` in Fusion**: When a Cascade `Escalate` pass switches to a stronger agent of a *different* family, `ServeRunner::run` updates `t.sessions[spec.profile.agent]`. Make sure `t.seen` reflects which agent actually completed the turn so the next turn does not double-inject or skip the escalated work.
- **Review focus**: Scrutinize `redact()` for false positives on code diffs and false negatives on tokens, and check `seen` indexing on failed/interrupted turns (must not advance `seen` on failure).
- **Explicitly deferred**: An MCP `thread_read`/`thread_search` server (replaced by the greppable `<state>/serve/threads/<id>.md` file) and model-authored `note.md` summaries (kept deterministic and zero-extra-LLM-cost here).
