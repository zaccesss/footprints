# Changelog

All notable changes to Footprints are recorded here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/) and the project uses
[Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.5.1] - 2026-12-29

### Fixed

- The Windows binary runs on a machine without the Microsoft Visual C++ Redistributable. It
  needed `vcruntime140.dll` before. On a clean Windows install every command printed nothing.
  The C runtime is now part of the binary. CI runs each Windows build in a container without it.
- The menu bar app moves to Tauri 2.12, which fixes a possible crash on Linux when no X11 display
  can be opened (RUSTSEC-2026-0717). Building the app from source now needs Rust 1.90. The
  command line tool still builds with 1.89.

## [0.5.0] - 2026-12-22

### Added

- `footprints budget <size>` keeps the data folder within a size. A check runs at most once a
  day, after a run, recover, daemon, log, show, diff or undo that footprints itself completed. A
  run counts whatever the exit status of the command it wrapped. The check prunes the oldest
  actions that finished more than 24 hours ago into one archive in the Trash, which
  `footprints import` restores. `footprints budget` shows the budget and what the last check did.
  `footprints budget off` turns it off. The check is skipped while another footprints process has
  the ledger open, holds back for 24 hours after an import and is never offered over MCP. A check
  that finds the data folder over the budget also removes a build folder left by a killed prune,
  even when it then prunes nothing.
- `footprints install <agent>` adds the hooks to the agent's settings file itself. When it asks,
  it shows the change as a diff on standard error just before the prompt. It writes only after a
  yes and keeps a dated backup of the original beside the file. `--yes` writes without asking and
  prints the diff on standard output. `--project` changes the file in the current folder,
  `--file PATH` names any file and `--uninstall` removes the hooks again. Other keys and entries
  keep every byte. A settings folder or file it creates gets the mode the shell's umask gives it.
  An existing file and its backup keep their modes.
- A reinstall refreshes each Footprints entry from the current example but keeps the program the
  entry names (such as a full path, quotes included) and its `--agent` name, which goes at the
  end of the command. A Footprints entry added to a hook takes both from the Footprints command
  in that hook's mixed group when there is one, otherwise from the first Footprints command in
  the file.
- An entry counts as a Footprints entry when its command is `footprints hook pre` or
  `footprints hook post`, with `--from` and `--agent` in any order. The binary can be named by a
  path, a backslash before each space included (`My\ Tools/footprints`, the form macOS Terminal
  gives a dragged-in file). A command that only starts with `footprints hook` is someone else's
  and is kept, such as one chained with `&&` or one where an unquoted `#` starts a shell comment.
- `footprints install` warns on standard error when a Footprints hook in the file runs its
  program from an absolute path with nothing there, once per path. The warning names the file and
  says those hooks cannot start until the path is edited or the hooks are removed with
  `--uninstall` and installed again. It changes neither what is written nor the exit status.
- On Windows the read-only attribute is now recorded with each file change and put back on undo.
  A file the agent made read-only is restored writable, a read-only file the agent deleted comes
  back read-only and undoing the undo puts the agent's attribute back. It is stored in the
  existing mode column as 0444 or 0644.
- `FOOTPRINTS_MAX_BLOB_BYTES` sets the most a stored file copy may expand to when Footprints reads
  it. The default is 8 times the larger of `FOOTPRINTS_MAX_FILE_BYTES` and 32 MiB, which is
  256 MiB unless the file limit is raised. When it is smaller than a command's stored file list,
  `prune` refuses with exit status 3 and names the action and the variable. `recover` keeps such
  a run and its staging area for a later recover.

### Changed

- `footprints install <agent>` without `--print` no longer exits 1. With no terminal and no
  `--yes` it shows the diff and exits 3 with nothing written. `--print` prints the same snippet as
  before, byte for byte.
- `footprints prune --yes` builds its archive while other footprints processes keep working. The
  ledger is held alone only for a short final step, which took under 70 ms for 190 MB of
  history. Hooks no longer wait for a prune to finish.
- When the ledger changes while a prune builds its archive, `prune --yes` refuses with exit
  status 3. Nothing is pruned and no archive is left behind.
- `footprints import` now refuses the data folder itself, an archive from another ledger schema
  and an archive whose command manifest the ledger has lost with exit status 3 and "Nothing was
  imported", like every other import refusal. A path with no ledger.db still exits 1.
