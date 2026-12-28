# Plan 002: Add cache-TTL continuity, multi-turn signal context, and inverse cascade learning

> **Executor instructions**: Follow this plan step by step. Run every
> verification command and confirm the expected result before moving to the
> next step. If anything in the "STOP conditions" section occurs, stop and
> report — do not improvise. When done, update the status row for this plan
> in `plans/README.md` — unless a reviewer dispatched you and told you they
> maintain the index.
>
> **Drift check (run first)**: `git diff --stat 8dc92e4..HEAD -- src/fusion/continuity.rs src/fusion/table.toml src/fusion/signals.rs src/fusion/learn.rs src/fusion/mod.rs src/main.rs src/registry.rs src/serve/history.rs src/serve/mod.rs src/serve/exec.rs src/serve/turn.rs`
> Expect Plan 001's changes in `src/serve/{history,mod,exec,turn}.rs` and `src/registry.rs`; if any `src/fusion/*` or `src/main.rs` file drifted unexpectedly, compare against "Current state" before proceeding.

## Re-audit (2026-12-24): reduced — only step 3 (risk inherited by short follow-ups) goes ahead

- **Prerequisite:** `ctx_tokens` must be the last context size, not the sum of the calls of a turn; today `large` is nearly always true.
- **`cache_ttl_secs = 300` is wrong here:** all the cache Claude writes in Miso's sessions has a 1-hour lifetime. Any later default is per agent (Claude: 3600).
- **Steps 1-2 have no effect yet:** they only touch `keep-cost-guard`, which never fired in the recorded history. Deferred.
- **Step 4 (skip doomed drafts) is deferred:** no judge verdict is recorded yet. When done, count escalations, not every `revise` (one with minor issues only is not a rejection), and narrow the candidates again after raising the class.

## Status

- **Priority**: P1
- **Effort**: M
- **Risk**: MED
- **Depends on**: `plans/001-serve-delta-handoff-and-pull-history.md`
- **Category**: direction
- **Planned at**: commit `8dc92e4`, 2026-12-24

## Why this matters

the reference router's Dec 2026 engineering write-up highlights three empirical routing findings directly relevant to Miso:
1. **Prompt cache warmth is a first-order cost**: cached reads cost ~1/10th of fresh reads, so Fusion only switches root models *"along natural cache boundaries and large changes in conversation complexity"*, achieving a 95% cache hit rate. Today Miso's `[[continuity_rule]]` checks whether the conversation is `large` (`ctx_tokens >= 40_000`), but has **no notion of idle time / cache TTL**: if the user came back after 10 minutes (provider cache already expired!), switching to a cheaper or better-fit agent is effectively free, yet Miso still refuses to switch under `keep-cost-guard` / `keep-downgrade`.
2. **Multi-turn context prevents mis-routing**: re-evaluating task complexity using **recent conversation messages** (not just the latest prompt) reduced user churn by 10.5% for +7% cost. Today `src/fusion/signals.rs` only inspects keywords in the single latest `request`, so short follow-ups like `"fais pareil pour les autres"` or `"now apply that to the migration"` lose the `High` risk or `Multi` scope established one turn earlier.
3. **Avoid paying for doomed drafts** (also noted in `docs/ideas.md` section *"Apprentissage inverse : sauter le brouillon"*): if a `(kind, main_class)` pair gets rejected by the judge > 50% of the time over `>= 10` runs, running `draft + judge + escalate` costs more than routing straight to a stronger class.

## Current state

- **Relevant files**:
  - `src/fusion/continuity.rs` — defines `Ctx` (lines 63–84), `RawWhen` / `Rule` (lines 95–190), `matches()`, `is_catch_all()`.
  - `src/fusion/table.toml` — embedded version-1 decision table (`[[continuity_rule]]` at lines 166–217).
  - `src/fusion/table.rs` — parses and validates `table.toml` (`VERSION = 1`).
  - `src/fusion/signals.rs` — `signals(request: &str, recent_changed_files: usize) -> Signals` (lines 323–334). Pure, EN/FR keyword rules.
  - `src/fusion/learn.rs` — 30-day local statistics (`skip_review`, `penalty`, `rank`, `order`).
  - `src/fusion/mod.rs` — `Input` (lines 145–163).
  - `src/main.rs` — `fusion_ctx` (lines 840–844), `route_fusion` (lines 856–976), `continuity_ctx` (lines 979–1007).
  - `src/registry.rs` — `RoutingConfig` (lines 400–520), already has `continuity`, `switch_min_quota_pct`, `switch_cost_tokens`.
  - `src/serve/{history,mod,exec,turn}.rs` — thread persistence (`Stored`/`Thread`), `Holding`, and turn routing.

