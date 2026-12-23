# Recorded CLI outputs

Raw stdout of the real agent CLIs in headless mode, replayed line by line through the
matching adapter by `src/adapters/replay.rs` (`cargo test replay`).

| Agent | CLI version | Command (prompt on stdin unless noted) |
| --- | --- | --- |
| claude | 2.1.332 | `claude -p --output-format stream-json --verbose --permission-mode plan` |
| codex | codex-cli 0.174.0 | `codex exec --json -c 'sandbox_mode="read-only"' -` |
| antigravity | agy 1.5.27 | `agy --print=<prompt> --output-format stream-json --mode=plan` |

Recorded on 2026-12-10, from an empty temp directory holding only `hello.txt`
(`banana split is the content`; for codex, an untracked subfolder of a git checkout, since
`codex exec` refuses to run outside a git repository). Read-only permission levels only
(the `read` level of `headless_permission_args`, plan mode for claude), no bypass flags.

Cases:

- `reply_ok`: "Reply with the single word ok."
- `read_file`: "Read hello.txt and tell me its first word."

agy in plan mode answers by writing an implementation plan instead of reading the file, so
its `read_file` case shows a `run_command` and a `write_file` step rather than the answer.

## ACP

`acp/*.jsonl` hold the agent-to-client messages of one `initialize`, `session/new`,
`session/prompt` exchange (JSON-RPC over stdio, one message per line), replayed through
`adapters::acp::parse_line`.

| File | Agent | Case |
| --- | --- | --- |
| `agy_prompt` | `agy acp` 1.5.28 | "Read a.txt and tell me its content in one word. Then try to create b.txt containing x." in a throwaway git directory (agy did not ask for permission: the default mode follows the user's agy settings) |
| `gemini_session_error` | `gemini --acp` 0.67.0 | `initialize` answers, `session/new` is refused ("no longer supported" for personal accounts), so no prompt turn exists |

Scrubbed like the others (work dir to `/tmp/work`, session ids and tool call ids replaced, the
account tier name replaced, the user's installed skills removed from `available_commands_update`).

## Scrubbing

Applied with a small script over every JSON value, then the files were inspected by hand:

- home directory and user name replaced by `/home/user` and `user`; the working directory
  by `/tmp/work`;
- email-shaped strings replaced by `user@example.com` (none were present);
- Claude `system/init`: the tool, slash command, skill, plugin, agent and MCP server lists,
  capabilities, memory path and socket path replaced by minimal placeholders;
- thinking signatures replaced by `SIGNATURE`, Anthropic message and request ids by
  `msg_PLACEHOLDER` and `req_PLACEHOLDER`.

Structure and field names are unchanged. Session ids, uuids and the quota figures
(`utilization`, `resetsAt`) are real but not personal.

## Re-recording

Run each command above from a fresh empty directory with `hello.txt` in it, feed the prompt,
redirect stdout to a file, scrub it as described, save it as `<agent>/<case>.jsonl` and
update the ids and numbers asserted in `src/adapters/replay.rs`. Each run uses a little
of your quota.

## What the streams say about limits

- claude: `rate_limit_event` lines with `five_hour` and `seven_day` windows (parsed).
- codex: nothing; `codex exec --json` has no rate-limit field. Quotas come from
  `codex app-server` (see `src/quotas.rs`).
- agy: nothing.

## Subagents

`claude/subagent.jsonl`, `codex/subagent.jsonl` and `antigravity/subagent.jsonl` were recorded on
2026-12-23 (claude 2.1.352 with haiku, codex 0.179.0 with luna, agy 1.6.3 with Gemini Helium)
from a throwaway folder of four files, asked to use the CLI's own subagent
("Explore", "fast_explorer", "research") to list them and count them. Streaming deltas, thinking
blocks and the init tool lists were dropped, paths were made generic; every other line is as
printed. They show what each CLI reports about its subagents:

- claude: `system` events `task_started` / `task_progress` (activity, exact token total) /
  `task_notification` (status); the `Agent` call itself returns "Async agent launched" at once.
- codex: only the `collab_tool_call` item of `spawn_agent` (receiver thread id, no prompt, no
  state, no end).
- agy: a `subagent` step (`type_name`, `role`, `initial_prompt`), acknowledged at once; its answer
  comes back as a `system_message` step.
- agy `subagent_parallel.jsonl` is not a recording: it is the real `subagent` turn with a second
  parallel subagent (hand-edited, same step shapes). The `system_message` steps carry no subagent
  id, so each one ends the oldest running agent only.
