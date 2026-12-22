#!/usr/bin/env bash
# one real end-to-end run of a built binary: a script edits, creates and deletes files under
# the wrapper, the daemon and a hook pair, then log, diff and undo must put back the exact
# bytes. Then show, export, prune, import, recover, budget and install each run once with an
# exact check. Everything happens in a fresh temporary folder with FOOTPRINTS_HOME,
# FOOTPRINTS_TRASH_DIR and HOME inside it, so the real ledger, Trash and settings are never
# touched.
#
#   scripts/e2e.sh target/release/footprints
set -euo pipefail

bin="${1:?usage: e2e.sh <path to the footprints binary>}"
bin="$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
export FOOTPRINTS_HOME="$work/home" FOOTPRINTS_TRASH_DIR="$work/trash" NO_COLOR=1
export HOME="$work/fakehome" USERPROFILE="$work/fakehome"
mkdir -p "$work/project" "$work/trash" "$work/fakehome"
cd "$work/project"

printf 'line one\nline two\n' > edit.txt
printf '\000\001\002\377binary' > doomed.bin
cp edit.txt "$work/edit.orig"
cp doomed.bin "$work/doomed.orig"

cat > "$work/agent.sh" <<'AGENT'
printf 'line one\nline 2\n' > edit.txt
mkdir -p sub
printf 'brand new\n' > sub/created.txt
rm doomed.bin
AGENT

echo "== run"
"$bin" run --agent e2e --session e2e -- sh "$work/agent.sh"
echo "== log"
"$bin" log --session e2e
id_of() { "$bin" log --session e2e --kind "$1" --json | grep '"id"' | head -1 | tr -dc '0-9'; }
edit_id="$(id_of file_write)"
echo "== diff #$edit_id"
"$bin" diff "$edit_id" | tee "$work/diff.txt"
grep -q -- '-line two' "$work/diff.txt"
grep -q -- '+line 2' "$work/diff.txt"
echo "== undo the session"
"$bin" undo --session e2e
cmp edit.txt "$work/edit.orig"
cmp doomed.bin "$work/doomed.orig"
test ! -e sub/created.txt
echo "wrapper: bytes restored"

echo "== daemon"
"$bin" daemon --root . --snapshot --seconds 6 2> "$work/daemon.err" &
daemon=$!
for _ in $(seq 1 100); do
    grep -q 'daemon recording changes' "$work/daemon.err" 2>/dev/null && break
    sleep 0.1
done
sleep 1
printf 'changed by anyone\n' > edit.txt
printf 'made by anyone\n' > other.txt
rm doomed.bin
wait "$daemon"
cat "$work/daemon.err"
session="$(grep -o 'daemon-[0-9a-f]*' "$work/daemon.err" | head -1)"
"$bin" log --session "$session"
"$bin" undo --session "$session"
cmp edit.txt "$work/edit.orig"
cmp doomed.bin "$work/doomed.orig"
test ! -e other.txt
echo "daemon: bytes restored"

echo "== hook pre and post"
printf 'hooked before\n' > hooked.txt
cp hooked.txt "$work/hooked.orig"
# Git Bash on Windows prints a POSIX path from pwd; the binary needs the Windows spelling
here="$(pwd -W 2>/dev/null || pwd)"
payload() {
    printf '{"session_id":"e2e-hook","cwd":"%s","hook_event_name":"%s","tool_name":"Write","tool_input":{"file_path":"hooked.txt","content":"hooked after\\n"},"tool_use_id":"tu_e2e"}' "$here" "$1"
}
payload PreToolUse | "$bin" hook pre > "$work/hook.out"
printf 'hooked after\n' > hooked.txt
payload PostToolUse | "$bin" hook post >> "$work/hook.out"
# a hook answers nothing, so the agent goes on as if footprints were not there
test ! -s "$work/hook.out"
hook_id="$("$bin" log --session e2e-hook --json | grep '"id"' | head -1 | tr -dc '0-9')"
echo "== show #$hook_id"
"$bin" show "$hook_id" --json > "$work/show.json"
grep -q '"session": "e2e-hook"' "$work/show.json"
grep -q '"status": "recorded"' "$work/show.json"
grep -q '"reversible": true' "$work/show.json"
"$bin" undo "$hook_id"
cmp hooked.txt "$work/hooked.orig"
echo "hook: bytes restored"

echo "== export --otel"
"$bin" export --otel -o "$work/otel.json" > "$work/export.out"
test ! -s "$work/export.out"
grep -q '"resourceSpans"' "$work/otel.json"
grep -q 'e2e-hook' "$work/otel.json"

echo "== prune --all (dry run)"
"$bin" log --all --json > "$work/ledger.before"
(cd "$FOOTPRINTS_HOME" && find blobs -type f | sort) > "$work/blobs.before"
"$bin" prune --all > "$work/prune.out"
grep -q 'Nothing was changed' "$work/prune.out"
"$bin" log --all --json | cmp - "$work/ledger.before"
(cd "$FOOTPRINTS_HOME" && find blobs -type f | sort) | cmp - "$work/blobs.before"
test -z "$(ls -A "$work/trash")"

echo "== prune --all --yes, then import"
"$bin" prune --all --yes
test "$("$bin" log --all --json)" = "[]"
archive="$(ls -d "$work"/trash/footprints-pruned-*)"
test -d "$archive"
"$bin" import "$archive"
"$bin" log --all --json | cmp - "$work/ledger.before"
(cd "$FOOTPRINTS_HOME" && find blobs -type f | sort) | cmp - "$work/blobs.before"

echo "== recover"
test "$("$bin" recover)" = "nothing to recover"
"$bin" log --all --json | cmp - "$work/ledger.before"

echo "== budget"
"$bin" budget 500MB > /dev/null
"$bin" budget --json > "$work/budget.json"
grep -q '"max_bytes": 500000000' "$work/budget.json"
"$bin" budget off > /dev/null
"$bin" budget --json > "$work/budget.json"
grep -q '"budget": null' "$work/budget.json"

echo "== install claude-code --file"
printf '{\n  "theme": "dark"\n}\n' > "$work/settings.json"
cp "$work/settings.json" "$work/settings.orig"
"$bin" install claude-code --file "$work/settings.json" --yes > /dev/null
grep -q '"command": "footprints hook pre"' "$work/settings.json"
grep -q '"command": "footprints hook post"' "$work/settings.json"
"$bin" install claude-code --file "$work/settings.json" --uninstall --yes > /dev/null
cmp "$work/settings.json" "$work/settings.orig"
# --file is the only settings file touched
test -z "$(ls -A "$work/fakehome")"
echo "install: original bytes back"
echo "e2e passed"
