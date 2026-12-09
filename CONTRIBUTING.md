# Contributing to Miso

Thanks for your interest in contributing to Miso!

## Local Verification

Run the full check suite from a clean checkout before opening a pull request:

```sh
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked
cargo build --release --locked
```

All unit and end-to-end tests (`tests/e2e.rs`) use local fakes (`tests/fake/claude`) and an in-process mock server - no live accounts, API keys, or network access are required.

## Architectural Guidelines

- **No shell execution for agents**: Always launch `claude`, `codex`, and `agy` via explicit `argv` (`std::process::Command`), never through `sh -c`.
- **Zero credential handling**: Miso must never read, copy, store, or transmit agent CLI tokens, cookies, or authentication files.
- **Route and supervise only**: Miso picks `(agent, model, effort)`, tracks process lifecycle, and coordinates handoffs; the coding agent owns code generation, editing, and native sessions.
- **Deterministic safety guardrails**: Safeguard-bypassing flags (`--dangerously-*`, `--yolo`, `bypassPermissions`, `danger-full-access`) remain forbidden in profile `extra_args`; permission levels are controlled exclusively through `[chat] permissions` and session controls.
- **Self-contained tests**: Never make tests depend on gitignored build artifacts, user home configuration, or external network calls.
- **Clean commits**: Use concise, imperative lowercase [Conventional Commits](https://www.conventionalcommits.org/) in English (e.g., `feat(chat): support sticky quota threshold`, `fix(quotas): handle reset timestamps`).

## Reporting Bugs

Please include:

1. Your OS, terminal emulator, and `rustc --version`.
2. Sanitized output of `miso doctor` and relevant CLI versions (`claude --version`, `codex --version`, `agy models`).
3. Minimal reproduction steps and the expected vs. actual behavior.

## License

By contributing, you agree that your contributions are licensed under the project's terms (MIT OR Apache-2.0).
