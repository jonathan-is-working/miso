# Miso Handoff Plans — Context Passing & Reference-Router Parity

Generated on **2026-12-24** against commit `8dc92e4` (branch `feat/miso-ui`) for **re-audit and execution by Claude** (or another coding agent with zero prior conversation context).

> **Instructions for the auditing/executing agent**:
> 1. **Re-audit first, before writing any code.** Read the strategic context below, run the drift check (`git diff --stat 8dc92e4..HEAD`), inspect every cited file in each plan, and verify whether any assumption has changed or conflicts with `CONTRIBUTING.md` / `docs/ideas.md`.
> 2. **Challenge the plans honestly.** If a step is redundant, misses a simpler path in the codebase, or violates an invariant in `CONTRIBUTING.md`, flag it to the user before editing source code.
> 3. **Execute in dependency order** (001 → 002 → 003), respecting every plan's `Scope`, `Verify` gates, and `STOP conditions`. Update the status table below as each plan progresses.

---

## Strategic Context (Why These Plans Exist)

This roadmap comes from a comparative audit of **Miso** (`smart-agent-router`, post-`integrate` / `miso serve` + `miso-tui`) against three reference points:

1. **The user's hard product requirement (non-negotiable)**:
   - Reuse **3 existing consumer CLI subscriptions** natively and compliantly: `claude` (Claude Code), `codex` (OpenAI Codex), and `agy` (Google Antigravity).
   - **Unified terminal TUI** (`miso ui` = patched Codex TUI `miso-tui` over `miso serve` loopback WebSocket).
   - **One continuous conversation** across all 3 subscriptions that **preserves maximum context** when switching providers, while automatically optimizing across the 3 quotas.
   - Why existing third-party tools do not replace Miso for this use case:
     - *Unified-harness TUIs* (**Pi**, **OpenCode**, **Crush**) share a single client-side message array (near-100% context preservation), **but** Anthropic blocks Claude Pro/Max OAuth and Google blocks Antigravity OAuth in third-party harnesses (requiring API/BYOK keys instead of consumer subscriptions).
     - **The reference CLI/router** provides one unified subscription and state-of-the-art per-turn orchestration, **but** is closed/managed and cannot reuse the user's 3 existing subscriptions.
     - **T3 Code (`v0.1.17`)** wraps official CLIs (so all 3 subscriptions work) and has the strongest cross-provider handoff on the market (`delta_since_target_last_seen` / `full_thread_summary`, 16k–64k token cap, command outputs + file changes + proposed plans, plus on-demand `t3_thread_read` / `t3_thread_search`), **but** has **no interactive terminal TUI** (Web/Desktop/Mobile only) and **no automatic quota/model routing**.
     - **`claude2`** (another local tool of the user) uses a pragmatic file-based relay (`note.md` + redacted greppable `history.md` + `git diff`) in unmodified native CLIs, **but** omits all tool outputs from `history.md` and only switches on quota exhaustion.

2. **What Miso (`8dc92e4`) already gets right (keep intact!)**:
   - Already implements the core architecture of **the reference router** (per its Dec 2026 article and docs):
     - Ordered versioned decision table (`src/fusion/table.toml`).
     - Three patterns: `Single`, `Cascade` (draft → read-only judge → escalate/revise), `Critique` (draft → up to 3 parallel read-only cross-family critics → main revises).
     - Aggressive root-model ownership (`[[continuity_rule]]`, `Keep` by default, native subagent router detection via `ROUTER_MODE`).
   - Actually **beats the reference router** in two areas: automatic git-snapshot rollback (`Step::Restore`) when a Cascade draft is rejected (the reference router explicitly leaves discarded draft edits in the workspace), and BYOS quota-aware routing across 3 local CLIs.

3. **The 3 highest-leverage gaps in Miso today (Pareto 20% effort → 85% gain)**:
   - **Gap 1 (Critical regression after removing old `chat/`)**: `miso serve` currently performs **zero cross-agent context handoff**. `src/serve/turn.rs` sends only the latest user `request` (`main_prompt`) on a provider switch (`A → B` starts completely cold; `A → B → A` resumes a stale session `A` with no delta). Meanwhile, `t.turns` in `src/serve/history.rs` *already* stores structured `userMessage`, `agentMessage`, `commandExecution` (with `exitCode` & `aggregatedOutput`), and `fileChange` items — and `fusion::Input` already has `exchanges`, `changed_files`, and `handoff_chars` fields that `src/serve/exec.rs` leaves empty!
   - **Gap 2 (Cache-boundary awareness & multi-turn routing)**: the reference router achieved a **95% prompt cache hit rate** by distinguishing warm vs. cold caches (*"switch along natural cache boundaries"*) and re-evaluating requirements using **recent conversation messages** (reducing user churn by 10.5% for +7% cost). Miso's `[[continuity_rule]]` checks context size (`large`), but not **idle time / cache TTL**, and `signals.rs` only scans keywords in the single latest prompt.
   - **Gap 3 (Review fidelity)**: Reviewers (`Judge`/`Critic`) currently do not see attached images (even though `miso serve` already persists them to `<state>/attachments/<thread>/`), have no deterministic verification gate (test/build command output) to ground their diff review, and do not support the reference router's 1–5 Cascade score (`>= 3` accept, `< 3` repair/escalate).

---