- **Live code excerpts (verified at `8dc92e4`)**:

`src/fusion/continuity.rs:63-84`:
```rust
#[derive(Debug, Clone)]
pub struct Ctx {
    pub holder_failed: bool,
    pub quota_low: bool,
    pub continuation: bool,
    pub holder_capable: bool,
    pub overqualified: bool,
    pub better_elsewhere: bool,
    pub large: bool,
    pub native_router: bool,
    pub risk: Risk,
    pub scope: Scope,
}
```

`src/main.rs:994-1007`:
```rust
    continuity::Ctx {
        holder_failed: failed,
        quota_low,
        continuation: fx.signals.continuation,
        holder_capable: capable,
        overqualified: capable && last.is_some_and(|l| l.class > fx.required),
        better_elsewhere: candidates.iter().any(|p| p.agent != h && p.class >= fx.required),
        large: input.holder_ctx.0.is_some_and(|t| t >= cfg.routing.switch_cost_tokens),
        native_router: input.native_router.unwrap_or_else(|| continuity::native_router(h)),
        risk: fx.signals.risk,
        scope: fx.signals.scope,
    }
```

`src/fusion/table.toml:195-217`:
```toml
[[continuity_rule]]
id = "keep-cost-guard"
when = { holder_capable = false, large = true, native_router = true, risk = "low", scope = "small" }
outcome = "keep"
reason = "long conversation, small low-risk task: the holder delegates to its native subagents instead of a costly switch"

[[continuity_rule]]
id = "switch-capability"
when = { holder_capable = false }
outcome = "switch_capability"
reason = "the task needs a class the holder cannot reach"

[[continuity_rule]]
id = "keep-downgrade"
when = { overqualified = true }
outcome = "keep"
reason = "an easier task than the holder's class: it keeps going and delegates natively, no downgrade"

[[continuity_rule]]
id = "keep-default"
outcome = "keep"
reason = "the holder can do the task: keeping its session and cache"
```

- **Repo conventions & constraints**:
  - `Tier::Eco` MUST remain completely untouched (never enters `route_fusion` or `continuity`).
  - `table.toml` uses `#[serde(deny_unknown_fields)]` and `version = 1`; adding an *optional* `cache_warm: Option<bool>` field to `continuity::RawWhen` is strictly backward-compatible with any user-customized `~/.config/miso/fusion-table.toml`!
  - All new config fields in `RoutingConfig` need sensible defaults and `validate()` checks, plus documentation in `config.example.toml`.

## Commands you will need

| Purpose | Command | Expected on success |
|---------|---------|---------------------|
| Fusion unit tests | `cargo test --locked fusion::` | exit 0, all pass |
| Full test suite | `cargo test --locked` | exit 0, all pass |
| Lint | `cargo clippy --all-targets --locked -- -D warnings` | exit 0, zero warnings |
| Release build | `cargo build --release --locked` | exit 0 |

## Scope

**In scope** (the only files you should modify):
- `src/registry.rs`
- `config.example.toml`
- `src/fusion/mod.rs`
- `src/fusion/continuity.rs`
- `src/fusion/table.toml`
- `src/fusion/signals.rs`
- `src/fusion/learn.rs`
- `src/main.rs`
- `src/serve/history.rs`
- `src/serve/mod.rs`
- `src/serve/exec.rs`
- `src/serve/turn.rs`
- `plans/README.md` (status row update only)

**Out of scope** (do NOT touch):
- `src/serve/handoff.rs` (from Plan 001) — only consume its outputs.
- `src/fusion/orchestrator.rs`, `src/fusion/prompts.rs`, `src/fusion/verdict.rs` — handled in Plan 003.
- `Cargo.toml` / `Cargo.lock` — zero new crates.
- `Tier::Eco` routing path (`decide_auto_in` when `tier.is_eco()`).

## Git workflow

- Branch: `feat/cache-ttl-multiturn-routing` (branched after Plan 001).
- Conventional Commits:
  - `feat(fusion): track per-agent cache warmth via idle TTL in continuity rules`
  - `feat(fusion): carry recent multi-turn risk and scope signals into routing`
  - `feat(learn): skip doomed cascade drafts when rejection rate exceeds 50%`
- Do NOT push or open a PR unless instructed.

## Steps

### Step 1: Add `cache_ttl_secs` config and per-agent `last_turn_at` persistence

