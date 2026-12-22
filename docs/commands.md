# Commands

Every subcommand and flag of `footprints` 0.4.0, taken from its own `--help` output.
`footprints help <command>` or `footprints <command> --help` prints the same text in a terminal.

## Contents

- [Global options](#global-options)
- [Exit statuses](#exit-statuses)
- [log](#log)
- [show](#show)
- [diff](#diff)
- [undo](#undo)
- [recover](#recover)
- [prune](#prune)
- [import](#import)
- [budget](#budget)
- [export](#export)
- [run](#run)
- [daemon](#daemon)
- [hook](#hook)
- [install](#install)
- [mcp](#mcp)
- [Environment variables](#environment-variables)

## Global options

```console
$ footprints --help
See and undo what AI agents do on your machine.

Footprints keeps a local ledger of file writes, shell commands and network calls made by AI agents, with a stored copy of every file before and after each change. Any one file change can be undone. An undo refuses if the file changed since.

Data lives in $FOOTPRINTS_HOME when it is set, otherwise in ~/.local/share/footprints on macOS and Linux and in %LOCALAPPDATA%\footprints on Windows.

Usage: footprints [OPTIONS] <COMMAND>

Commands:
  log      show the timeline of recorded actions, oldest first
  show     show every recorded field of one action
  diff     show a unified diff from an action's pre-image to its post-image
  undo     restore a file's pre-image or delete a file the agent created
  export   export the ledger in another format
  hook     agent hook adapter: reads a hook payload as JSON on standard input
  install  add the hooks that connect an agent to footprints, after showing the change and asking
  run      run any command and record every file it creates, changes or deletes
  mcp      serve the ledger to agents as an MCP server over stdio
  daemon   record changes made by any process under the given roots, until stopped
  recover  record the changes of a `footprints run` that was killed before it could
  prune    remove old actions and the stored file copies only they use
  import   restore the actions in an archive made by `footprints prune`
  budget   keep the data folder within a size by pruning the oldest actions automatically
  help     Print this message or the help of the given subcommand(s)

Options:
      --no-color
          never print colour, even on a terminal (NO_COLOR is also respected)

  -h, --help
          Print help (see a summary with '-h')

  -V, --version
          Print version
```

`--no-color` is accepted by every subcommand. Colour is also off when `NO_COLOR` is set to any
non-empty value, when `TERM=dumb` and whenever standard output is not a terminal.
`CLICOLOR_FORCE` set to any non-empty value other than `0` turns colour on even through a pipe
or with `TERM=dumb`, unless `NO_COLOR` or `--no-color` turns it off. The colours used and what
carries the meaning without them are in [ACCESSIBILITY.md](../ACCESSIBILITY.md).

## Exit statuses

| Status | Meaning |
| --- | --- |
| 0 | Success |
| 1 | An error. The message starts with `footprints: error:` |
| 2 | A usage error, such as an unknown flag |
| 3 | An undo, prune, import, install or budget change refused on purpose, such as an undo conflict, a prune while the ledger is in use, an install with no terminal to ask at or a `budget.json` that is a folder. The message starts with `footprints: refused:` |

Two commands differ. `footprints run` exits with the child's own status once the child has
started, so a 1 or a 3 there may come from the child. `footprints hook` always exits 0, so a
problem in Footprints never blocks an agent's tool call.

## log

```console
$ footprints log --help
show the timeline of recorded actions, oldest first

Usage: footprints log [OPTIONS]

Options:
      --no-color           never print colour, even on a terminal (NO_COLOR is also respected)
      --session <SESSION>  
      --agent <AGENT>      
      --kind <KIND>        file_write, file_create, file_delete, command or network
  -n, --limit <LIMIT>      show the most recent N actions [default: 50]
      --all                show every action, ignoring --limit
      --json               print JSON instead of a table
  -h, --help               Print help
```

`--session` and `--agent` keep only actions with that exact session or agent name. The table
shows the most recent actions, oldest at the top:

```console
$ footprints log
ID  TIME                 AGENT       SESSION        KIND        STATE           TARGET
 1  2026-11-05 12:57:29  demo        run-bcc287bf   command     not reversible  sh agent.sh
 2  2026-11-05 12:57:29  demo        run-bcc287bf   file_write  undone          config.toml (via #1)
 3  2026-11-05 12:57:29  footprints  undo-c41baf35  file_write  reversible      config.toml (undo of #2)
```

`STATE` is `reversible`, `not reversible`, `pending` or `undone`. `(via #1)` marks a file change
made under command 1 and `(undo of #2)` marks an undo. Paths are shown relative to the current
directory where possible. Times are local. Commands longer than 72 characters are clipped with
`...` in the table. `footprints show` has the full text.

## show

```console
$ footprints show --help
show every recorded field of one action

Usage: footprints show [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --json      
      --no-color  never print colour, even on a terminal (NO_COLOR is also respected)
  -h, --help      Print help
```

`<ID>` is the number in the log's `ID` column. For a command it also lists the file changes
recorded under it.

```console
$ footprints show 2
id:         2
time:       2026-11-05 12:57:29
finished:   2026-11-05 12:57:29
agent:      demo
session:    run-bcc287bf
kind:       file_write
state:      reversible
path:       /Users/me/demo/config.toml
tool:       run
pre-image:  blake3 59cdb04736591303789a2f38b61f66c2ca9e52084ebbcb4898eb14c611511793 (13 bytes)
post-image: blake3 0bdd503edfbe2cd4b1d131892cc5eb0754d5bf22d8ee18f20935425f1c514011 (13 bytes)
directory:  /Users/me/demo
part of:    #1
```

`--json` prints every field as JSON.

## diff

```console
$ footprints diff --help
show a unified diff from an action's pre-image to its post-image

Usage: footprints diff [OPTIONS] <ID>

Arguments:
  <ID>  

Options:
      --no-color  never print colour, even on a terminal (NO_COLOR is also respected)
  -h, --help      Print help
```

```console
$ footprints diff 2
--- a/Users/me/demo/config.toml
+++ b/Users/me/demo/config.toml
@@ -1 +1 @@
-name = "old"
+name = "new"
```

A created file is diffed against `/dev/null`:

```console
$ footprints diff 5
--- /dev/null
+++ b/Users/me/demo/made.txt
@@ -0,0 +1 @@
+hi
```

Every line starts with `+`, `-`, a space or `@@`, so the diff reads the same without colour.

Control characters in file names and contents are shown as visible escapes such as `\x1b` or
`\u{202e}`. Tabs are kept. A Windows CRLF line ending shows as a plain line end and a lone
carriage return shows as `\r`.

## undo

```console
$ footprints undo --help
restore a file's pre-image or delete a file the agent created

Usage: footprints undo [OPTIONS] [ID]

Arguments:
  [ID]  

Options:
      --no-color           never print colour, even on a terminal (NO_COLOR is also respected)
      --session <SESSION>  undo every file action in a session, newest first
      --force              undo even when the file changed since it was recorded
      --json               
  -h, --help               Print help
```

Give either an `[ID]` or `--session`. `--json` prints the result as JSON. Every check, the
session simulation and the limits of `--force` are in [undo](undo.md).

## recover

```console
$ footprints recover --help
record the changes of a `footprints run` that was killed before it could

Usage: footprints recover [OPTIONS]

Options:
      --no-color  never print colour, even on a terminal (NO_COLOR is also respected)
  -h, --help      Print help
```

Every `footprints run` also does this when it starts. See
[recovering a killed run](undo.md#recovering-a-killed-run).

## prune

```console
$ footprints prune --help
remove old actions and the stored file copies only they use

Without --yes nothing is changed: the actions, sessions and bytes that would go are printed. With --yes the pruned actions and every file copy they use are written as one archive folder, footprints-pruned-<date>-<n>, which is moved to the Trash (the Recycle Bin on Windows). `footprints import` puts an archive back. Selectors combine: an action is pruned only when it matches every one given. A command and the file changes under it are pruned together. Sessions still being recorded are never pruned. Prune refuses while any other footprints process has the ledger open. Prune is not offered over MCP, so an agent can never erase its own trail.

Usage: footprints prune <SELECTOR>... [--yes] [--permanent] [--json]

Options:
      --no-color
          never print colour, even on a terminal (NO_COLOR is also respected)

      --older-than <DURATION>
          actions that finished longer ago than this, such as 30d, 12h or 2w

      --before <DATE>
          actions that finished before this local date (YYYY-MM-DD) or RFC 3339 time

      --session <SESSION>
          actions in this session

      --agent <AGENT>
          actions recorded for this agent

      --all
          every action

      --max-size <SIZE>
          prune the oldest sessions first until the data folder fits in this size, such as 500MB or 2GiB

      --yes
          prune for real; without it nothing is changed

      --permanent
          delete outright instead of moving an archive to the Trash

      --json
          print JSON instead of text

  -h, --help
          Print help (see a summary with '-h')
```

At least one selector is required; without one the command exits 2. Selectors combine with AND:

| Selector | Picks |
| --- | --- |
| `--older-than <DURATION>` | Actions that finished longer ago than this. Units are `s`, `m`, `h`, `d` and `w`, as in `90m`, `12h`, `30d` or `2w` |
| `--before <DATE>` | Actions that finished before local midnight of `YYYY-MM-DD` or before an RFC 3339 time such as `2026-10-01T09:00:00Z` |
| `--session <SESSION>` | Actions in that exact session |
| `--agent <AGENT>` | Actions recorded for that exact agent name |
| `--all` | Every action |
| `--max-size <SIZE>` | The oldest matching sessions, one whole session at a time, until the data directory fits. `KB`, `MB`, `GB` and `TB` are powers of 1000. `KiB`, `MiB`, `GiB` and `TiB` are powers of 1024. A plain number is bytes |

Without `--yes` it prints the plan and changes nothing:

```console
$ footprints prune --agent demo
Would prune 5 action(s) in 2 session(s).

SESSION       AGENT  ACTIONS  FIRST                LAST
run-1f2e3d4c  demo         3  2026-11-05 16:12:38  2026-11-05 16:12:38
run-8a9b0c1d  demo         2  2026-11-05 16:12:38  2026-11-05 16:12:39

Frees 549 B of stored file copies (5 blob(s)) and about 2.4 KB of ledger.
Kept 1 blob(s) that remaining actions still use.
Data folder: 66.4 KB now, about 63.5 KB after.
Nothing was changed. Run again with --yes to prune. The pruned actions then go to the Trash as one archive folder, unless --permanent is given.
```

The ledger figure is an estimate; the file copies are counted exactly. With `--yes` the same
summary starts with `Pruned` and ends with where the archive went.

With `--yes` the archive is built while hooks and other commands keep recording. The ledger is
held alone only for the final step that deletes. When an action the prune planned to remove
changed meanwhile, it refuses with exit status 3:

```text
footprints: refused: the ledger changed while the archive was being built, so nothing was pruned. Run the command again
```

When `FOOTPRINTS_MAX_BLOB_BYTES` is smaller than a command's file list the prune needs, it
refuses with exit status 3, names the action and changes nothing. `--json` prints the plan and
the result as JSON. The archive format, what is always kept and how to restore are in
[removing data](data-and-privacy.md#removing-data).

## import

```console
$ footprints import --help
restore the actions in an archive made by `footprints prune`

Every action keeps its original id. The archive is read and left as it is.

Import stops if an id is already in the ledger. Every action there means it was restored.

Only some of them there means it was restored and then partly pruned, so keep it.

A different action at an id means the archive cannot go into this ledger, so keep it.

Usage: footprints import [OPTIONS] <ARCHIVE>

Arguments:
  <ARCHIVE>
          the archive folder, taken out of the Trash first

Options:
      --json
          print JSON instead of text

      --no-color
          never print colour, even on a terminal (NO_COLOR is also respected)

  -h, --help
          Print help (see a summary with '-h')
```

```console
$ footprints import ~/Desktop/footprints-pruned-2026-11-05-1
restored 5 action(s) in 2 session(s) and 5 stored file copy(ies) from /Users/me/Desktop/footprints-pruned-2026-11-05-1
```

When the restored actions name file copies that neither the archive nor the ledger holds, import
adds a line such as this one. File copies named in a restored command's file list count too.
Import copies only the file copies its actions use.

```text
1 file copy(ies) named by these actions are in neither the archive nor the ledger, so the changes that need them cannot be undone
```

Every action keeps its id, so an id already in the ledger stops the import with exit 3 and one of
three messages. When a different action holds one of the archive's ids, the archive cannot go
into this ledger. That happens in a ledger whose ids are behind the archive's, such as a new data
directory that recorded something before the import. This message comes first when it applies:

```text
action #N in the archive cannot be restored here, since this ledger already has a different action with that id. Nothing was imported, so keep the archive
```

When only some of the archive's actions are there, the archive was restored and then partly
pruned again, by session, agent, age or size. `#N` is the first one missing. The archive is then
the only copy of the missing actions unless that later prune kept an archive too:

```text
action #N in the archive is not in this ledger though others are, so the archive was restored before and then partly pruned. Nothing was imported, so keep the archive
```

When every action in the archive is there as the same action, the archive is restored already:

```text
action #N is already in the ledger, so this archive looks restored already. Nothing was imported
```

"The same action" is judged by what is fixed when an action is recorded: its kind, agent, session,
target, start time and parent. An action undone since it was restored is still the same action.

Only one import runs at a time. A second one started meanwhile is refused with exit 3 and can be
run again once the first has finished.

Import checks the whole archive before it writes anything. It refuses it with exit 3 when:

- the folder is the data directory itself
- the archive uses a ledger schema this version cannot read
- an id is outside 1 to 2^40 or appears twice
- a change does not come after its command or its command is not in the archive
- a row names a staging folder
- a file copy hash is malformed
- a row is dated more than 10 minutes after this machine's clock, with a note that the clock here
  is probably behind
- a pending call is less than a day old
- the `ledger.db` or a blob is a link or not a regular file
- a blob folder is a link
- a blob does not match its name or expands past `FOOTPRINTS_MAX_BLOB_BYTES`
- a command's file list (a manifest in the message) is one this version cannot read

A folder with no `ledger.db` is not an archive and exits 1.

When the ledger's own copy of a file list is damaged, import reads the archive's checked copy and
puts it in place of the damaged one. If the archive has no copy, import refuses with exit 3 and
imports nothing. If putting the archive's copy in place fails, import refuses with exit 3, names
the ledger's copy and gives the error. A ledger copy that is only over `FOOTPRINTS_MAX_BLOB_BYTES`
is never replaced: import refuses with exit 3 and says to raise the limit. A file copy made before
a later failure is kept until the same archive is imported, since another action may already use
it.

## budget

```console
$ footprints budget --help
keep the data folder within a size by pruning the oldest actions automatically

`footprints budget <SIZE>` sets the budget and shows what the next check would prune; it prunes nothing itself. `footprints budget` shows the budget, the data folder's size and what the last check did. `footprints budget off` turns it off. The check runs at most once a day, after a run, recover, daemon, log, show, diff or undo that footprints itself completed. A run counts whatever the exit status of the command it wrapped. The check prunes the oldest actions first and only those that finished more than 24 hours ago, into one archive in the Trash that `footprints import` restores. It skips while another footprints process has the ledger open and holds back for 24 hours after an import. There is no timer and the budget is not offered over MCP.

Usage: footprints budget [SIZE | off] [--json]

Arguments:
  [SIZE]
          a size such as 500MB or 2GiB; `off` removes the budget

Options:
      --json
          print JSON instead of text

      --no-color
          never print colour, even on a terminal (NO_COLOR is also respected)

  -h, --help
          Print help (see a summary with '-h')
```

`<SIZE>` takes the same units as `prune --max-size`. When `locks/budget.lock` cannot be opened,
`budget off` and `budget <size>` refuse with exit status 3 and name the file. How the check
works, when it skips and how to get back what it pruned are in
[an automatic size budget](data-and-privacy.md#an-automatic-size-budget).

## export

```console
$ footprints export --help
export the ledger in another format

Usage: footprints export [OPTIONS]

Options:
      --no-color           never print colour, even on a terminal (NO_COLOR is also respected)
      --otel               OpenTelemetry GenAI-style spans as OTLP JSON
      --session <SESSION>  
      --agent <AGENT>      
  -o, --output <OUTPUT>    write to this file instead of standard output
  -h, --help               Print help
```

`--otel` is the only format in this version. The span layout and attributes are in
[OpenTelemetry export](export.md).

## run

```console
$ footprints run --help
run any command and record every file it creates, changes or deletes

Usage: footprints run [OPTIONS] <COMMAND>...

Arguments:
  <COMMAND>...  the command to run, after `--`

Options:
      --agent <AGENT>      agent name for the ledger (defaults to the program name)
      --no-color           never print colour, even on a terminal (NO_COLOR is also respected)
      --session <SESSION>  session name (defaults to a new one per run)
      --dir <DIR>          directory to watch and run the command in (defaults to the current directory)
      --intent <INTENT>    what the run is meant to do, stored with every action
  -h, --help               Print help
```

```sh
footprints run --agent goose -- goose session
footprints run --agent ollama-loop --dir ~/projects/site -- python agent.py
footprints run --agent aider --intent "fix the failing test" -- aider tests/test_api.py
```

Everything after `--` is the command, so its own flags are never read as Footprints flags. The
child sees `FOOTPRINTS_SESSION` in its environment. How the wrapper takes its snapshot, survives
signals and locks its directory is in [the wrapper](how-capture-works.md#the-wrapper).

## daemon

```console
$ footprints daemon --help
record changes made by any process under the given roots, until stopped

Usage: footprints daemon [OPTIONS] --root <ROOTS>

Options:
      --no-color           never print colour, even on a terminal (NO_COLOR is also respected)
      --root <ROOTS>       a directory to watch; repeat for several
      --snapshot           copy every file under the roots first, so the first change to each is reversible
      --seconds <SECONDS>  stop after this many seconds instead of waiting for Ctrl+C
      --fanotify           Linux only: also read fanotify to name the writing process (needs CAP_SYS_ADMIN)
      --usn                Windows only: also read the volume's USN change journal (needs administrator rights)
  -h, --help               Print help
```

```sh
footprints daemon --root ~/projects --root ~/.config --snapshot
sudo footprints daemon --root ~/projects --fanotify
```

On Windows, `--usn` needs a terminal opened with **Run as administrator**. Everything the
daemon records and what it can undo is in [the daemon](how-capture-works.md#the-daemon).

## hook

```console
$ footprints hook --help
agent hook adapter: reads a hook payload as JSON on standard input

Usage: footprints hook [OPTIONS] <COMMAND>

Commands:
  pre   PreToolUse: store the pre-image
  post  PostToolUse: store the post-image
  help  Print this message or the help of the given subcommand(s)

Options:
      --no-color       never print colour, even on a terminal (NO_COLOR is also respected)
      --from <FROM>    which agent sent the payload [default: claude-code] [possible values: claude-code, cursor, codex, gemini]
      --agent <AGENT>  the agent name stored with each action (defaults to the --from agent)
  -h, --help           Print help
```

`footprints hook pre` and `footprints hook post` take the same two options. They are meant to be
run by an agent, never by hand: each reads one hook payload as JSON on standard input. The
default agent names are `claude-code`, `cursor`, `codex` and `gemini-cli`.

The hook commands always exit 0. `footprints hook --help`, `footprints hook pre --help` and
`footprints hook post --help` print their help on standard output and exit at once without
reading a payload. A bad hook argument is one line on standard error after a
`footprints: hook error:` prefix, so a typo in an agent's settings never blocks the agent.

What each agent's hook prints on standard output:

| `--from` | Before hook | After hook |
| --- | --- | --- |
| `claude-code` | Nothing | Nothing |
| `codex` | Nothing | Nothing |
| `cursor` | `{"permission":"allow"}` | Nothing |
| `gemini` | `{}` | `{}` |

## install

```console
$ footprints install --help
add the hooks that connect an agent to footprints, after showing the change and asking

Usage: footprints install [OPTIONS] <COMMAND>

Commands:
  claude-code  Claude Code hooks for settings.json
  cursor       Cursor hooks for hooks.json
  codex        OpenAI Codex CLI hooks for hooks.json
  gemini       Gemini CLI hooks for settings.json
  help         Print this message or the help of the given subcommand(s)

Options:
      --no-color  never print colour, even on a terminal (NO_COLOR is also respected)
  -h, --help      Print help
```

Every target takes the same flags:

```console
$ footprints install claude-code --help
Claude Code hooks for settings.json

Usage: footprints install claude-code [OPTIONS]

Options:
      --no-color     never print colour, even on a terminal (NO_COLOR is also respected)
      --print        print the hooks snippet and change nothing
      --project      change the settings file in the current folder instead of the user-level one
      --file <PATH>  change this settings file instead
  -y, --yes          write the change without asking
      --uninstall    remove the footprints hooks instead of adding them
  -h, --help         Print help
```

```console
$ footprints install cursor --help
Cursor hooks for hooks.json

Usage: footprints install cursor [OPTIONS]

Options:
      --no-color     never print colour, even on a terminal (NO_COLOR is also respected)
      --print        print the hooks snippet and change nothing
      --project      change the settings file in the current folder instead of the user-level one
      --file <PATH>  change this settings file instead
  -y, --yes          write the change without asking
      --uninstall    remove the footprints hooks instead of adding them
  -h, --help         Print help
```

```console
$ footprints install codex --help
OpenAI Codex CLI hooks for hooks.json

Usage: footprints install codex [OPTIONS]

Options:
      --no-color     never print colour, even on a terminal (NO_COLOR is also respected)
      --print        print the hooks snippet and change nothing
      --project      change the settings file in the current folder instead of the user-level one
      --file <PATH>  change this settings file instead
  -y, --yes          write the change without asking
      --uninstall    remove the footprints hooks instead of adding them
  -h, --help         Print help
```

```console
$ footprints install gemini --help
Gemini CLI hooks for settings.json

Usage: footprints install gemini [OPTIONS]

Options:
      --no-color     never print colour, even on a terminal (NO_COLOR is also respected)
      --print        print the hooks snippet and change nothing
      --project      change the settings file in the current folder instead of the user-level one
      --file <PATH>  change this settings file instead
  -y, --yes          write the change without asking
      --uninstall    remove the footprints hooks instead of adding them
  -h, --help         Print help
```

Bare `footprints install <agent>` shows the change to the agent's settings file as a unified diff
on standard error, then asks `Write this change to <path>? [y/N]`. Only `y` or `yes` writes.
Anything else, an empty line or the end of input prints `Nothing was written.` and exits 0. With
standard input not a terminal and no `--yes` it shows the diff and exits 3. With `--yes` the diff
goes to standard output and the change is written without asking. A file that already holds the
hooks is left alone and the command exits 0. Before writing, the original is kept as
`<name>.footprints-backup-<YYYYMMDD-HHMMSS>` beside it. `--uninstall` removes only the Footprints
entries, with the same diff, question and backup. `--print` prints the snippet and changes
nothing.

A settings folder or file that `install` creates gets the mode the umask of the shell that
started it gives a new folder or file, such as `0755` and `0644` under umask `022`. An existing
file keeps its mode and so does its backup.

It refuses with exit 3 and writes nothing when the file:

- is not valid JSON (comments and trailing commas included)
- is read-only or sits in a folder that cannot be written
- is a link that cannot be followed
- is not UTF-8
- is larger than 4 MiB
- changes while the command runs

An entry counts as a Footprints entry when its command is `footprints hook pre` or
`footprints hook post`. `footprints` (or `footprints.exe`) can be named alone or by a path.
`--from <agent>` and `--agent <name>` can appear anywhere after `hook`. Quotes group words. Outside
quotes a backslash before a space or a tab stands for that one character, so
`/Users/a/My\ Tools/footprints` (the form macOS Terminal gives a dragged-in file) is one path. Every
other backslash stays as written, so Windows paths work quoted or not. That includes a backslash
before a quote, which `sh` would read as an escaped quote:
`C:\"Program Files"\footprints\footprints.exe` reads the way `cmd.exe` reads it. Two backslashes in
a row escape nothing, so white space after them still splits words, as it does in `sh` and
`cmd.exe`. Anything else is left alone, such as a command chained to a Footprints hook with `&&` or
one where an unquoted `#` at the start of a word begins a shell comment (`--agent #x`).

A reinstall refreshes each Footprints entry from the current example. It keeps the program the
entry names (such as a full path, quotes included) and any `--agent <name>`, which goes at the
end of the command. An entry already in that form is left exactly as it is. A Footprints entry
added to a hook takes both from the Footprints command in that hook's mixed group, a group that
also runs another tool's command, when there is one. Otherwise it takes them from the first
Footprints command in the file, in the order the file is written, hooks that `install` does not
manage included. A hook name written twice counts where it last appears, since that copy is the
one the agent reads. With no Footprints command in the file the entry is added as the example
shows it.

When a Footprints command in the file runs its program from an absolute path with nothing there,
`install` prints one warning per path on standard error. The warning names the file and says the
hooks that use the path cannot start until the path is edited or the hooks are removed with
`--uninstall` and installed again. A leading `~/` outside quotes is read as the home folder. Only a
path that is absolute on this system is checked, so a bare `footprints`, a relative path or
`C:\tools\footprints.exe` read on macOS gives no warning. The warning shows with `--yes`, beside the
prompt and when the file already holds the hooks. It changes neither the file nor the exit status.
`--print` and `--uninstall` never show it.

| Target | Default file | With `--project` | `--print` prints the same as |
| --- | --- | --- | --- |
| `claude-code` | `settings.json` in `CLAUDE_CONFIG_DIR` when that is set, otherwise `~/.claude/settings.json` | `.claude/settings.json` | [`hooks/claude-code/settings.example.json`](../hooks/claude-code/settings.example.json) |
| `cursor` | `~/.cursor/hooks.json`. Windows has none, so use `--project` or `--file` there | `.cursor/hooks.json` | [`hooks/cursor/hooks.example.json`](../hooks/cursor/hooks.example.json) |
| `codex` | `hooks.json` in `CODEX_HOME` when that is set, otherwise `~/.codex/hooks.json` | `.codex/hooks.json` | [`hooks/codex/hooks.example.json`](../hooks/codex/hooks.example.json) |
| `gemini` | `.gemini/settings.json` in `GEMINI_CLI_HOME` when that is set, otherwise `~/.gemini/settings.json` | `.gemini/settings.json` | [`hooks/gemini-cli/settings.example.json`](../hooks/gemini-cli/settings.example.json) |

The full output of each is on [its agent page](agents/README.md).

## mcp

```console
$ footprints mcp --help
serve the ledger to agents as an MCP server over stdio

Usage: footprints mcp [OPTIONS]

Options:
      --no-color  never print colour, even on a terminal (NO_COLOR is also respected)
  -h, --help      Print help
```

The tools it offers and how to register it are in [MCP server](mcp.md).

## Environment variables

| Variable | Default | Purpose |
| --- | --- | --- |
| `FOOTPRINTS_HOME` | `~/.local/share/footprints` on macOS and Linux, `%LOCALAPPDATA%\footprints` on Windows | The data directory |
| `FOOTPRINTS_MAX_FILE_BYTES` | `33554432` (32 MiB) | Files above this are recorded but not stored |
| `FOOTPRINTS_MAX_FILES` | `10000` | The most files one snapshot walks |
| `FOOTPRINTS_MAX_BLOB_BYTES` | 8 times the larger of `FOOTPRINTS_MAX_FILE_BYTES` and 32 MiB (`268435456`, 256 MiB, by default) | The most a stored file copy may expand to when it is read. Import refuses an archive whose actions use a larger one |
| `FOOTPRINTS_SNAPSHOT_BUDGET_BYTES` | `268435456` (256 MiB) | The most new content one Bash hook snapshot reads |
| `FOOTPRINTS_SNAPSHOT_SECONDS` | `10` | The longest one Bash hook snapshot runs |
| `FOOTPRINTS_TRASH_DIR` | unset | A folder that `footprints prune` moves its archives into instead of the system Trash |
| `NO_COLOR` | unset | Any non-empty value turns colour off |
| `CLICOLOR_FORCE` | unset | Any non-empty value other than `0` turns colour on through a pipe. `NO_COLOR` and `--no-color` still win |
| `FOOTPRINTS_SESSION` | set by `footprints run` | The session name, given to the wrapped command |
