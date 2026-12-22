# Contributing

Bug reports, fixes and new agent adapters are welcome. Footprints is young, so a short issue before
a large pull request saves wasted work on both sides.

## What belongs here

- Bug fixes, above all anything where an undo restores the wrong bytes or loses a change
- Hook adapters for other agents that have pre and post tool hooks
- Capture improvements for macOS, Linux and Windows that keep the "refuse on conflict" rule
- Clearer output, error messages and docs

## What does not belong here

- Anything that sends ledger data off the machine by default
- An undo that skips the conflict check without `--force`
- Changes that make an action look reversible when it is not

## Building and testing

```sh
cargo fmt --all --check
cargo clippy --all-targets --locked -- -D warnings
cargo test --locked --no-fail-fast
cargo build --release --locked
bash scripts/e2e.sh target/release/footprints
```

CI runs the same checks with the same flags on Ubuntu, macOS and Windows. A change under `app/`
also needs the menu bar app's own checks, which CI runs on all three platforms:

```sh
cargo clippy --manifest-path app/src-tauri/Cargo.toml --all-targets --locked -- -D warnings
cargo test --manifest-path app/src-tauri/Cargo.toml --locked
```

CI also runs `cargo deny check advisories` on both lockfiles, `Cargo.lock` and
`app/src-tauri/Cargo.lock`, against the RustSec advisory database. `deny.toml` lists each accepted
advisory with its reason, so a new dependency or update that brings in an advisory fails that job
until it is fixed or accepted there.

On Windows the tests drive the wrapper with small `sh` scripts, so Git for Windows' `usr\bin` must
be on the `PATH`. The tests create temporary directories and set `FOOTPRINTS_HOME` to one, so they
never touch a real ledger. New tests should do the same. A change to capture or undo needs a test
that checks the restored bytes, not only the exit status.

## Layout

| Path | What it holds |
| --- | --- |
| `src/main.rs` | The command line interface, built with clap |
| `src/lib.rs` | The library root, which embeds the example hook configs |
| `src/store.rs` | The SQLite ledger, its lock and the action model |
| `src/blob.rs` | The content-addressed blob store |
| `src/snapshot.rs` | Directory walks, file images and manifests |
| `src/hook.rs` | The hook adapters for Claude Code, Cursor, Codex CLI and Gemini CLI |
| `src/run.rs` | The `footprints run` wrapper and `footprints recover` |
| `src/daemon.rs` | The `footprints daemon` recorder and its fanotify and USN journal readers |
| `src/platform.rs`, `src/signals.rs` | Everything that differs between macOS, Linux and Windows |
| `src/undo.rs` | Undo, conflict checks and session undo |
| `src/prune.rs` | `footprints prune` and `footprints import` |
| `src/budget.rs` | The automatic size budget, `footprints budget` |
| `src/install.rs` | `footprints install`, which adds the hooks to an agent's settings file |
| `src/diff.rs`, `src/output.rs` | Diffs and readable output |
| `src/export.rs` | OpenTelemetry export |
| `src/mcp.rs` | The MCP server |
| `hooks/` | The example hook config for each agent, which `footprints install` writes |
| `docs/` | The user guides, with `docs/commands.md` written from the real `--help` output |
| `tests/` | Integration tests that drive the real binary |
| `scripts/e2e.sh` | One end-to-end run of a built binary, used by CI on every platform |
| `app/` | The menu bar app, a separate Tauri crate. See [app/README.md](app/README.md) |
| `packaging/` | The Homebrew formula and winget manifest templates and the script that fills their checksums |

## How to contribute

1. Open an issue with the bug report or feature request form.
2. Create a branch named `fix/<short-description>` or `feat/<short-description>`.
3. Make the change with tests and run the checks above.
4. Add a line under `Unreleased` in [CHANGELOG.md](CHANGELOG.md) for anything a user would notice.
5. Open a pull request with the template and describe what changed and why.

Code comments explain why something is done, not what the line does. Output must stay readable
without colour: see [ACCESSIBILITY.md](ACCESSIBILITY.md).

## Using AI

Every pull request declares whether AI was used, following the
[AI policy](https://github.com/zaccesss/ai-policy) (also on
[isaacadjei.me/ai-policy](https://isaacadjei.me/ai-policy)). The pull request template asks for it.

## The shared guide

> [!NOTE]
> One shared contributing guide covers every project here:
> [zaccesss/contribute](https://github.com/zaccesss/contribute), also on
> [isaacadjei.me/contribute](https://isaacadjei.me/contribute). This file takes precedence where
> the two differ.
