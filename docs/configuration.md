# Configuration

## Permissions

The default is `chat.permissions = "all"`: no sandbox, nothing asked, and agents act as you. Set `read`, `edits` or `auto` to restrict them. Agents write their working files in a `.sr/` folder of the project, which git ignores.

Permission levels (`chat.permissions`: `read`, `edits`, `auto`, `all`) are enforced by each CLI, and each CLI supports only some of them (claude: all four; codex and agy: `read`, `edits`, `all`). A level an agent lacks runs as the nearest stricter one it has. If it only has looser ones, it runs as the nearest looser one and Miso warns (chat notice, `miso route`). Set `chat.strict_permissions = true` to stop routing to such an agent instead; `miso route` gives the reason. `miso doctor` prints the agent by level table (native, stricter, looser).

## How routing decides

Configuration lookup order: `--config <file>` → `$SR_CONFIG` → `./miso.toml` → `~/.config/miso/config.toml`. See [`config.example.toml`](../config.example.toml) for profiles, permissions, sticky routing, and selector setup (CLI subscription or Anthropic/OpenAI-compatible API).

Obvious routes are resolved locally, without a selector call. Each `[[rule]]` has `contains` (case-insensitive substrings, any of them) and a `profile`; rules are checked in order and the first admissible match wins. Otherwise, if exactly one agent has at least `avoid_below_pct` (default 20) percent quota left, it is chosen. Anything else goes to the selector. `miso route` shows the reason of each decision.

## Handoff between agents

Miso keeps the active session going and hands the context to the next agent: a short task state, the files changed and the latest exchanges.
