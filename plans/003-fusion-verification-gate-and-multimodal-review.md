# Plan 003: Add graded Cascade scoring (1–5), multimodal reviewer input, and optional verify gate

> **Executor instructions**: Follow this plan step by step. Run every
> verification command and confirm the expected result before moving to the
> next step. If anything in the "STOP conditions" section occurs, stop and
> report — do not improvise. When done, update the status row for this plan
> in `plans/README.md` — unless a reviewer dispatched you and told you they
> maintain the index.
>
> **Drift check (run first)**: `git diff --stat 8dc92e4..HEAD -- src/fusion/verdict.rs src/fusion/prompts.rs src/fusion/orchestrator.rs src/headless.rs src/serve/turn.rs src/registry.rs`
> Expect Plan 001's changes in `src/serve/turn.rs` and `src/registry.rs`; if `src/fusion/{verdict,prompts,orchestrator}.rs` or `src/headless.rs` changed, compare against "Current state" before proceeding.

## Re-audit (2026-12-24): reduced — only step 2 (images) goes ahead

- **Images:** also give them to the agent that escalates, in a session that never saw them (not only to `read_only` passes).
- **Step 1 (score) is deferred:** no verdict data yet, and `accept` with a score under 3 would escalate while being counted as accepted by `learn.rs`. If done, turn it into `revise` when parsing.
- **Step 3 (`verify_cmd`) is deferred.** Conditions: read from the user's global configuration only, never from `./miso.toml`; refused under the `read` and `edits` permissions (it would run, outside any sandbox, code the agent just wrote); run with `proc::run_with_timeout`, which kills the whole process group; output redacted. `src/main.rs` (`miso run`) is missing from the scope: it builds `headless::Ctx` too.

## Status

- **Priority**: P2
- **Effort**: M
- **Risk**: MED
- **Depends on**: `plans/001-serve-delta-handoff-and-pull-history.md`
- **Category**: direction
- **Planned at**: commit `8dc92e4`, 2026-12-24

## Why this matters

Miso's Fusion review pipeline (`Single` / `Cascade` / `Critique`) currently has three concrete fidelity blind spots compared to the reference router and real-world engineering workflows:
1. **Binary Cascade verdict instead of the reference router's 1–5 scale**: the reference router's Cascade judge scores a draft from 1 to 5 (`>= 3` accepts, `< 3` repairs/escalates). Miso's `Verdict` has no numeric `score` field, relying strictly on `verdict` + `severity >= High`. Adding an optional `score: Option<u8>` (1–5) aligns with Fusion's graded escalation while staying 100% backward-compatible with reviewers that omit `score`.
2. **Reviewers are blind to attached images**: in `src/serve/turn.rs:608-612`, when the user pastes a screenshot (e.g., a UI bug or layout mockup), `review_request` tells judges/critics *"(The user attached image(s) to this request; they were seen by the main agent, not by you.)"* — even though `miso serve` already persists images on disk (`<state>/attachments/<thread>/<hash>.<ext>`) and `exec::takes_images` / `run_pass` already support passing images natively to `claude` and `codex` (and by path to `agy`)!
3. **Pure diff-reading without deterministic test/build ground truth**: Judges and critics currently guess whether a change compiles or passes tests from the unified diff alone. Adding an **optional** `[routing] verify_cmd` (explicit `argv`, never `sh -c`, per `CONTRIBUTING.md`) that runs once after `Main` (and optionally once after `Revise`/`Escalate`) feeds actual command exit code + bounded output directly to the reviewers and revision passes — grounding reviews in reality at zero LLM token cost.

## Current state

- **Relevant files**:
  - `src/fusion/verdict.rs` — `Verdict { verdict, issues, summary }` (lines 72–77), `Verdict::actionable()` (lines 93–95), `from_object()` (lines 136–141).
  - `src/fusion/prompts.rs` — `SCHEMA` (lines 6–9), `reviewer()`, `judge()`, `critic()`, `revise()`, `escalate_left()`.
  - `src/fusion/orchestrator.rs` — `Orchestrator::judged()` (lines 184–219).
  - `src/headless.rs` — `PassSpec` (lines 154–162), `Ctx` (lines 222–233), `drive()` (lines 264–400).
  - `src/serve/turn.rs` — `ServeRunner::run` (lines 207–296, currently passes `&[]` for `images` at line 251!), `run_turn` (lines 606–623, builds `review_request` without images), `review()` (lines 633–735).
  - `src/serve/mod.rs` — `start_turn` (lines 1134–1137) currently deletes temporary `images` right after `run_turn` returns (so images are still alive during `review()` inside `run_turn`!).
  - `src/registry.rs` — `RoutingConfig` (lines 400–520).