- The example hook files under `hooks/` keep LF line endings on a Windows checkout, so the
  embedded snippets match on every platform.
- A multi-line command shows `\n` in the `log` table where it showed a space. A tab shows `\t`.
  `show` keeps the command's own line breaks.
- A folder an undo has to recreate gets the mode the shell that started Footprints would give
  it, such as 0755 under the usual umask 022. It used to be 0700, from the umask Footprints keeps
  for its own files.
- CI checks both lockfiles against the RustSec advisory database with cargo-deny on every pull
  request and every Monday. `deny.toml` lists each accepted advisory with its reason.
- Release builds no longer restore a cache, so every published file is built from a clean state.
- The crates.io release step compiles nothing. A separate job with read access only packages the
  crate and builds it from its `.crate` file. The publish job then uploads it with
  `cargo publish --no-verify`.
- `packaging/fill-checksums.sh` only accepts a 64 character lower case hex sum. It reads the first
  field of a `sha256sum` line, ignores a Windows line ending and no longer writes the sum into the
  winget manifest's header comment.
- Dependency updates: notify 8.2.2, rusqlite 0.43.0 and zstd 0.14.5 in the CLI and in the menu bar
  app. The app keeps its own lockfile, so an update that changes a version requirement in the CLI
  also needs the app's lockfile updated. Otherwise CI's locked build of the app fails.
- Dependabot now updates the menu bar app's own dependencies too.

### Fixed

- On Windows the help and usage lines name the program `footprints`, as on every other platform,
  rather than `footprints.exe`.
- The manual install steps in Getting started and the sample outputs in the MCP and export docs
  used 0.2.0. They now use 0.4.0, the latest release.
- An undo that has to replace or delete a read-only file on Windows clears the attribute first and
  puts it back if that step fails.
- A refused undo now always exits with status 3 and a refusal message. Before, a folder that
  vanished or was replaced during an undo ended with a bare OS error such as "No such file or
  directory" or "Invalid argument" and exit status 1. It could also leave a temporary file or a
  recreated folder behind. A file that keeps changing while the undo reads it is refused the same
  way.
- On macOS and Linux an undo of a file in a folder it cannot enter is refused with exit status 3
  and the message names that folder. This holds whether the file was edited, created or deleted
  and whether the undo is plain, forced or for a whole session. Nothing is marked undone and no
  undo action is recorded. Before, a plain undo there was refused as a conflict that called the
  file absent. A forced undo of a created file exited 0 and marked it undone without deleting it.
  A forced restore or the restore of a deleted file ended with a "Permission denied" error and
  exit status 1.
- A file that cannot be looked at, such as one in a folder that cannot be entered, is no longer
  taken to be absent. Only a missing file or a missing folder on its path counts as absent.
  Anything else is an error that names the file. Before, a file hook that ran while the folder
  could not be entered could record the file as created, so undoing that change deleted a file
  that was there all along. `footprints run` and the shell hook recorded the files of a folder a
  command had locked as deleted.
- A shell command that locks a folder (for example `chmod 000 sub`) is recorded with every change
  outside that folder. The command's note names the folder once with the number of files in it
  that could not be looked at. Those files are never recorded as deleted. Files the command made
  inside the folder before locking it are not seen. Before, `footprints run` and the shell hook
  recorded each file of the locked folder as a reversible delete.
- A file that cannot be read (for example after `chmod 000 notes.txt`) no longer stops the record
  of a shell command. The command's note names it as not recorded and every other change is
  recorded once. A long list of such files is cut to the first five and a count. Before, the
  shell hook printed a hook error, left the command pending and lost the changes after that file.
  `footprints run` exited with status 1 and wrote some changes again each time it retried.
- The shell hook's snapshot before a command skips a file it cannot read and names it in the
  command's note. Before, one unreadable file in a project made every later shell command there
  lose its file changes.
- An interrupted run that cannot be recovered no longer stops every later `footprints run`. It is
  left for a later `footprints recover` with one line that names it and the reason. Other
  interrupted runs are still recovered. Before, every run and `footprints recover` exited with
  status 1 until the cause was gone.
- `footprints run` writes a command's file changes and its finished record in one step. A run
  that cannot finish leaves none of its rows behind, so a later recover never records the same
  change twice.
