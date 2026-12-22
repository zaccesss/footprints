//! unified diffs from a recorded pre-image to its post-image.

use crate::output::{sanitise, sanitise_lines};
use crate::store::{Action, Store};
use anyhow::Result;
use similar::TextDiff;

enum Side {
    Absent,
    NotStored,
    Bytes(Vec<u8>),
}

fn side(store: &Store, hash: &Option<String>, size: Option<i64>) -> Result<Side> {
    Ok(match (hash, size) {
        (Some(h), _) => Side::Bytes(store.blobs.get(h)?),
        (None, Some(_)) => Side::NotStored,
        (None, None) => Side::Absent,
    })
}

fn is_binary(b: &[u8]) -> bool {
    b.contains(&0) || std::str::from_utf8(b).is_err()
}

/// returns the diff as plain text safe to print on a terminal. Every header and body line is
/// sanitised with tabs kept and ends in a real newline, so file contents can never move the
/// cursor or overwrite a line already shown. Colour is added by the caller, so the same text
/// works in a pipe and a file.
pub fn diff(store: &Store, a: &Action) -> Result<String> {
    render(store, a, true)
}

/// returns the diff with file contents and names exactly as stored, for the MCP server, whose
/// JSON reply escapes every control character and whose reader is an agent, not a terminal.
pub fn diff_raw(store: &Store, a: &Action) -> Result<String> {
    render(store, a, false)
}

/// the path as it appears after `a/` and `b/`. Git-style names use forward slashes, so a
/// Windows path reads `a/C:/work/f.txt`. The slashes are turned first and only then is the
/// path sanitised: the other way round would turn the backslash of an escape such as
/// `\u{202e}` into a slash and hide what was escaped.
fn header_path(target: &str, windows: bool, safe: bool) -> String {
    let path = if windows {
        target.replace('\\', "/")
    } else {
        target.to_string()
    };
    let path = path.trim_start_matches('/');
    if safe {
        sanitise(path).into_owned()
    } else {
        path.to_string()
    }
}

fn render(store: &Store, a: &Action, safe: bool) -> Result<String> {
    // a message quotes the target and note on one line whichever caller asked for it
    if !a.kind.is_file() {
        return Ok(format!(
            "#{} is a {}, not a file change, so there is nothing to diff. Target: {}\n",
            a.id,
            a.kind,
            sanitise(&a.target)
        ));
    }
    let old = side(store, &a.pre_hash, a.pre_size)?;
    let new = side(store, &a.post_hash, a.post_size)?;
    let path = header_path(&a.target, cfg!(windows), safe);
    let old_name = match old {
        Side::Absent => "/dev/null".to_string(),
        _ => format!("a/{path}"),
    };
    let new_name = match new {
        Side::Absent => "/dev/null".to_string(),
        _ => format!("b/{path}"),
    };
    let (old_b, new_b) = match (old, new) {
        (Side::NotStored, _) | (_, Side::NotStored) => {
            return Ok(format!(
                "#{}: {} changed, but one side was not stored, so no diff is available. {}\n",
                a.id,
                sanitise(&a.target),
                sanitise(a.note.as_deref().unwrap_or(""))
            ));
        }
        (o, n) => (bytes(o), bytes(n)),
    };
    if is_binary(&old_b) || is_binary(&new_b) {
        return Ok(format!(
            "Binary files {old_name} and {new_name} differ ({} bytes to {} bytes)\n",
            old_b.len(),
            new_b.len()
        ));
    }
    let old_s = String::from_utf8(old_b).expect("checked utf-8");
    let new_s = String::from_utf8(new_b).expect("checked utf-8");
    if old_s == new_s {
        return Ok(format!(
            "#{}: contents are identical (only metadata changed)\n",
            a.id
        ));
    }
    let mut out = if safe {
        unified_safe(&old_s, &new_s, &old_name, &new_name)
    } else {
        TextDiff::from_lines(&old_s, &new_s)
            .unified_diff()
            .context_radius(3)
            .missing_newline_hint(true)
            .header(&old_name, &new_name)
            .to_string()
    };
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Ok(out)
}