1. In `src/registry.rs`:
   - Add `pub cache_ttl_secs: u64` to `RoutingConfig` (default `300`, i.e. 5 minutes — Anthropic's standard ephemeral cache TTL; `0` disables TTL expiry and always treats cache as warm if desired, or document clearly: `0` = never expires). Document it in `config.example.toml`.
2. In `src/serve/history.rs` and `src/serve/mod.rs`:
   - Add `#[serde(default)] pub last_turn_at: Vec<Option<u64>>` to `history::Stored` and `last_turn_at: [Option<u64>; 4]` to `Thread` (updated to `Some(now_secs())` on the agent that completed the turn).
3. In `src/serve/exec.rs` and `src/fusion/mod.rs`:
   - Add `pub holder_idle_secs: Option<u64>` to `exec::Holding` and `fusion::Input` (computed as `now_secs().saturating_sub(last_at)` when `last_turn_at[holder]` is `Some(last_at)`).

**Verify**: `cargo test --locked -- serve::history registry::` → exit 0.

### Step 2: Add `cache_warm` to `continuity::Ctx` and `[[continuity_rule]]`

1. In `src/fusion/continuity.rs`:
   - Add `pub cache_warm: bool` to `Ctx`, `cache_warm: Option<bool>` to `RawWhen` and `Rule`, include it in `is_catch_all()` and `matches()`.
   - Update existing unit tests in `continuity.rs` to set `cache_warm: true` in the base `ctx()` fixture so every existing test case asserts its exact historical rule, and add new test cases for `cache_warm: false`.
2. In `src/main.rs` (`continuity_ctx`):
   - Compute `cache_warm`:
     ```rust
     let cache_warm = match (cfg.routing.cache_ttl_secs, input.holder_idle_secs) {
         (0, _) => true,
         (_, None) => true, // conservative default when idle time is unknown (e.g. non-serve callers)
         (ttl, Some(idle)) => idle < ttl,
     };
     ```
3. In `src/fusion/table.toml`:
   - Scope `keep-cost-guard` to `cache_warm = true`:
     ```toml
     [[continuity_rule]]
     id = "keep-cost-guard"
     when = { holder_capable = false, large = true, cache_warm = true, native_router = true, risk = "low", scope = "small" }
     outcome = "keep"
     reason = "long warm conversation, small low-risk task: the holder delegates to its native subagents instead of a costly switch"
     ```
   - Keep `keep-downgrade` conservative when `cache_warm = true`, and allow switching on a **cold** cache only if desired OR add an explicit rule before `keep-downgrade`? **Careful check**: if `overqualified = true` AND `cache_warm = false` AND `!large` (or `cache_warm = false` on a `Standard` turn where holder was `Frontier`), check whether switching saves quota without hurting quality. Keep `Outcome` enum unchanged (`Keep`, `SwitchCapability`, `SwitchQuota`, `SwitchFailure`) OR add `SwitchCacheCold` only if all stats/UI match arms are updated! **Recommended (safer, cleaner):** keep `Outcome` to its 4 existing variants first; make `keep-cost-guard` require `cache_warm = true` so a cold cache falls through cleanly to `switch-capability`, and log `cache_warm={}` in `route_fusion` notes so `miso stats` / debug log shows the exact effect before introducing a new downgrade-switch outcome.

**Verify**: `cargo test --locked -- fusion::continuity fusion::table` → exit 0.

### Step 3: Multi-turn signal context in `src/fusion/signals.rs` and `src/main.rs`

1. In `src/fusion/signals.rs`:
   - Keep `pub fn signals(request: &str, recent_changed_files: usize) -> Signals` unchanged so every caller and test keeps working identically.
   - Add `pub fn signals_with_history(request: &str, recent_changed_files: usize, recent_users: &[&str]) -> Signals`:
     - Computes base `s = signals(request, recent_changed_files)`.
     - Only when `!s.continuation` and the current request is short/referential (e.g., `< 120` chars and contains no explicit file paths, or contains anaphoric cues like `"pareil"`, `"same"`, `"le reste"`, `"the rest"`, `"celui-là"`, `"that one"`, `"also"`, `"aussi"`, `"suite"`, `"next"`), scan up to the last 2 prior user messages in `recent_users`:
       - Inherit `Risk::High` if a recent prior user message had `Risk::High` (prevents downgrading an auth/migration/security thread on turn 2!).
       - Inherit `Scope::Multi` if total distinct paths across `request` + recent prior user messages `>= 3` or a recent message was `Scope::Multi`.
       - Never override an explicit `Kind::Question`/`Kind::Explain` into a write kind; only elevate `Kind::Edit` (the fallback kind) when the current prompt is purely referential and has no explicit verb of its own.
2. In `src/main.rs` (`fusion_ctx`):
   - Call `fusion::signals::signals_with_history(prompt, input.changed_files, &recent_users)` where `recent_users` are the `user` strings from `input.exchanges` (already populated from `Thread.turns` by Plan 001!).

**Verify**: `cargo test --locked fusion::signals` → exit 0 (all existing tests + new multi-turn signal tests pass).

### Step 4: Inverse cascade learning ("skip doomed drafts") in `src/fusion/learn.rs` and `src/main.rs`

Before editing, read `src/fusion/learn.rs` completely to match its exact `skip_review` pattern (which skips review when judge accepts `> 90%` over `>= 10` turns).
1. In `src/fusion/learn.rs`:
   - Add `pub fn skip_draft(&self, kind: &str, class: Class) -> Option<String>` (matching `skip_review`'s signature and 30-day window): when a `(kind, main_class)` bucket with `class < Class::Frontier` has `>= 10` judged Cascade runs and a judge **rejection/escalation rate > 50%**, return `Some(reason)` explaining why the draft class is skipped.
2. In `src/main.rs` (`route_fusion`):
   - When `tier` is `High` or `Max` and `deps.learned.and_then(|l| l.skip_draft(&fx.signals.kind.to_string(), n.required))` returns `Some(reason)`:
     - Bump `required` one class higher (up to `Class::Frontier`) if an admissible candidate of that higher class exists, and push a clear note (`"learned: skipped {old} draft — {reason}"`) so it appears in debug logs and `/why` / `miso route`.

**Verify**: `cargo test --locked fusion::learn && cargo test --locked` → exit 0.

## Test plan

- **Unit tests in `src/fusion/continuity.rs`**:
  - `cold_cache_bypasses_keep_cost_guard_and_switches_capability`: when `holder_capable = false`, `large = true`, `native_router = true`, `risk = Low`, `scope = Small`, `cache_warm = false` → `Outcome::SwitchCapability` (`switch-capability`).
  - `warm_cache_still_triggers_keep_cost_guard` → `Outcome::Keep` (`keep-cost-guard`).
  - Custom `table.toml` without `cache_warm` key still parses and validates cleanly (backward compatibility).
- **Unit tests in `src/fusion/signals.rs`**:
  - `multiturn_inherits_high_risk_on_short_followup` (e.g. turn 1 `"fix the auth token refresh"`, turn 2 `"fais pareil pour le logout"` → `Risk::High`).
  - `multiturn_does_not_leak_risk_onto_unrelated_long_question`.
  - `multiturn_aggregates_paths_for_multi_scope`.
- **Unit tests in `src/fusion/learn.rs`**:
  - `skip_draft_triggers_above_50_pct_rejection_with_at_least_10_samples` and does NOT trigger at 9 samples or 50% exactly.
- **Verification**: `cargo test --locked && cargo clippy --all-targets --locked -- -D warnings` → exit 0.

## Done criteria

Machine-checkable. ALL must hold:

- [ ] `cargo clippy --all-targets --locked -- -D warnings` exits 0
- [ ] `cargo test --locked` exits 0, including all new tests in `continuity`, `signals`, and `learn`
- [ ] `cargo build --release --locked` exits 0
- [ ] `Tier::Eco` parity tests pass unmodified
- [ ] Legacy `<state>/serve/threads/<id>.json` without `last_turn_at` and custom `fusion-table.toml` without `cache_warm` both load cleanly
- [ ] `git status --short` shows only files listed in Scope
- [ ] `plans/README.md` status row for Plan 002 updated

## STOP conditions

Stop and report back (do not improvise) if:

- `src/fusion/learn.rs` does not record judge rejection/escalation counts per `(kind, main_class)` in `Store` (`tasks.json`) — if `RunRecord` lacks the needed fields, stop and report what field is missing rather than inventing a schema migration.
- Adding `cache_warm` to `table.toml` breaks any existing `miso route` or `tests/e2e.rs` snapshot/golden test in a non-obvious way.
- `src/serve/exec.rs` or `src/serve/history.rs` from Plan 001 differs significantly from expected types.
- Any verification command fails twice after a reasonable fix attempt.

## Maintenance notes

- **Calibrating `cache_ttl_secs`**: Default `300`s matches Anthropic's 5-minute ephemeral prompt cache. OpenAI/Google cache TTLs can vary (5–60 min); if per-provider TTLs become useful later, `cache_ttl_secs` can be extended per agent without changing `continuity::Ctx::cache_warm`.
- **Measuring impact**: Watch `miso stats` for `switched: capability` rate and `skip_draft` notes over a week of real usage before tuning thresholds further.
- **Deferred**: Pre-turn selector-predicted `Cascade` plan selection (choosing a cheaper draft *before* `Main` specifically because a judge will follow) — revisit only after `skip_draft` and `cache_warm` have real `miso stats` data.