- A build folder left by a killed `prune --yes` is removed by the next `prune --yes`, even when
  that one finds nothing to prune. A dry run leaves it in place.
- An undo that cannot make a missing folder (no write permission in the folder above, a
  read-only or full disk) now names the folder it was making it in and exits with status 1. A
  session undo reports it as the step where it stopped, with exit status 3. A full disk while it
  writes its temporary file names the file being restored. Before, both ended with a bare error
  such as "Permission denied" or "No space left on device".
- A file whose name is 231 to 255 bytes long can now be restored. The temporary file an undo
  writes beside it takes a shortened copy of the name. Before, the undo failed with "File name
  too long".
- A session undo now reads and checks every stored pre-image before it touches a file, so a
  damaged or unreadable copy refuses the whole undo up front (exit 3) instead of stopping part
  way. A single undo of a damaged copy is a refusal with exit 3 too, naming the action and the
  copy.
- A forced undo of a created file that was already gone no longer reports a delete. It says
  nothing needed removing and records a row that is not offered for undo.
- The conflict message for a created file that is already gone no longer promises that a forced
  undo can be undone. It says the file is gone and that `--force` only marks the action undone.
- A file written into a folder that did not exist yet is recorded under its fully resolved path
  (such as `/private/tmp` on macOS), so it can still be undone.
- A stored hash that is not plain hex no longer crashes an undo message.
- The size recorded for a captured file is the number of bytes actually read. The file cache keeps
  an entry only when that matches the size it was keyed on.
- The `footprints import` line about missing file copies no longer has a run of spaces in the
  middle of the sentence. It now also counts the file copies a restored command's file list
  names.
- `footprints import` no longer says an archive looks restored already when a different action in
  the ledger holds one of its ids, as in a new data directory that recorded something first. It
  now says the archive cannot be restored there and should be kept. Nor does it say so when only
  some of the archive's actions are in the ledger, as after a restored archive is partly pruned
  again. It then names the first missing action and says to keep the archive.
- When the ledger's own copy of a command's file list is damaged, `footprints import` reads the
  archive's checked copy and puts it in place of the damaged one. When the archive has no copy
  either, import stops and imports nothing.
- A command started by `footprints run` keeps the umask of the shell that started it. It used to
  inherit the 077 mask Footprints sets for itself, so the files it created were readable by their
  owner only.
- The daemon records changes under a root that itself sits inside a folder named `target`, `.git`
  or `node_modules`, such as `~/work/target/app`. Only those folders below a root are skipped
  now.
- A daemon that fails to start (a `--snapshot` over the file limit or a source that cannot open)
  no longer leaves a session behind that the next daemon reports as stopped without shutting down
  cleanly.
- An empty `HOME` with `FOOTPRINTS_HOME` unset is now refused with the "HOME is not set" error
  instead of creating the data folder under the current folder.
- `footprints hook --help` prints its help on standard output and exits at once, instead of
  printing it as a hook error and waiting for a payload on standard input.
- A hook argument error is one line on standard error, so a newline in a `--from` value cannot
  start a line that looks like Footprints' own.
- The daemon's line for a file it could not read no longer prints the raw file name and error.
- The Linux fanotify reader now stops at a record shorter than its header, not only at a record of
  length zero.

### Security

- Text an agent chose is now escaped wherever Footprints prints it to a terminal. That covers the
  `log` table, `show`, `diff`, the hook error line, refusals and errors, the skipped lines of a
  session undo, the summaries of run, recover, daemon, prune and import and the daemon's skipped
  line. The MCP undo tool escapes its replies the same way. A file name, command, note, session
  name or file contents can no longer clear the screen, set the window title or clipboard, move the
  cursor, reorder a line with a bidirectional control or hide text behind an invisible filler. A
  name holding a newline can no longer start a line that looks like one of Footprints' own.
- `diff` prints file contents one line at a time with every control escaped apart from the tab. A
  carriage return before a line feed is left out of the display and a lone carriage return shows
  as `\r`, so one line can no longer hide another.
- The MCP `footprints_diff` tool refuses an action that is still pending. `footprints_log` over
  MCP leaves out the pre-image hash and size of a pending action. An agent can no longer read the
  old contents of a file another tool call is about to change.