/// the same unified diff as similar writes, built one line at a time. A line ends at a line
/// feed, a carriage return and line feed pair or a lone carriage return. The pair shows as a
/// plain line end, since its carriage return cannot overwrite anything. A lone one is shown
/// as `\r`, since printed as it is it would return the cursor and let the next line hide this
/// one. A last line with no ending gets the usual note.
fn unified_safe(old: &str, new: &str, old_name: &str, new_name: &str) -> String {
    let td = TextDiff::from_lines(old, new);
    let mut out = String::new();
    let mut udiff = td.unified_diff();
    udiff.context_radius(3);
    for (i, hunk) in udiff.iter_hunks().enumerate() {
        if i == 0 {
            out.push_str(&format!("--- {old_name}\n+++ {new_name}\n"));
        }
        out.push_str(&format!("{}\n", hunk.header()));
        for change in hunk.iter_changes() {
            let v = change.value();
            let (body, lone_cr, ended) = if let Some(b) = v.strip_suffix("\r\n") {
                (b, false, true)
            } else if let Some(b) = v.strip_suffix('\n') {
                (b, false, true)
            } else if let Some(b) = v.strip_suffix('\r') {
                (b, true, true)
            } else {
                (v, false, false)
            };
            out.push_str(&change.tag().to_string());
            out.push_str(&sanitise_lines(body));
            if lone_cr {
                out.push_str("\\r");
            }
            out.push('\n');
            if !ended {
                out.push_str("\\ No newline at end of file\n");
            }
        }
    }
    out
}