- **Live code excerpts (verified at `8dc92e4`)**:

`src/fusion/verdict.rs:72-96`:
```rust
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Verdict {
    pub verdict: Decision,
    pub issues: Vec<Issue>,
    pub summary: String,
}
...
impl Verdict {
    pub fn max_severity(&self) -> Option<Severity> {
        self.issues.iter().map(|i| i.severity).max()
    }

    /// Worth a revision: an issue of severity high or more, or a reject.
    pub fn actionable(&self) -> bool {
        self.verdict == Decision::Reject || self.max_severity().is_some_and(|s| s >= Severity::High)
    }
}
```

`src/serve/turn.rs:251`:
```rust
let out = run_pass(cfg, &profile, &spec.prompt, &[], spec.resume.as_deref(), self.cwd, self.run, &mut |ev| {
```

`src/serve/turn.rs:607-612`:
```rust
    // the reviewers read the request as words: they are told an image went with it
    let review_request = if !had_images {
        request.to_string()
    } else {
        format!("{request}\n(The user attached image(s) to this request; they were seen by the main agent, not by you.)")
    };
```

- **Repo conventions & constraints (`CONTRIBUTING.md`)**:
  - **NEVER invoke `sh -c`** for `verify_cmd`: configure `verify_cmd: Vec<String>` (explicit `argv`, e.g. `["cargo", "test", "--locked"]`) and execute via `std::process::Command::new(&argv[0]).args(&argv[1..])` with a bounded timeout (e.g. `verify_timeout_secs`, default `120`s) and bounded captured output (e.g. tail 4,000 chars).
  - Remember `ServeRunner` enforces a **read-only guard** (`guard::guard_check`) on reviewer passes: running `verify_cmd` MUST happen *outside* the reviewer's snapshot window (i.e., after `Main` finishes and *before* `review()` snapshots `end`, or tracked carefully so build artifacts inside gitignored dirs like `target/` do not trip the reviewer guard!).

## Commands you will need

| Purpose | Command | Expected on success |
|---------|---------|---------------------|
| Fusion unit tests | `cargo test --locked fusion::` | exit 0, all pass |
| Headless tests | `cargo test --locked headless::` | exit 0, all pass |
| Full test suite | `cargo test --locked` | exit 0, all pass |
| Lint | `cargo clippy --all-targets --locked -- -D warnings` | exit 0, zero warnings |
| Release build | `cargo build --release --locked` | exit 0 |

## Scope

**In scope** (the only files you should modify):
- `src/registry.rs`
- `config.example.toml`
- `src/fusion/verdict.rs`
- `src/fusion/prompts.rs`
- `src/fusion/orchestrator.rs`
- `src/headless.rs`
- `src/serve/turn.rs`
- `tests/serve.rs`
- `plans/README.md` (status row update only)

**Out of scope** (do NOT touch):
- `src/serve/handoff.rs`, `src/fusion/continuity.rs`, `src/fusion/table.toml`, `src/fusion/signals.rs`.
- `src/adapters/*` — reuse existing `adapters::image::Image` and `exec::takes_images` / `exec::sees_images`.
- `Cargo.toml` / `Cargo.lock` — zero new crates.

## Git workflow

- Branch: `feat/fusion-verify-multimodal-score` (branched after Plan 001).
- Conventional Commits:
  - `feat(fusion): support optional 1-5 score in reviewer verdicts`
  - `feat(serve): pass attached images to fusion reviewers`
  - `feat(fusion): add optional deterministic verify_cmd gate before review`
- Do NOT push or open a PR unless instructed.

## Steps

### Step 1: Add optional 1–5 `score` to `Verdict` and `prompts::SCHEMA`