- Undo on macOS and Linux now works through one handle on the target's folder, opened by walking
  the recorded path without following any symlink. A folder swapped for a symlink before or during
  an undo can no longer redirect a restore or a delete outside the recorded path: the undo is
  refused and nothing outside is touched. The walk only needs permission to enter each folder, so
  an undo still works in a folder the user can enter but not list, such as a drop folder. On
  Windows the folders are checked again right before every write and delete, which narrows this
  race without closing it.
- Capturing a file opens it without following a symlink or waiting on a FIFO and reads only what
  that handle holds. A path swapped for a link or a FIFO after the first look is never read or
  waited on. A file that grows past the size limit while it is read is not stored.
- `footprints import` checks a whole archive before it writes anything. It refuses an archive
  with any of these:
  - an id outside 1 to 2^40 or a repeated one
  - a change that does not come after its command or whose command is not in the archive
  - a row that names a staging folder
  - a malformed file copy hash
  - a row dated more than 10 minutes after this machine's clock
  - a pending call less than a day old
  - a `ledger.db`, blob or blob folder that is a link
  - a blob that does not match its name or expands past `FOOTPRINTS_MAX_BLOB_BYTES`
  - a file list this version of Footprints cannot read

  A crafted archive could otherwise have pointed `footprints recover` at any folder on the disk
  or used up the ids so that nothing more was recorded.
- `footprints import` copies only the file copies its actions use, so an archive cannot fill the
  data folder with copies that prune would never free. The rows are tried in a transaction that is
  rolled back before any copy is made. A copy made before a later failure is kept until the same
  archive is imported, since another action may already use the same bytes. Imports run one at a
  time: a second one is refused while the first runs.
- `footprints recover` and `footprints run` read and remove a staging folder only when it is a
  real folder directly inside the data directory's `staging` folder.
- A post hook never pairs with a pending call more than a day old, so a restored call cannot lend
  its pre-image to a later one.
- Every file and folder under the data directory is created as `0600` or `0700` by explicit mode,
  so it stays private even when the umask is loose (the menu bar app does not change its umask). A
  file an earlier version left readable by others is narrowed when it is next opened. Staged
  copies in `footprints run` are narrowed to `0600` after the clone, since a clone keeps the
  source file's mode. Pruned archives and the file `footprints export -o` creates are private too.
- Stored file copies are read through a capped decoder, so a damaged or crafted blob cannot fill
  memory.
- serde_json 1.0.157 in both lockfiles (RUSTSEC-2026-0649, RUSTSEC-2026-0650 and
  RUSTSEC-2026-0659) and url 2.5.9 in the menu bar app's lockfile (RUSTSEC-2026-0592). serde,
  serde_core and serde_derive 1.0.230 and pin-project-lite 0.2.19 replace yanked versions.
- Every release archive, app bundle and `.sha256` file carries a signed build provenance
  attestation. A separate job that compiles nothing signs them before they are attached, so no
  job that runs dependency code can ask for an OIDC token. Check a file with
  `gh attestation verify <file> --repo zaccesss/footprints`.
- The menu bar app's content security policy also sets `object-src 'none'`, `base-uri 'none'` and
  `form-action 'none'`.
- cookie 0.18.3 in the menu bar app's lockfile. It fixes private cookie nonces that could repeat in
  processes that fork (GHSA-8wcq-xq25-7fhm). The app does not use private cookies.

## [0.4.0] - 2026-11-05

### Added

- The menu bar app on Windows and Linux. It sits in the Windows notification area and in a Linux
  panel through AppIndicator, with a colour tray icon that reads on light and dark taskbars and
  panels. macOS keeps its template icon. Each release attaches the app as a universal macOS zip,
  a Windows NSIS installer and a Linux `.deb` and AppImage, each with a `.sha256` file. They are
  unsigned, so Gatekeeper and SmartScreen warn the first time. CI lints and tests the app on
  macOS, Windows and Linux.
- A screenshot of the menu bar app in the README and in the menu bar app guide.
- A dark and a light banner and a dark social preview image in `assets/`, beside the light one.

### Changed

- The release workflow writes the Homebrew formula straight to the tap's main branch as a Zac Bot
  commit instead of opening and merging a pull request.

## [0.3.0] - 2026-11-05

### Added