fn bytes(s: Side) -> Vec<u8> {
    match s {
        Side::Bytes(b) => b,
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(old: &str, new: &str) -> String {
        TextDiff::from_lines(old, new)
            .unified_diff()
            .context_radius(3)
            .missing_newline_hint(true)
            .header("a/f", "b/f")
            .to_string()
    }

    /// ordinary text shows exactly as similar writes it, which is what every earlier version
    /// printed.
    #[test]
    fn ordinary_text_is_unchanged() {
        let cases = [
            ("a\nb\nc\n", "a\nB\nc\n"),
            ("a\nb", "a\nc"),
            ("a\n", "a\nb"),
            ("", "new\nfile\n"),
            ("gone\n", ""),
            ("\tindented\n", "\t\tindented\n"),
            ("caf\u{e9}\n", "caf\u{e9} \u{1f600}\n"),
            (
                "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n",
                "1\nX\n3\n4\n5\n6\n7\n8\n9\n10\nY\n12\n",
            ),
        ];
        for (o, n) in cases {
            assert_eq!(unified_safe(o, n, "a/f", "b/f"), raw(o, n), "{o:?} {n:?}");
        }
    }

    #[test]
    fn crlf_lines_end_in_a_plain_newline() {
        let d = unified_safe("one\r\ntwo\r\n", "one\r\nTWO\r\n", "a/f", "b/f");
        assert!(!d.contains('\r'), "{d:?}");
        assert!(d.contains("\n-two\n+TWO\n"), "{d:?}");
    }

    #[test]
    fn crlf_without_a_final_newline() {
        let d = unified_safe("x\r\nend", "x\r\nEND", "a/f", "b/f");
        assert!(!d.contains('\r'), "{d:?}");
        assert!(
            d.ends_with("-end\n\\ No newline at end of file\n+END\n\\ No newline at end of file\n"),
            "{d:?}"
        );
    }

    #[test]
    fn a_lone_carriage_return_is_escaped() {
        let d = unified_safe("safe\n", "hidden\rshown\n", "a/f", "b/f");
        assert!(!d.contains('\r'), "{d:?}");
        assert!(d.contains("+hidden\\r\n+shown\n"), "{d:?}");
    }

    #[test]
    fn body_controls_are_escaped_and_tabs_kept() {
        let d = unified_safe("a\n", "\tx\x1b]52;c;aGk=\x07\u{202e}\n", "a/f", "b/f");
        assert!(!d.contains('\x1b') && !d.contains('\x07') && !d.contains('\u{202e}'));
        assert!(d.contains("+\tx\\x1b]52;c;aGk=\\x07\\u{202e}\n"), "{d:?}");
        assert!(d.lines().all(|l| !l.is_empty()), "{d:?}");
    }

    /// called with a Windows-style path on every platform, so the order of the two steps is
    /// checked even where the Windows build does not run.
    #[test]
    fn windows_paths_turn_slashes_before_sanitising() {
        let p = "C:\\work\\\u{202e}txt.exe\\\x1b[2J";
        assert_eq!(
            header_path(p, true, true),
            "C:/work/\\u{202e}txt.exe/\\x1b[2J"
        );
        assert_eq!(
            header_path(p, true, false),
            "C:/work/\u{202e}txt.exe/\x1b[2J"
        );
        assert_eq!(header_path("/tmp/\x07f", false, true), "tmp/\\x07f");
    }

    use crate::store::Kind;

    /// a file action whose two sides hold the given contents. `None` leaves a side absent.
    fn recorded(store: &Store, kind: Kind, old: Option<&[u8]>, new: Option<&[u8]>) -> Action {
        let mut a = Action::new("a", "s", kind, "/work/f.txt");
        a.id = 7;
        if let Some(b) = old {
            a.pre_hash = Some(store.blobs.put(b).unwrap());
            a.pre_size = Some(b.len() as i64);
        }
        if let Some(b) = new {
            a.post_hash = Some(store.blobs.put(b).unwrap());
            a.post_size = Some(b.len() as i64);
        }
        a
    }

    fn with_store(f: impl FnOnce(&Store)) {
        let dir = tempfile::tempdir().unwrap();
        f(&Store::open(&dir.path().join("home")).unwrap());
    }

    #[test]
    fn diff_of_a_command_says_nothing_to_diff() {
        with_store(|store| {
            for kind in [Kind::Command, Kind::Network] {
                let mut a = Action::new("a", "s", kind, "curl x\x1b[2J");
                a.id = 4;
                let want = format!(
                    "#4 is a {kind}, not a file change, so there is nothing to diff. \
                     Target: curl x\\x1b[2J\n"
                );
                assert_eq!(diff(store, &a).unwrap(), want);
                // the raw form quotes the target on one line all the same
                assert_eq!(diff_raw(store, &a).unwrap(), want);
            }
        });
    }

    #[test]
    fn binary_files_are_reported_not_printed() {
        with_store(|store| {
            let a = recorded(
                store,
                Kind::FileWrite,
                Some(b"text\n"),
                Some(b"\x00\x01\x02bin"),
            );
            assert_eq!(
                diff(store, &a).unwrap(),
                "Binary files a/work/f.txt and b/work/f.txt differ (5 bytes to 6 bytes)\n"
            );
            // bytes that are not UTF-8 count as binary too
            let a = recorded(store, Kind::FileWrite, Some(b"\xff\xfe"), Some(b"ok\n"));
            assert_eq!(
                diff(store, &a).unwrap(),
                "Binary files a/work/f.txt and b/work/f.txt differ (2 bytes to 3 bytes)\n"
            );
        });
    }

    #[test]
    fn a_created_file_diffs_from_dev_null() {
        with_store(|store| {
            let a = recorded(store, Kind::FileCreate, None, Some(b"new\n"));
            assert_eq!(
                diff(store, &a).unwrap(),
                "--- /dev/null\n+++ b/work/f.txt\n@@ -0,0 +1 @@\n+new\n"
            );
            let a = recorded(store, Kind::FileDelete, Some(b"old\n"), None);
            assert_eq!(
                diff(store, &a).unwrap(),
                "--- a/work/f.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-old\n"
            );
            // an empty file made from nothing has no lines to show
            let a = recorded(store, Kind::FileCreate, None, Some(b""));
            assert_eq!(
                diff(store, &a).unwrap(),
                "#7: contents are identical (only metadata changed)\n"
            );
        });
    }

    #[test]
    fn identical_contents_are_reported() {
        with_store(|store| {
            let a = recorded(store, Kind::FileWrite, Some(b"same\n"), Some(b"same\n"));
            assert_eq!(
                diff(store, &a).unwrap(),
                "#7: contents are identical (only metadata changed)\n"
            );
        });
    }

    #[test]
    fn the_raw_diff_keeps_names_and_contents_as_stored() {
        with_store(|store| {
            let mut a = recorded(store, Kind::FileWrite, Some(b"a\n"), Some(b"\x1b[2Jb\n"));
            a.target = "/work/\u{202e}f.txt".into();
            let raw = diff_raw(store, &a).unwrap();
            assert_eq!(
                raw,
                "--- a/work/\u{202e}f.txt\n+++ b/work/\u{202e}f.txt\n@@ -1 +1 @@\n-a\n+\x1b[2Jb\n"
            );
            let safe = diff(store, &a).unwrap();
            assert_eq!(
                safe,
                "--- a/work/\\u{202e}f.txt\n+++ b/work/\\u{202e}f.txt\n@@ -1 +1 @@\n-a\n+\\x1b[2Jb\n"
            );
        });
    }
}
