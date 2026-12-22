# Data and privacy

Everything Footprints records stays on the machine. Nothing is sent anywhere: there is no
telemetry, no account and no network code outside what an agent itself does. This page lists
what is stored, where and who can read it.

## Contents

- [The data directory](#the-data-directory)
- [What is stored](#what-is-stored)
- [Permissions](#permissions)
- [Settings](#settings)
- [Secrets in the blob store](#secrets-in-the-blob-store)
- [Removing data](#removing-data)

## The data directory

| Platform | Default |
| --- | --- |
| macOS and Linux | `~/.local/share/footprints` |
| Windows | `%LOCALAPPDATA%\footprints` |

`FOOTPRINTS_HOME` replaces the default. Every command, every hook, the daemon and the
[menu bar app](menu-bar-app.md) read it, so an agent's hooks need the same value as the terminal
that reads the log. A wrapper or daemon root inside the data directory is refused.

## What is stored

| Path | Contents |
| --- | --- |
| `ledger.db` | A SQLite database in WAL mode, with the `-wal` and `-shm` files beside it while open. One row per action: time, agent, session, kind, target path, command text or URL, tool, call id, the agent's stated intent, notes, the hashes, sizes and mode of the pre-image and post-image, whether it can be undone and links to its parent command and any undo. A `file_cache` table maps a path, size and times to the hash of its contents, so later snapshots skip unchanged files |
| `blobs/` | Every file image once under its BLAKE3 hash, compressed with zstd. Identical contents across actions take the space of one copy |
| `staging/` | The wrapper's copies of a watched directory while a run is in progress. Recorded runs are cleaned up. An orphan is removed after an hour |
| `locks/` | One lock per running wrapper, so two runs never watch the same directory. `ledger.lock` is held shared by every process that has the ledger open. `footprints prune --yes` and the size budget check hold it alone only for their short final step. `prune.lock` and `import.lock` let only one prune and one import run at a time and `daemon.lock` only one daemon. `budget.lock` is held while `budget.json` is read and changed, so two changes never undo each other |
| `pruning/` | The archive a prune is building. It is removed when the prune ends and by the next `prune --yes` or over-budget check if a prune was killed, whether or not that one prunes anything |
| `budget.json` | The size budget set with `footprints budget`, when it was set, the time of the last import and what the last automatic check did (sizes, counts, the archive name and any reason it skipped). Removed by `footprints budget off` |

Shell commands are stored as their full command text, which can include anything typed on the
command line. Web calls are stored as their URL or search query. For Gemini CLI's `web_fetch`
that is the whole prompt, which holds the URLs.

Text an agent chose (a file name, a command, a note, a session name or file contents) is printed
to a terminal with every control character shown as an escape such as `\x1b` or `\u{202e}`, so it
cannot move the cursor, clear the screen or forge a line. `--json` output and
`footprints export --otel` printed to the terminal are escaped as JSON only: C0 controls become
`\u001b` and similar, but C1 controls and bidirectional characters pass through as they are. A
terminal that prints the JSON raw can still act on them, so read it through a JSON tool rather
than printing it.

## Permissions

On macOS and Linux every folder Footprints creates for its own data is given mode `0700` and
every file `0600` at the moment it is created, so nothing depends on the umask. That covers the
ledger with its `-wal` and `-shm` files, the lock files, blobs, `budget.json`, staged copies in a
`footprints run`, pruned archives and a file `footprints export -o` creates. A clone keeps the
source file's mode, so each staged copy is narrowed straight after it is made. An existing export
file keeps its mode. A ledger or lock file an earlier version left readable by others is narrowed
the next time it is opened. The data directory itself is set to `0700` when its ledger is first
created and keeps the mode its owner gives it after that. The `locks` and `blobs` folders inside
it are set back to `0700` whenever they are opened. The CLI also runs with a `077` umask as a
second guard. A command started by `footprints run` gets back the umask of the shell that started
it, so the files it creates are exactly what they would be without Footprints.

What belongs to the user is treated differently. A folder an undo has to recreate gets the mode
the umask gives any new folder. A settings folder or file `footprints install` creates follows the
umask too, while an existing settings file and its backup keep their modes.

On Windows the default data directory sits under `%LOCALAPPDATA%`, inside the user profile, whose
access list already limits it to that account, SYSTEM and administrators. Footprints does not
change access lists itself. A `FOOTPRINTS_HOME` outside the profile inherits that folder's access
list, so it should be a private folder.

On Windows the stored mode of a file is only its read-only attribute: `0444` for a read-only file
and `0644` for any other. A ledger copied to a Unix machine therefore never makes a file
world-writable.

## Settings

| Setting | Default | Purpose |
| --- | --- | --- |
| `FOOTPRINTS_HOME` | `~/.local/share/footprints` on macOS and Linux, `%LOCALAPPDATA%\footprints` on Windows | The data directory |
| `FOOTPRINTS_MAX_FILE_BYTES` | `33554432` (32 MiB) | Files above this are recorded but their contents are not stored |
| `FOOTPRINTS_MAX_FILES` | `10000` | The most files one snapshot walks |
| `FOOTPRINTS_MAX_BLOB_BYTES` | 8 times the larger of `FOOTPRINTS_MAX_FILE_BYTES` and 32 MiB (`268435456`, 256 MiB, by default) | The most a stored file copy may expand to when it is read. Import refuses an archive holding a larger one |
| `FOOTPRINTS_SNAPSHOT_BUDGET_BYTES` | `268435456` (256 MiB) | The most new content one Bash hook snapshot reads |
| `FOOTPRINTS_SNAPSHOT_SECONDS` | `10` | The longest one Bash hook snapshot runs |
| `FOOTPRINTS_TRASH_DIR` | unset | A folder that `footprints prune` moves its archives into instead of the system Trash |
| `NO_COLOR` | unset | Any non-empty value turns colour off |
| `CLICOLOR_FORCE` | unset | Any non-empty value other than `0` turns colour on even when output is not a terminal. `NO_COLOR` and `--no-color` still win |

How the budgets shape what is recorded is in
[snapshots and budgets](how-capture-works.md#snapshots-and-budgets).

## Secrets in the blob store

> [!WARNING]
> The blob store keeps copies of every file an agent touched, so a `.env` file or a key that an
> agent edited is in there too. A shell hook snapshot also copies every file in the command's
> working directory. Keep the data directory private to the user account and out of backups that
> other people can read.

`.git`, `target` and `node_modules` inside a watched directory or root are never copied by a
snapshot, though a file tool's own target there is still stored. Lowering
`FOOTPRINTS_MAX_FILE_BYTES` keeps large files out. Running the wrapper with a narrow `--dir` keeps
unrelated folders out.

## Removing data

`footprints prune` removes old history. It picks actions by age (`--older-than 30d`), by date
(`--before 2026-10-01`), by `--session`, by `--agent` or with `--all`. `--max-size 500MB` removes
the oldest sessions first until the data directory fits in that size. Selectors combine, so
`--older-than 30d --agent cursor` removes only Cursor's actions from more than 30 days ago.
Every flag is in [the command reference](commands.md#prune).

A prune changes nothing unless `--yes` is given. Without it the command prints the sessions,
the number of actions and the bytes it would free:

```sh
footprints prune --older-than 30d          # see what would go
footprints prune --older-than 30d --yes    # prune it
```

What a prune keeps and how it removes the rest:

- **A recoverable archive by default.** The pruned actions and every stored file copy they use
  are written as one folder, `footprints-pruned-<date>-<n>`, which goes to the Trash on macOS
  and Linux and to the Recycle Bin on Windows. Nothing is gone for good until the Trash is
  emptied. `--permanent` skips the archive and deletes outright.
- **Stored copies still in use stay.** A blob is deleted only when no remaining action refers to
  it. SQLite's `VACUUM` then gives the ledger's free space back to the disk.
- **Live work is never pruned.** A session is kept whatever the selectors say when it holds a
  pending action from the last 24 hours or a killed run that `footprints recover` can still
  record. A
  command and the file changes recorded under it are always pruned together.
- **Hooks keep recording during a prune.** With `--yes`, prune refuses at once while a
  `footprints run`, the daemon, the MCP server, the menu bar app or a hook has the ledger open.
  Once it starts, other processes carry on while it builds the archive. The ledger is held alone
  only for the final step, which checks that every planned action is still exactly as archived
  and that no copy a newer action uses is deleted. A change meanwhile stops the prune with nothing
  deleted and no archive left. Either refusal exits with status 3.
- **Agents cannot prune.** Prune is not offered through the [MCP server](mcp.md), so an agent can
  never erase its own trail.

When the archive cannot be moved to the Trash, the prune refuses and changes nothing. On Linux
without a desktop the Trash is `~/.local/share/Trash`, a folder nobody may look at. Setting
`FOOTPRINTS_TRASH_DIR` to a folder makes every archive go there instead, which keeps a prune
recoverable on any machine.

A stored command file list larger than `FOOTPRINTS_MAX_BLOB_BYTES` stops a prune, since the
copies it lists cannot be known. Nothing is pruned.

### An automatic size budget

`footprints budget 2GB` sets a budget for the data folder and prints what the next check would
prune. It prunes nothing itself. A size below what an empty ledger already takes gets a note that
the folder can never fit. `footprints budget` shows the budget, the data folder's size, the last
check and when the next can run. `footprints budget off` removes it. Every form takes `--json`.

There is no timer or background service. The check runs at most once a day, after a run,
recover, daemon, log, show, diff or undo that footprints itself completed. A run counts whatever
the exit status of the command it wrapped. Hooks, MCP, prune, import, install, export and budget
itself never run it. When the data folder is over the
budget it prunes the oldest actions first until the folder fits. Only actions that finished more
than 24 hours ago are pruned, so recent work always stays undoable even if the folder stays over
the budget. Pruned actions go to the Trash as one archive (or into the folder named by
`FOOTPRINTS_TRASH_DIR`), exactly as with `footprints prune --yes`. `footprints import` restores
them with their original ids. One line on standard error reports what was pruned, so `--json`
output stays valid. The exit status of the command never changes.

The check is skipped and retried an hour later in these cases:

- another footprints process has the ledger open (a `footprints run`, the daemon, the MCP server,
  the menu bar app or a hook)
- an agent started an action under 10 minutes ago
- the ledger changed while the archive was being built
- the check failed, for example because the Trash could not be reached (one warning is printed)

It prunes nothing when the ledger is empty or when `FOOTPRINTS_TRASH_DIR` points inside the data
folder, since an archive kept there would not make the folder smaller. It says why in each case.

After `footprints import` the check leaves the ledger alone for 24 hours, so restored actions are
not pruned straight back out. The import prints when they can be pruned again.
`footprints budget off` or a larger budget keeps them.

The check reads `budget.json` again before it plans and once more just before it deletes. It
stops without pruning when the budget was turned off or set again or an archive was imported
meanwhile.

A `budget.json` that cannot be read (damaged or with a budget of 0 edited in by hand) gives one
warning after each checked command and is left as it is. `footprints budget <size>` writes a new
one and `footprints budget off` removes it. A `budget.json` that is a folder is never replaced or
removed. The warning says to remove the folder by hand. `footprints budget <size>` and
`footprints budget off` both refuse it with exit status 3. A `locks/budget.lock` that cannot be
opened works the same way. The check prints one warning after each checked command and is not
put off for an hour. `budget <size>` and `budget off` refuse with exit status 3.

The check, `footprints budget` and `footprints import` take turns to change `budget.json` through
`locks/budget.lock`, so none of them undoes another. A checked command can wait a moment for
another footprints process that is changing `budget.json`. When two checks prune one after the
other before either records it, `budget.json` keeps the record of the check that started later.
Each prune is still reported on the standard error of the command that ran it. Both archives can
be restored with `footprints import`.

Hooks keep recording during an automatic prune, just as during a manual `prune --yes`.

### Restoring a pruned archive

Drag the archive folder out of the Trash to any folder, then import it:

```sh
footprints import ~/Desktop/footprints-pruned-2026-11-05-1
```

Every action comes back with its original id. The stored copies come back with it. The archive
is only read, so it can be kept afterwards. An import refuses, changing nothing, when all of the
archive's actions are already in the ledger. It also refuses when only some of them are there,
which means the archive was restored and then partly pruned, so it may be the only copy of the
rest. It refuses as well when a different action already holds one of the archive's ids, as in a
data directory that recorded something before the import. Keep the archive in both of those
cases. It can still be read in place as shown below. It can also be restored into an empty data
directory named by `FOOTPRINTS_HOME`.

Import checks the whole archive before it writes anything and refuses one that Footprints did not
write. The checks and their messages are in [the command reference](commands.md#import). An
archive holding a file copy over 256 MiB needs the same `FOOTPRINTS_MAX_FILE_BYTES` (or
`FOOTPRINTS_MAX_BLOB_BYTES`) at import that was set when it was recorded.

> [!IMPORTANT]
> Import trusts the file paths recorded in an archive. A later undo writes to those paths, so
> only import an archive that Footprints made on this machine or one from a person you trust.

An archive is laid out like a data directory, so it can also be read without restoring it:

```sh
FOOTPRINTS_HOME=~/Desktop/footprints-pruned-2026-11-05-1 footprints log --all
```

> [!WARNING]
> An archive holds copies of the files the pruned actions touched, secrets included. Keep it as
> private as the data directory. Empty the Trash once it is no longer needed.

### Removing everything

To remove the whole history, quit every agent that has Footprints hooks and stop any
`footprints run` or daemon, then move the data directory to the Trash rather than deleting it
outright. In Finder, choose **Go > Go to Folder** (`Cmd+Shift+G`), enter `~/.local/share` and
move `footprints` to the Trash. From a terminal, `trash` on macOS (built into recent versions,
otherwise [`brew install trash`](https://formulae.brew.sh/formula/trash)) or `gio trash` on a
Linux desktop does the same:

```sh
trash ~/.local/share/footprints        # macOS
gio trash ~/.local/share/footprints    # Linux
```

On Windows, delete `%LOCALAPPDATA%\footprints` in File Explorer, which sends it to the Recycle
Bin. Once the Trash is emptied nothing recorded so far can be undone.

Vulnerabilities in how Footprints stores data are reported as [SECURITY.md](../SECURITY.md)
describes.