## Non-Negotiable Repo Invariants (from `CONTRIBUTING.md`)

Every plan below MUST honor these architectural rules:
- **No shell execution for agents or verification commands**: always use explicit `argv` (`std::process::Command`), never `sh -c`.
- **Zero credential handling**: never read, copy, store, or transmit agent CLI tokens, cookies, or auth files; redact secrets before persisting any handoff markdown (the redaction is a rule of these plans, not of `CONTRIBUTING.md`).
- **Route and supervise only**: agents own code generation and native sessions.
- **Deterministic safety guardrails**: never pass `--dangerously-*`, `--yolo`, `bypassPermissions`, or `danger-full-access`.
- **Self-contained tests**: all unit/E2E tests use local fakes (`tests/fake/`) and in-process mocks — no live accounts, API keys, or network.
- **Verification suite**:
  ```sh
  cargo clippy --all-targets --locked -- -D warnings
  cargo test --locked
  cargo build --release --locked
  ```

---

## Execution Order & Status

| Plan | Title | Priority | Effort | Risk | Depends on | Status |
|------|-------|----------|--------|------|------------|--------|
| [001](001-serve-delta-handoff-and-pull-history.md) | Add delta context handoff and redacted greppable thread history in `miso serve` | P1 | M | MED | — | DONE (branch `feat/serve-handoff`) |
| [002](002-cache-ttl-continuity-and-multiturn-routing.md) | Add cache-TTL continuity, multi-turn signal context, and inverse cascade learning | P1 | M | MED | 001 | REDUCED to step 3, see its re-audit |
| [003](003-fusion-verification-gate-and-multimodal-review.md) | Add graded Cascade scoring (1–5), multimodal reviewer input, and optional verify gate | P2 | M | MED | 001 | REDUCED to step 2, see its re-audit |

Order agreed after Plan 001:
1. security: a project's `./miso.toml` must not choose the programs Miso runs (`[cli]`, and anything else that names a command) — DONE;
2. `ctx_tokens`: the last context size instead of the sum of the turn's calls — DONE;
3. images for the reviewers and the escalating agent (Plan 003, step 2) — DONE;
4. risk inherited by short follow-ups (Plan 002, step 3) — DONE.

Status values: `TODO` | `IN PROGRESS` | `DONE` | `BLOCKED (<reason>)` | `REJECTED (<rationale>)`

---

## Dependency Notes

- **001 must land first**: it introduces per-agent turn tracking (`seen`) in `history::Stored` / `Thread` and wires `fusion::Input.{exchanges, changed_files, handoff_chars}` in `src/serve/exec.rs`.
- **002 builds on 001**: it extends `history::Stored` / `Thread` with per-agent timestamps (`last_turn_at`) for cache-TTL continuity and consumes the `input.exchanges` populated in 001 for multi-turn signal classification.
- **003 builds on 001** (independent of 002): it extends `src/serve/turn.rs`, `src/headless.rs`, and `src/fusion/{verdict,prompts,orchestrator}.rs` after 001 stabilizes `turn.rs`.

---

## Re-Audit Checklist for Claude (Before Coding)

1. Run `git status` and `git diff --stat 8dc92e4..HEAD` — confirm whether any in-scope file has moved since `8dc92e4`.
2. Run `cargo test --locked` once as a clean baseline before making any edits.
3. Re-read `docs/ideas.md` and `docs/plans/fusion-router.md` to ensure no naming or config key conflicts with already-planned ideas (especially `review_rounds`, `skip_review`, `fusion-table.toml` version `1`).
4. Verify backward compatibility of `<state>/serve/threads/<id>.json`: every new field on `history::Stored` MUST carry `#[serde(default)]` so existing threads on disk keep loading cleanly.
5. Verify `Eco` parity: per `table.toml` and `docs/ideas.md`, `Tier::Eco` must never go through the fusion table or continuity engine.

---

## Findings Considered and Deliberately Rejected / Deferred

- **Full MCP server inside `miso serve` for `t3_thread_read`/`t3_thread_search`**: Not worth the complexity. Writing a redacted `<state>/serve/threads/<id>.md` file and giving the incoming agent its path + omitted turn indices gives `claude`, `codex`, and `agy` native on-demand `grep`/read with zero MCP protocol surface.
- **Trained ML fallback ranker (the reference router style)**: Not worth doing locally — Miso lacks tens of thousands of labeled multi-tenant telemetry runs; the existing `learn.rs` 30-day local scoring + `health.rs` cooldown + ordered `table.toml` is the right scale.
- **`--worktree`**: rejected here first, then asked for and done on 2026-12-27 (`src/worktree.rs`, branch `feat/fusion-t3`).
- **Web/Mobile UI, or remote daemon (`t3 up` style)**: Out of scope for Miso. Use **T3 Code** as a complementary GUI tool when mobile monitoring is needed; keep Miso focused as the fast terminal daily driver.
- **Third-party OAuth scraping for Claude Pro/Max or Antigravity**: Violates vendor ToS and `CONTRIBUTING.md`'s zero-credential-handling rule. Always drive official `claude`, `codex`, and `agy` CLIs.
- **Mid-turn / per-tool-call model switching**: Not possible across isolated external CLI processes without rewriting each CLI's harness; instead rely on `ROUTER_MODE` native subagent delegation inside the holding CLI (already detected by `continuity::native_router`).
