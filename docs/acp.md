# Add more agents over ACP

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
