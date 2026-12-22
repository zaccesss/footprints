# Undo

Every file change Footprints records keeps a copy of the file before and after it, so any one
step can be shown as a diff and put back. An undo refuses when the file has changed since the
agent touched it, so it never overwrites later work without being told to.

## Contents

- [Undo one action](#undo-one-action)
- [Undo a whole session](#undo-a-whole-session)
- [The conflict check](#the-conflict-check)
- [Forcing an undo](#forcing-an-undo)
- [Undoing an undo](#undoing-an-undo)
- [Recovering a killed run](#recovering-a-killed-run)
- [What can and cannot be undone](#what-can-and-cannot-be-undone)
- [Further limits](#further-limits)
- [Windows](#windows)

## Undo one action

Find the action in the log, check what it changed, then undo it:

```sh
footprints log
footprints diff 2
footprints undo 2
```

```console
$ footprints undo 2
undid #2: restored /Users/me/demo/config.toml (recorded as #3 in session undo-c41baf35)
```

What the undo does depends on the action:

| Action | Undo |
| --- | --- |
| `file_write` | Writes the pre-image back, file mode included |
| `file_create` | Deletes the file |
| `file_delete` | Recreates the file with its contents and mode |

The restored copy is written beside the file and renamed into place, so the file is never left
half written. `--json` prints the result as JSON.

When the folder a deleted file lived in is gone too, the undo makes it again. The ledger stores
modes for files only, so that folder gets the mode the umask gives any new folder, such as `0755`
under umask `022`. The command line and the MCP server use the umask of the shell that started
them and always keep owner write and search on the folder. The menu bar app uses its own umask.
On Linux the folder keeps a set-group-ID bit inherited from its parent. A folder that was private
before, such as one with mode `0700`, has to be narrowed again by hand.

## Undo a whole session

```sh
footprints log --session run-bcc287bf
footprints undo --session run-bcc287bf
```

`undo --session` undoes every file action in the session, newest first. Before touching any file
it simulates the whole session:

- every step must match the disk at that point
- every pre-image must be in the blob store and read back to its hash (within
  `FOOTPRINTS_MAX_BLOB_BYTES`)
- every parent directory must be creatable

A file that replaced a directory is removed before anything is restored under that path. One
problem in the simulation means nothing changes.

Once the real undo starts it is not a transaction. If the disk changes underneath it or a write
fails, it stops at that step. It names the step and the path, lists what was already undone and
prints the `footprints undo --session` command that reverses those steps.

## The conflict check

An undo only goes ahead when the file still matches the recorded post-image, by BLAKE3 hash.
Otherwise it prints the conflict and exits with status 3:

```console
$ footprints undo 3
footprints: refused: conflict: /Users/me/demo/config.toml changed after #3 was recorded
  recorded post-image: blake3 59cdb0473659 (13 bytes)
  current file:        blake3 9bc08c50d0a6 (16 bytes)
Nothing was changed. Run `footprints diff 3` to see the recorded change. Run `footprints undo 3 --force` to overwrite it with the pre-image. The current contents are stored first, so that undo can itself be undone
```

The file is checked again just before the restored copy is renamed into place. A change in that
moment makes the undo stop and leave the file alone.

Exit statuses are 0 for an undo that went ahead, 1 for an error, 2 for a usage error and 3 for an
undo refused on purpose. Refusals start with `footprints: refused:` on standard error.

## Forcing an undo

`--force` overrides the conflict check on the command line, but only when the current contents
can be stored first. Those contents become the pre-image of the undo, so a forced undo can
itself be undone.

A forced undo of a created file that is already gone has nothing to remove. It says so, marks
the action undone and records a row that cannot itself be undone, since reversing it would do
nothing.

`--force` still refuses when the current file is too large to store, a directory or a symlink,
since overwriting it would destroy it. The [MCP server](mcp.md) and the
[menu bar app](menu-bar-app.md) have no force option at all, so an agent or a stray click can
never overwrite newer work.

## Undoing an undo

Each undo command records its own actions in a new session named `undo-` followed by eight
characters, under agent `footprints`. So one undo can be reversed without touching any other:

```console
$ footprints log
ID  TIME                 AGENT       SESSION        KIND        STATE           TARGET
 1  2026-11-05 12:57:29  demo        run-bcc287bf   command     not reversible  sh agent.sh
 2  2026-11-05 12:57:29  demo        run-bcc287bf   file_write  undone          config.toml (via #1)
 3  2026-11-05 12:57:29  footprints  undo-c41baf35  file_write  reversible      config.toml (undo of #2)
```

Undoing action 3 puts the agent's change back and makes action 2 undoable again.

## Recovering a killed run

If a `footprints run` wrapper is killed before it can record (`SIGKILL`, Task Manager or a
console closed mid-record), its staging area is still on disk.

```sh
footprints recover
```

`recover` records those changes as if the run had finished. The next `footprints run` does the
same automatically before it starts.

## What can and cannot be undone

| Recorded | Undo | Why |
| --- | --- | --- |
| A file write or edit | Restores the pre-image, file mode included | Both images are stored |
| A file the agent created | Deletes it | The pre-image is "did not exist" |
| A file the agent deleted | Recreates it with its contents and mode | The pre-image is stored |
| A shell command | Not as a whole | A command can do anything. The file changes it made inside its working directory are recorded as separate actions under it. Each of those can be undone |
| A network call | Never | The data has already left the machine. It is recorded so it can be seen |
| A file over 32 MiB | Not reversible | Its contents are not stored. The size limit is `FOOTPRINTS_MAX_FILE_BYTES` |
| A symlink created, removed, repointed or replaced by a file | Not reversible | Only regular files are restored, so an undo never deletes what replaced the link |
| A directory or an extended attribute | Not restored | Only regular files and their mode are stored |
| A change to a file's mode or read-only attribute alone, such as `chmod +x` or `attrib +R` | Not recorded | The contents did not change |
| A file whose name is not valid UTF-8 | Not recorded | The ledger stores paths as UTF-8 |
| A changed file under a skipped or unreadable directory | Not reversible | It may be moved existing data rather than a new file |
| A file a shell command made unreadable or left in a folder it locked | Not recorded | It could not be looked at. The command's note names the file. A locked folder is named once with a count of its files |
| A file the shell hook's snapshot could not read before the command | Not reversible | There was no pre-image. The command's note names the file |
| The first daemon change to a file without `--snapshot` | Not reversible | There was no pre-image yet |
| A file moved in while the daemon watched | Not reversible | It may be the only copy of existing data |
| A Bash call whose snapshot ran out of budget | Not recorded | The snapshot was abandoned so the agent was not held up |
| A pre hook whose tool was then denied | Not reversible | It stays `pending`, since the tool never ran |
| Changes outside the watched directory or roots | Not recorded by the wrapper or the daemon | Neither tier watches there. A hook still records a file tool's own target |
| An MCP tool call | Not recorded | No adapter records MCP tools in this version |

## Further limits

- A Bash hook compares the working directory before and after the command. A file another tool
  writes in that directory at the same moment is attributed to the command.
- The first Bash hook in a directory reads every file there. A snapshot over 256 MiB of new
  content or 10 seconds is abandoned and its note says so. Each later call gets further as the
  cache fills. [Snapshots and budgets](how-capture-works.md#snapshots-and-budgets) has the
  settings.
- The wrapper refuses to start when the watched directory holds more than 10,000 files, since a
  partial snapshot could not be trusted. Raise `FOOTPRINTS_MAX_FILES` or pick a narrower `--dir`.
- Files that appear while a skipped or unreadable directory changes (for example
  `mv target build` or `chmod 755 private`) may be moved existing data rather than new files.
  They are recorded as not reversible, so an undo never deletes them.
- A Bash call with `run_in_background` is only partly captured. Its post hook fires once the
  command has started, so only changes made by then are recorded. The command's note says so.
- A pruned action cannot be undone until its archive is restored with `footprints import`. An
  action that stays keeps every stored copy it needs, so pruning never stops it being undone.
  Links to a pruned action, such as `undone by #12`, keep its number. See
  [removing data](data-and-privacy.md#removing-data).
- The recorded path is fully resolved, so a symlink anywhere in it at undo time means the tree
  changed after the action was recorded. The undo is refused with exit status 3 and nothing is
  changed. A folder swapped for a symlink, moved or replaced while the undo runs is refused the
  same way. So is a file that keeps changing while the undo reads it. A different real folder
  that sits at the recorded path the whole time is not detected, since only the path was
  recorded. The undo restores into whatever folder is there.
- On macOS and Linux an undo only needs to enter the folders above a file, not list them, so it
  works in a folder it can enter but not list (mode `0311` or a drop folder with mode `0733`). A
  file in a folder it cannot enter at all is refused with exit status 3, for an edit, a create or
  a delete and whether the undo is plain, forced or for a whole session. The message names that
  folder and nothing is changed.
- A restore that has to make a missing folder stops when the folder above does not allow it (no
  write permission, a read-only or full disk). The message names that folder and nothing is
  changed. A single undo exits with status 1. A session undo reports it as the step where it
  stopped, with exit status 3.
- Two short gaps remain on macOS and Linux, since no system call makes a folder and opens it in
  one step or deletes a name only while it still holds a given file. Another process with write
  access to that folder could swap what is there in that moment. It gains nothing it could not
  already do to that folder directly.

## Windows

- An undo fails with "access denied" while another program holds the file open without delete
  sharing, as some editors do. Nothing is changed and the undo can be run again once the file is
  closed.
- The read-only attribute is restored with the file. It is the only Windows attribute recorded:
  hidden, system and archive flags are not. Before each write or delete an undo checks again that
  no folder above the file has become a symlink or junction. This narrows the window for a folder
  swapped at that exact moment but does not close it as the folder handle on macOS and Linux
  does.
- Paths are compared without regard to case, folding ASCII letters only. The full rules are in
  [how capture works](how-capture-works.md#paths).