- `footprints prune`, which removes old history by `--older-than`, `--before`, `--session`,
  `--agent`, `--all` or a `--max-size` budget that gives up the oldest sessions first. It prints
  what it would remove and changes nothing without `--yes`. The pruned actions and their file
  copies go to the Trash (the Recycle Bin on Windows) as one archive folder unless
  `--permanent` is given. A file copy that a remaining action still uses is never deleted. The
  ledger is vacuumed afterwards. Sessions still being recorded are kept. A command and its
  file changes are pruned together. Prune is not offered over MCP.
- `footprints import`, which restores a pruned archive with every action's original id and
  refuses an archive that was already restored.
- `locks/ledger.lock`, held shared by every process with the ledger open, so `footprints prune
  --yes` refuses while a run, the daemon, the MCP server, the menu bar app or a hook is using
  the ledger.
- `FOOTPRINTS_TRASH_DIR`, a folder that prune archives go to instead of the system Trash.
- `CLICOLOR_FORCE`, which turns colour on through a pipe. `NO_COLOR` and `--no-color` still turn
  it off.
- A screenshot of a real Footprints run in a real terminal in the README and the getting started
  guide, with full alt text. The transcript is also kept as text in `assets/demo/demo.txt`.
- crates.io and Homebrew badges in the README, plus `winget install zaccesss.Footprints` in the
  install table, which works once the first winget submission is accepted.
- winget manifest templates in `packaging/winget/` for the package `zaccesss.Footprints`, with
  `zaccesss` as its publisher and author. `packaging/fill-checksums.sh` fills them as well as
  the Homebrew formula and takes an optional folder of `.sha256` files.
- `packaging/README.md`, the manual fallback for Homebrew and winget.
- Two release workflow jobs. `homebrew` fills the formula from the release's sums and sends it
  to `zaccesss/homebrew-tap` through the GitHub API, as a Zac Bot commit on a `footprints-X.Y.Z`
  branch and a squash-merged pull request. A failed tap update is a warning in the run summary
  and never fails the run. `winget` opens the pull request for the new version in
  `microsoft/winget-pkgs` through winget-releaser. Each skips with a note in the run summary when
  its secret (`TAP_TOKEN` or `WINGET_TOKEN`) is missing. The winget job also skips until the
  package exists in winget.

### Fixed

- The workflows README now gives the right wait for a release (10 minutes) and names `attach`
  as the only job that writes to the repository.

## [0.2.0] - 2026-11-05

### Added