1. In `src/fusion/verdict.rs`:
   - Add `#[serde(default)] pub score: Option<u8>` to `Verdict`.
   - In `from_object()`, parse optional `"score"` (`1..=5`, ignoring out-of-range or non-integer values as `None`).
   - Update `Verdict::actionable(&self)`:
     ```rust
     pub fn actionable(&self) -> bool {
         self.verdict == Decision::Reject
             || self.score.is_some_and(|s| s < 3)
             || self.max_severity().is_some_and(|s| s >= Severity::High)
     }
     ```
     (the reference router rule: score `< 3` triggers escalation/revision; `>= 3` accepts unless a `High`/`Critical` issue or `Reject` was explicitly reported.)
   - Update existing test constructors in `verdict.rs` and `orchestrator.rs` to include `score: None`.
2. In `src/fusion/prompts.rs`:
   - Update `SCHEMA` to request `"score": 1..5` (1 = broken/wrong approach, 2 = serious defects, 3 = acceptable with minor remarks, 4 = solid, 5 = exemplary; `< 3` triggers revision/escalation).
   - Also keep `verdict` (`accept | revise | reject`) so existing summary/verdict formatting and downstream `PassJson` stay clean.
   - Surface `score` in `verdict_line` in `src/serve/turn.rs` when present (e.g. `◇ judge codex-default: accept (4/5) · 0 issues`).

**Verify**: `cargo test --locked -- fusion::verdict fusion::prompts fusion::orchestrator` → exit 0.

### Step 2: Pass attached images to `Judge` and `Critic` reviewers

