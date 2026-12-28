<div align="center">

# 🌱 Miso

**Route every coding prompt to the right CLI agent: Claude Code, Codex, or Antigravity.**

[![CI](https://github.com/jonathan-is-working/miso/actions/workflows/ci.yml/badge.svg)](https://github.com/jonathan-is-working/miso/actions/workflows/ci.yml)
[![Rust 1.88+](https://img.shields.io/badge/Rust-1.88%2B-b7410e)](#quick-start)
[![License: MIT or Apache-2.0](https://img.shields.io/badge/license-MIT%20%2F%20Apache--2.0-blue)](#license)

One terminal interface for the coding agents you already subscribe to.
Miso picks who takes each prompt, with your remaining quota in mind.

![The Miso dashboard: live quota gauges for each agent, model usage and routing stats](assets/screenshots/dash.png)

</div>

## Features

- **Stop choosing a model by hand** - "fix this overflow" goes to an agent that fits, and Miso says why.
- **Switch agents without starting over** - the next one gets the context of what you just did.
- **Experiment on a side branch** - give a conversation its own git worktree, then review before you merge.
- **Watch every quota at once** - see what is left on Claude, Codex and Antigravity.

## Quick Start

You need Linux or macOS, [Rust](https://rustup.rs) 1.88 or later, the `codex` CLI (0.179, it draws the interface), and at least one logged-in CLI (`claude`, `codex` or `agy`). Choosing an agent can take a small model call on your subscription.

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

## Contributing

Issues and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md) for local checks and architecture rules.

## License

[MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.

The PTY key encoding and `vt100` color mapping are adapted from [Agentdeck](https://github.com/alexander-matthew/agentdeck) (MIT), see [THIRD_PARTY_NOTICES.md](THIRD_PARTY_NOTICES.md).