- Windows support. The data directory defaults to `%LOCALAPPDATA%\footprints`. Paths with drive
  letters, forward slashes and the `\\?\` prefix are stored in one normal form. Run locks use
  `LockFileEx` through `File::lock`. A killed wrapper is detected with `OpenProcess`. The
  wrapper survives `Ctrl+C` and `Ctrl+Break` while its child runs. On a console close it records
  in the seconds Windows allows. The file cache uses the NTFS file index and change time.
- `footprints daemon`, an opt-in recorder for changes made by any process under a list of roots.
  It uses FSEvents on macOS, inotify on Linux and ReadDirectoryChangesW on Windows. `--fanotify` on
  Linux names the process behind each write and `--usn` on Windows also reads the NTFS change
  journal. `--snapshot` keeps a pre-image of every file from the start. Changes another tier
  already recorded are joined to it rather than recorded twice. A file moved in from outside a
  root is never deleted on undo. Lost events trigger a walk of every root.
- Hook adapters for Cursor, OpenAI Codex CLI and Gemini CLI through `footprints hook pre --from`
  and `footprints hook post --from`, with `footprints install cursor|codex|gemini --print`.
  Codex `apply_patch` calls record every file named in the patch. Cursor's Write and Delete
  tools are recorded through `preToolUse` and `postToolUse` with a real pre-image. An
  `afterFileEdit` that no `preToolUse` saw gets a pre-image rebuilt from the edit text only
  when it can be proved exact.
- A minimal menu bar app in `app/` built with Tauri 2. It lists today's changes and undoes one
  with the same conflict check as the CLI. Its own undo records are listed too, so an undo made
  from the app can be taken back there. It is unsigned.
- The Footprints mark: a trail of two filled steps and a hollow one, in `assets/` as light, dark,
  automatic and one-colour SVGs plus a lockup with the name. The README header shows it. The
  menu bar app uses it as its template tray icon and its app icon.
- Linux pre-images use a `FICLONE` reflink where the file system supports it.
- `scripts/e2e.sh`, an end-to-end run of a built binary that checks the restored bytes.
- Release binaries for macOS (arm64 and x86_64), Linux (x86_64 and aarch64) and Windows (x86_64)
  with sha256 sums, attached to each GitHub release by a new release workflow. The same workflow
  publishes to crates.io through Trusted Publishing and skips a version that is already there.
- A Homebrew formula template for `zaccesss/homebrew-tap` and `packaging/fill-checksums.sh`.
- ROADMAP.md, with what is done, what is next and what is deliberately later.
- The Claude Code hooks record `PowerShell`, Claude Code's native Windows shell tool, the same way
  as `Bash`. Release archives carry the `docs/` folder so the README's links work offline.

### Changed

- CI runs on Windows as well as Ubuntu and macOS, runs the end-to-end script on all three, builds
  every release target and builds the menu bar app on macOS.
- `..` at the root of an absolute path now stays at the root when a path is normalised.
- CI pins every action to a commit and passes the minimum Rust version as a toolchain input, so Dependabot can bump the actions without changing the Rust version.
- The README is now a short overview. The detail moved into a new `docs/` folder with pages
  for getting started, capture, undo, every command, MCP, export, data and privacy and the menu
  bar app, plus a setup guide for each supported agent and for agents without a native adapter.

## [0.1.0] - 2026-11-05

### Added

- A SQLite ledger of agent actions with a content-addressed blob store. Each file image is stored
  once under its BLAKE3 hash and compressed with zstd. The data directory is `FOOTPRINTS_HOME`,
  defaulting to `~/.local/share/footprints`.
- Five action kinds: `file_write`, `file_create`, `file_delete`, `command` and `network`. Commands
  and network calls are always marked not reversible.
- `footprints log` with session, agent and kind filters plus `--json`.
- `footprints show` and `footprints diff`, a unified diff from pre-image to post-image.
- `footprints undo` for one action and `undo --session` for a whole session in reverse order. An
  undo refuses with exit status 3 when the file changed since it was recorded. On the command
  line `--force` overrides the check only when the current contents can be stored first. Those
  contents are kept in the ledger. The file is checked again just before the restored copy is
  renamed into place.
- Session undo simulates every step first (conflicts, missing pre-images, parent directories and
  a file that replaced a directory) and changes nothing if any step fails. Each undo command
  records its actions in its own `undo-` session. Undoing an undo makes the original change
  undoable again.
- The Claude Code hook adapter, `footprints hook pre` and `footprints hook post`, covering Write,
  Edit, MultiEdit, NotebookEdit, Bash, WebFetch and WebSearch. `PostToolUseFailure` is handled
  too, so a failed call still records its file changes.
- Symlinks are recorded as changes but marked not reversible, so an undo never deletes a file
  that replaced one.
- `footprints install claude-code --print` and `hooks/claude-code/settings.example.json`.
- `footprints run`, a wrapper for any agent. It clones the watched directory with APFS
  `clonefile` on macOS, runs the child there, watches it while the child runs and records every
  created, changed and deleted file. It survives `SIGINT`, `SIGQUIT`, `SIGHUP` and `SIGTERM`
  while the child runs and refuses to watch a directory another run is already watching.
- `footprints recover`, which records a run that was killed outright from its staging area.
- Bash hook snapshots stop at 256 MiB of new content or 10 seconds so the agent is never held
  up. The command's note says when its file changes were not recorded.
- `footprints export --otel`, OTLP JSON spans following the OpenTelemetry GenAI conventions.
- `footprints mcp`, an MCP server over stdio with `footprints_log`, `footprints_diff` and
  `footprints_undo`. The undo tool has no force option, so an agent can never overwrite newer
  work.
- Private storage: a `077` umask, `0700` directories and `0600` blobs and ledger.
- CI on Ubuntu and macOS running format, Clippy, tests and a release build, plus a check on the
  minimum supported Rust version, 1.89.

[Unreleased]: https://github.com/zaccesss/footprints/compare/v0.5.1...HEAD
[0.5.1]: https://github.com/zaccesss/footprints/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/zaccesss/footprints/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/zaccesss/footprints/compare/v0.3.0...v0.4.0
[0.3.0]: https://github.com/zaccesss/footprints/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/zaccesss/footprints/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/zaccesss/footprints/releases/tag/v0.1.0