1. Check `src/serve/turn.rs`:
   - Notice at line 535, `let images = if native { images } else { &[] };` shadows the original `images` slice! Keep the original slice bound as `all_images` before shadowing so `review()` still has access to every attached image.
   - Add `images: &'a [adapters::image::Image]` to `ServeRunner<'a>`.
   - In `ServeRunner::run`:
     - When `spec.read_only` and `!self.images.is_empty()`:
       - If `exec::takes_images(spec.profile.agent)` (`Claude`, `Codex`): pass `self.images` to `run_pass(...)` instead of `&[]`!
       - Else if `spec.profile.agent == AgentKind::Antigravity`: append `\nAttached images (read these files): <paths>` to `spec.prompt` (matching `run_turn`'s handling for `agy` at line 531) and pass `&[]`.
       - Else: append the fallback notice that images were attached but not visible to this reviewer.
   - Update `review_request` in `run_turn`: when `had_images` is true, pass plain `request` (no longer falsely claiming reviewers cannot see the images!) and let `ServeRunner::run` handle per-agent image delivery cleanly.
   - Confirm in `src/serve/mod.rs:1134-1137` that temporary `images` files are removed *after* `turn::run_turn` finishes (meaning they remain valid throughout `review()`). Do NOT delete them before `review()` completes.

**Verify**: `cargo test --locked serve::turn` → exit 0.

### Step 3: Add optional deterministic `verify_cmd` gate in `RoutingConfig`, `headless.rs`, and `serve/turn.rs`

1. In `src/registry.rs` & `config.example.toml`:
   - Add to `RoutingConfig`:
     - `pub verify_cmd: Vec<String>` (default `vec![]` — off by default, opt-in per global or project `miso.toml`! Example: `verify_cmd = ["cargo", "test", "--locked"]`).
     - `pub verify_timeout_secs: u64` (default `120`).
   - Validate in `RoutingConfig::validate()`:
     - If `!self.verify_cmd.is_empty()`: `verify_cmd[0]` must be non-empty, must NOT be a shell wrapper (`sh`, `bash`, `zsh`, `fish`, `dash`, `cmd`, `powershell` with `-c`/`/c` — enforce `CONTRIBUTING.md`'s explicit-argv guideline or document why direct commands are required), and `verify_timeout_secs >= 1`.
2. Add a small helper `pub struct VerifyResult { pub cmd: String, pub ok: bool, pub exit_code: Option<i32>, pub timed_out: bool, pub output: String }` and `pub fn run_verify(argv: &[String], cwd: &Path, timeout: Duration) -> Option<VerifyResult>` in `src/headless.rs` (using `std::process::Command::new(&argv[0]).args(&argv[1..]).current_dir(cwd)` with stdout+stderr captured and tail-capped to `4_000` chars, killing the child on timeout).
3. Wire `VerifyResult` into `headless::Ctx` and `fusion::prompts`:
   - Add `pub verify: Option<&'a VerifyResult>` to `headless::Ctx` (default `None`).
   - In `fusion::prompts::{judge, critic, revise, escalate_left}`, when `verify` is `Some(v)`, append a concise `Verification command` block (`$ {cmd} → exit {code} / PASSED / FAILED / TIMED OUT` + bounded output) before `SCHEMA`.
   - In `src/serve/turn.rs` (`review()`) and `src/headless.rs` (`miso run`):
     - When `plan.pattern != Pattern::Single` and `!cfg.routing.verify_cmd.is_empty()`:
       - Run `run_verify` **after** `snapshot::take(cwd)` (`end`) and **before** launching `headless::drive(...)` so build artifacts do not pollute the diff read by reviewers, and announce one commentary line (`◆ verify: <cmd> ✓ passed` or `✗ failed (exit N)`).
     - After `headless::drive(...)` finishes, if a fixing pass (`Revise` or `Escalate`) ran and `!driven.interrupted`, run `run_verify` once more and print its final status line (`◆ post-fix verify: ✓ passed` / `✗ failed`) so the user immediately knows whether the fix actually passes tests!

**Verify**:
- `cargo test --locked` → exit 0
- `cargo clippy --all-targets --locked -- -D warnings` → exit 0

### Step 4: Add integration test in `tests/serve.rs`

1. Add a test verifying that when a Cascade turn has an attached image, the fake `judge` CLI receives the image (native flag/input for fake `claude`/`codex`, or path in prompt for fake `agy`).
2. Add a test verifying `verify_cmd` (using a harmless local command like `["true"]` and `["false"]` or a tiny fake script in `tests/fake/`) injects `Verification command` output into the judge prompt and emits the `◆ verify:` commentary line.

**Verify**: `cargo test --locked --test serve` → exit 0.

## Test plan

- **Unit tests in `src/fusion/verdict.rs`**:
  - `score_below_3_is_actionable_even_when_verdict_is_accept`
  - `score_3_to_5_without_high_issues_is_not_actionable`
  - `missing_or_out_of_range_score_parses_as_none_backwards_compatibly`
- **Unit tests in `src/fusion/prompts.rs`**:
  - `verify_result_block_included_in_judge_critic_and_revise_prompts`
- **Unit tests in `src/registry.rs`**:
  - `verify_cmd_defaults_empty_and_rejects_empty_program_or_zero_timeout`
- **Integration tests in `tests/serve.rs`**:
  - Multimodal judge receives attached image; `verify_cmd` result reaches judge and posts post-fix verify line.
- **Verification**: `cargo test --locked && cargo clippy --all-targets --locked -- -D warnings` → exit 0.

## Done criteria

Machine-checkable. ALL must hold:

- [ ] `cargo clippy --all-targets --locked -- -D warnings` exits 0
- [ ] `cargo test --locked` exits 0, including all new unit and serve integration tests
- [ ] `cargo build --release --locked` exits 0
- [ ] `grep -rn "sh -c" src/headless.rs src/serve/turn.rs` returns no matches
- [ ] Existing verdict JSON fixtures without `score` continue to parse identically
- [ ] `git status --short` shows only files listed in Scope
- [ ] `plans/README.md` status row for Plan 003 updated

## STOP conditions

Stop and report back (do not improvise) if:

- Running `verify_cmd` inside a repo dirties tracked or untracked non-ignored files and causes `guard::guard_check` on the subsequent reviewer to falsely flag writes — if so, take the reviewer's `before` snapshot *after* `run_verify` (already how `ServeRunner::run` takes `before` per pass, verify this holds!).
- Passing `images` to `run_pass` inside `ServeRunner::run` triggers an adapter bug in `claude` or `codex` headless review mode (`review_profile`).
- Any verification command fails twice after a reasonable fix attempt.

## Maintenance notes

- **Security note on `verify_cmd`**: Only allow `verify_cmd` from trusted config files (`~/.config/miso/config.toml` or explicitly trusted project `miso.toml` if project config is supported — check how `Config::load` handles project-local `miso.toml` during re-audit! If `miso` auto-loads untrusted `./miso.toml` in arbitrary cloned repos, running `verify_cmd` from `./miso.toml` would be a **code-execution risk** — restrict `verify_cmd` to user-global config or require explicit opt-in!).
- **Cost control**: `verify_cmd` is opt-in (`vec![]` by default) so everyday small edits pay zero extra latency.
- **Future follow-up**: Consider adding an optional second review round (`review_rounds = 2`) ONLY when post-fix `verify_cmd` fails and `max_passes` allows it.
