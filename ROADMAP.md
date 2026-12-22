# Roadmap

What Footprints does today, what comes next and what is deliberately left for later. The
[CHANGELOG](CHANGELOG.md) records what each release actually shipped.

## Done

| Area | What works |
| --- | --- |
| Ledger | SQLite actions plus a BLAKE3 and zstd blob store. Undo with a conflict check, session undo that simulates every step first and undo of an undo. On macOS and Linux an undo works through a handle on the target's folder, so a folder swapped for a symlink cannot redirect it. The Windows read-only attribute is restored |
| Hook adapters | Claude Code, Cursor, OpenAI Codex CLI and Gemini CLI, each from its own documented hook payload. See the [coverage table](docs/agents/README.md#hook-coverage-per-native-adapter). `footprints install <agent>` adds the hooks to the agent's settings after showing the change and asking |
| Wrapper | `footprints run` for any agent, with APFS `clonefile` pre-images on macOS, `FICLONE` reflinks on Btrfs, XFS and bcachefs and a plain copy everywhere else |
| Daemon | `footprints daemon`, an opt-in recorder for changes made by any process under a list of roots. FSEvents on macOS, inotify on Linux with optional fanotify, ReadDirectoryChangesW on Windows with an optional USN journal reader |
| Platforms | macOS, Linux and Windows, all three tested in CI with a real end-to-end run |
| Interfaces | The CLI, an MCP server with no force option and OpenTelemetry GenAI export |
| Pruning | `footprints prune` by age, date, session, agent or a size budget, with a dry run by default, an archive in the Trash and `footprints import` to restore it. `footprints budget` keeps the data folder within a size automatically, checked at most once a day after a command. Not offered over MCP |
| Menu bar app | A minimal Tauri app in [`app/`](app/README.md) with today's changes and an undo button. Since 0.4.0 it runs on macOS, Windows and Linux, is tested in CI on all three and ships unsigned with each release as a macOS zip, a Windows installer, a `.deb` and an AppImage |
| Release | A release workflow that builds binaries for macOS (arm64 and x86_64), Linux (x86_64 and aarch64) and Windows (x86_64) with sha256 sums, attaches them to the release and publishes to crates.io. It first ran for v0.2.0. The same workflow fills the Homebrew formula in `zaccesss/homebrew-tap` from those sums and opens the winget pull request for each new version. Every release file carries a signed build provenance attestation. CI checks both lockfiles against the RustSec advisory database every week |

## Next

- A signed and notarised menu bar app. Signing needs an Apple Developer account and a Windows
  code signing certificate, which the project does not have yet.
- The menu bar app on GTK 4 for Linux, once Tauri's Linux backend moves to it. That drops the
  unmaintained GTK 3 bindings and the glib 0.18 advisory described in the
  [menu bar app guide](docs/menu-bar-app.md#linux-and-gtk-3).
- The winget package `zaccesss.Footprints`. Its manifests are in
  [`packaging/winget/`](packaging/winget) and the first version is
  [pending review in the winget repository](https://github.com/microsoft/winget-pkgs/pull/471542).
  Later versions are submitted by the release workflow once it is accepted.

## Deliberately later

- **ReFS block cloning on Windows.** It needs cluster-aligned extents and a pre-sized sparse
  target, which is a lot of machinery for a pre-image. Windows copies files instead.
- **fanotify with file handles (`FAN_REPORT_FID`).** It would report creates and deletes with
  the process behind them, but resolving the handles needs `CAP_DAC_READ_SEARCH` as well. The
  daemon reads close-after-write events only. inotify supplies the rest.
- **Reading the USN journal from before the daemon started.** The journal keeps changes made
  while nothing was watching, but none of them would have a pre-image. They would add noise
  without anything to undo.
- **A background service.** The daemon runs in the foreground until stopped. Installing it as a
  launchd agent, a systemd unit or a Windows service is left to each user until the daemon has
  had more real use.
- **Policies, dry runs and a team server.** These are ideas from the design, not commitments.
  They wait until the single-machine ledger format is stable.
- **Client libraries for Python and Node.** They would freeze the ledger's wire format, so they
  come after it settles.
