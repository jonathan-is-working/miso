<div align="center">

# 🌱 Miso

**Route every coding prompt to the right CLI agent: Claude Code, Codex, or Antigravity.**

[![CI](https://github.com/jonathan-is-working/miso/actions/workflows/ci.yml/badge.svg)](https://github.com/jonathan-is-working/miso/actions/workflows/ci.yml)
[![Rust 1.88+](https://img.shields.io/badge/Rust-1.88%2B-b7410e)](#quick-start)
[![License: MIT or Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue)](#license)

Miso plugs into the Codex CLI: you keep its interface, and Miso decides which of your agents does the work,
with your remaining quota in mind.

![A Miso conversation: Claude Sonnet fixes a bug, then Codex is called as the judge of the change](assets/screenshots/conversation.png)

<sub>Miso on the `high` tier: it gives the bug to Claude Sonnet, then has Codex review the change.</sub>

</div>

## How it plugs into Codex

```text
Codex CLI (the interface)  ->  Miso (routing, context, review)  ->  claude | codex | agy
```

`miso` starts a local server that speaks the Codex app-server protocol, then opens the Codex CLI on it. You keep the Codex interface; each prompt runs in the official CLI of the agent Miso picked, on the subscription you are already signed in to.

`/model` lets Miso choose, or pins a model of Claude, Codex or Antigravity yourself:

| Pick a family | Or a Miso tier |
| :---: | :---: |
| ![The model picker: Miso, Claude, Codex, Agy and other models](assets/screenshots/models.png) | ![The Miso tiers: standard, high, max and eco](assets/screenshots/tiers.png) |

`/dashboard` shows what is left and what each model did:

![The /dashboard screen: quota left and reset times of Claude, Codex and Agy, models used this week and Miso activity](assets/screenshots/dashboard.png)

The screenshots show the [Miso build of the Codex interface](docs/guide.md#miso-tui) (`scripts/build-tui.sh`). Without it, `miso` opens the Codex CLI you have installed.

## What Miso adds

- **Routing** - each prompt goes to the cheapest class of agent that can do it. Quota left, rate limits and failures count, and the agent already holding the conversation is kept while it fits.
- **Context transfer** - when another agent takes over, it is told the turns it did not see, and only those. The amount adapts to the room it has left, common secret formats are masked, and the full record stays searchable when something had to be cut.
- **Cross-review** - on the `high` and `max` tiers, a model from another vendor reads the change. A rejected draft is put back and a stronger agent takes over.
- **Failover** - when an agent hits a limit or crashes before writing anything, another one takes the turn.
- **Worktrees** - a conversation can work in its own git worktree, then you review and merge.
- **One dashboard** - `/dashboard` shows, without leaving the conversation, the quota left on Claude, Codex and Antigravity, what each model did this week and how the reviews went.

## Quick Start

You need Linux or macOS, [Rust](https://rustup.rs) 1.88 or later, the `codex` CLI (it draws the interface; tried with 0.179 and 0.180), and at least one logged-in CLI (`claude`, `codex` or `agy`). Choosing an agent can take a small model call on your subscription.

**Before you run it.** The default is `chat.permissions = "all"`: no sandbox, nothing asked, and agents act as you. Set `read`, `edits`, `auto` or `ask` to restrict them.

```sh
git clone https://github.com/jonathan-is-working/miso.git
cd miso
cargo install --path . --locked
mkdir -p ~/.config/miso
cp config.example.toml ~/.config/miso/config.toml
```

Edit the models and profiles in that file. Then check your setup, go to any repository and start talking:

```sh
miso doctor
cd <YOUR_REPOSITORY>
miso
```

[Guide: commands, permissions, routing and worktrees](docs/guide.md) | [Add more agents](docs/acp.md)

## Inspiration and sources

Miso is an independent project, not affiliated with any of these.

- **GitHub HydraFusion and Copilot Fusion** are where the ideas of the Miso router come from: the single, cascade and critique patterns, the standard, high and max tiers, and keeping the main conversation on one model to reuse its cache. Miso applies them across separate CLIs and subscriptions.
  - [Project HydraFusion: frontier quality via multi-model orchestration](https://github.blog/ai-and-ml/github-copilot/project-hydrafusion-frontier-quality-via-multi-model-orchestration/)
  - [About GitHub Copilot Fusion](https://docs.github.com/en/copilot/concepts/models/copilot-fusion)
  - [Copilot Fusion announcement](https://github.blog/changelog/2026-10-28-route-and-orchestrate-models-with-github-copilot-fusion)
- **[T3 Code](https://github.com/pingdotgg/t3code)** showed what one interface over the official CLIs can be: your own subscriptions, changing agent in the middle of a thread, approvals and a worktree per thread. Miso brings that to the terminal.
- **[Codex CLI](https://github.com/openai/codex)** is the interface, through its app-server protocol.
- **[Agent Client Protocol](https://agentclientprotocol.com)** is how [other agents](docs/acp.md) can be added.

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for local checks and architecture rules.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

The PTY key encoding and `vt100` color mapping are adapted from [Agentdeck](https://github.com/alexander-matthew/agentdeck) (MIT), see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
