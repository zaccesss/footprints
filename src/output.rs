//! human-readable output. Every piece of meaning is carried by text, so colour is only ever
//! an extra and the output reads the same with `NO_COLOR` set or through a screen reader.

use crate::store::{Action, Kind, Status};
use std::borrow::Cow;
use std::fmt::Write as _;
use std::io::IsTerminal;

/// colour is used only on a terminal or when `CLICOLOR_FORCE` asks for it, never when
/// `NO_COLOR` is set to a value that is not empty (see https://no-color.org) and never for
/// `TERM=dumb` unless forced.
pub fn use_colour(disabled_by_flag: bool) -> bool {
    if disabled_by_flag {
        return false;
    }
    if std::env::var_os("NO_COLOR").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    // CLICOLOR_FORCE (see https://bixense.com/clicolors) asks for colour through a pipe, which
    // is how a recording such as the README demo captures it; NO_COLOR above still wins
    if std::env::var_os("CLICOLOR_FORCE").is_some_and(|v| !v.is_empty() && v != "0") {
        return true;
    }
    if std::env::var("TERM").is_ok_and(|t| t == "dumb") {
        return false;
    }
    std::io::stdout().is_terminal()
}

/// true for a character that can drive a terminal, reorder what is on screen or hide text:
/// the C0 and C1 control ranges, DEL, the bidirectional controls, the Unicode line separators,
/// invisible format characters and the blank fillers (the combining grapheme joiner and the
/// Hangul fillers) that no real name needs. The zero width joiner and non joiner are left
/// alone because emoji sequences in real file names use them.
fn is_unsafe(c: char) -> bool {
    matches!(
        c,
        '\u{0}'..='\u{1f}'
            | '\u{7f}'..='\u{9f}'
            | '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'
            | '\u{1160}'
            | '\u{180e}'
            | '\u{200b}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206f}'
            | '\u{3164}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff9}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e007f}'
    )
}

/// writes the visible form of one unsafe character, which is always plain printable ASCII.
fn push_escape(out: &mut String, c: char) {
    match c {
        '\n' => out.push_str("\\n"),
        '\r' => out.push_str("\\r"),
        '\t' => out.push_str("\\t"),
        c if (c as u32) < 0x80 => {
            let _ = write!(out, "\\x{:02x}", c as u32);
        }
        c => {
            let _ = write!(out, "\\u{{{:x}}}", c as u32);
        }
    }
}

fn escape(s: &str, keep: fn(char) -> bool) -> Cow<'_, str> {
    let unsafe_here = |c: char| is_unsafe(c) && !keep(c);
    let Some(first) = s.find(unsafe_here) else {
        return Cow::Borrowed(s);
    };
    let mut out = String::with_capacity(s.len() + 16);
    out.push_str(&s[..first]);
    for c in s[first..].chars() {
        if unsafe_here(c) {
            push_escape(&mut out, c);
        } else {
            out.push(c);
        }
    }
    Cow::Owned(out)
}

/// text from the ledger made safe to print on one line. The agent chooses the command, the
/// description, the session name and file names, so each control character is shown as a
/// visible escape such as `\x1b` or `\u{202e}` and none can move the cursor, clear the screen,
/// set the clipboard, reorder the row or start a new one. A clean string comes back borrowed.
pub fn sanitise(s: &str) -> Cow<'_, str> {
    escape(s, |_| false)
}

/// as [`sanitise`] for text the tool itself lays out over several lines: a newline and a tab
/// stay as they are and everything else is escaped. Text an agent chose goes through
/// [`sanitise`] before it is placed in such a layout.
pub fn sanitise_lines(s: &str) -> Cow<'_, str> {
    escape(s, |c| c == '\n' || c == '\t')
}

pub struct Paint {
    pub on: bool,
}

impl Paint {
    fn wrap(&self, code: &str, s: &str) -> String {
        if self.on {
            format!("\x1b[{code}m{s}\x1b[0m")
        } else {
            s.to_string()
        }
    }
    pub fn bold(&self, s: &str) -> String {
        self.wrap("1", s)
    }
    pub fn added(&self, s: &str) -> String {
        self.wrap("32", s)
    }
    pub fn removed(&self, s: &str) -> String {
        self.wrap("31", s)
    }
    pub fn info(&self, s: &str) -> String {
        self.wrap("36", s)
    }
    pub fn warn(&self, s: &str) -> String {
        self.wrap("33", s)
    }
}

pub fn colour_diff(text: &str, p: &Paint) -> String {
    if !p.on {
        return text.to_string();
    }
    let mut out = String::with_capacity(text.len() + 64);
    for line in text.split_inclusive('\n') {
        let (body, nl) = match line.strip_suffix('\n') {
            Some(b) => (b, "\n"),
            None => (line, ""),
        };
        let painted = if body.starts_with("+++") || body.starts_with("---") {
            p.bold(body)
        } else if body.starts_with('+') {
            p.added(body)
        } else if body.starts_with('-') {
            p.removed(body)
        } else if body.starts_with("@@") {
            p.info(body)
        } else {
            body.to_string()
        };
        out.push_str(&painted);
        out.push_str(nl);
    }
    out
}

pub fn format_time(ms: i64) -> String {
    use chrono::{Local, TimeZone};
    match Local.timestamp_millis_opt(ms).single() {
        Some(t) => t.format("%Y-%m-%d %H:%M:%S").to_string(),
        None => ms.to_string(),
    }
}

/// a short state word that says whether the action can be undone.
pub fn state(a: &Action) -> &'static str {
    match a.status {
        Status::Undone => "undone",
        Status::Pending => "pending",
        Status::Recorded if a.reversible => "reversible",
        Status::Recorded => "not reversible",
    }
}

/// one line of ledger text cut to `max` visible characters with "..." at the end. The text is
/// sanitised first and the cut falls between whole characters of the original, so an escape
/// such as `\u{202e}` is shown in full or left out, never cut in half.
fn clip(s: &str, max: usize) -> String {
    let safe = sanitise(s);
    if safe.chars().count() <= max {
        return safe.into_owned();
    }
    let room = max.saturating_sub(3);
    let mut out = String::with_capacity(max + 8);
    let mut used = 0;
    let mut one = [0u8; 4];
    for c in s.chars() {
        let piece = sanitise(c.encode_utf8(&mut one));
        let n = piece.chars().count();
        if used + n > room {
            break;
        }
        out.push_str(&piece);
        used += n;
    }
    out.push_str("...");
    out
}

fn display_target(a: &Action) -> String {
    let mut t = if a.kind.is_file() {
        sanitise(&tilde(&a.target)).into_owned()
    } else {
        clip(&a.target, 72)
    };
    if let Some(p) = a.parent_id {
        t.push_str(&format!(" (via #{p})"));
    }
    if let Some(u) = a.undo_of {
        t.push_str(&format!(" (undo of #{u})"));
    }
    t
}

/// paths under the current directory are shown relative to it, which is how they were most
/// likely typed; anything else keeps its full path with the home directory shortened to `~`.
fn tilde(path: &str) -> String {
    let p = std::path::Path::new(path);
    if let Ok(cwd) = std::env::current_dir() {
        let canon = crate::platform::canonical(&cwd).unwrap_or(cwd);
        if let Ok(rest) = p.strip_prefix(&canon)
            && !rest.as_os_str().is_empty()
        {
            return rest.to_string_lossy().into_owned();
        }
    }
    if let Some(h) = crate::platform::home_dir()
        && let Ok(rest) = p.strip_prefix(&h)
        && !rest.as_os_str().is_empty()
    {
        return format!("~{}{}", std::path::MAIN_SEPARATOR, rest.to_string_lossy());
    }
    path.to_string()
}

/// the timeline as an aligned table. Columns are padded with spaces only, so the table also
/// reads correctly in a braille display or a screen reader's line mode.
pub fn log_table(actions: &[Action], p: &Paint) -> String {
    if actions.is_empty() {
        return "No actions recorded yet.\n".into();
    }
    let headers = ["ID", "TIME", "AGENT", "SESSION", "KIND", "STATE", "TARGET"];
    let rows: Vec<[String; 7]> = actions
        .iter()
        .map(|a| {
            [
                a.id.to_string(),
                format_time(a.time_ms),
                clip(&a.agent, 16),
                clip(&a.session, 16),
                a.kind.to_string(),
                state(a).to_string(),
                display_target(a),
            ]
        })
        .collect();
    let mut widths = headers.map(str::len);
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            widths[i] = widths[i].max(c.chars().count());
        }
    }
    let mut out = String::new();
    let header: Vec<String> = headers
        .iter()
        .enumerate()
        .map(|(i, h)| pad(h, widths[i], i == 0))
        .collect();
    out.push_str(&p.bold(header.join("  ").trim_end()));
    out.push('\n');
    for (r, a) in rows.iter().zip(actions) {
        let cells: Vec<String> = r
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let padded = pad(c, widths[i], i == 0);
                if i == 5 {
                    match a.status {
                        Status::Recorded if !a.reversible => p.warn(&padded),
                        _ => padded,
                    }
                } else {
                    padded
                }
            })
            .collect();
        out.push_str(cells.join("  ").trim_end());
        out.push('\n');
    }
    out
}

fn pad(s: &str, w: usize, right: bool) -> String {
    if right {
        format!("{s:>w$}")
    } else {
        format!("{s:<w$}")
    }
}

/// ledger text that keeps its own line breaks, as a command or an intent may: each line is
/// sanitised on its own and every other control, a tab or a carriage return included, is
/// escaped.
fn multi_line(s: &str) -> String {
    s.split('\n')
        .map(|l| sanitise(l))
        .collect::<Vec<_>>()
        .join("\n")
}

/// every field of one action as `label: value` lines. Text the agent chose is sanitised, so
/// the only line breaks are the tool's own and those of a command or an intent. Each
/// continuation line is indented under its label.
pub fn show(a: &Action, children: &[Action]) -> String {
    let one = |s: &str| sanitise(s).into_owned();
    let mut lines: Vec<(String, String)> = vec![
        ("id".into(), a.id.to_string()),
        ("time".into(), format_time(a.time_ms)),
    ];
    if let Some(e) = a.end_time_ms {
        lines.push(("finished".into(), format_time(e)));
    }
    lines.push(("agent".into(), one(&a.agent)));
    lines.push(("session".into(), one(&a.session)));
    lines.push(("kind".into(), a.kind.to_string()));
    lines.push(("state".into(), state(a).to_string()));
    let (label, target) = match a.kind {
        Kind::Command => ("command", multi_line(&a.target)),
        Kind::Network => ("request", one(&a.target)),
        _ => ("path", one(&a.target)),
    };
    lines.push((label.into(), target));
    if let Some(i) = &a.intent {
        lines.push(("intent".into(), multi_line(i)));
    }
    if let Some(t) = &a.tool {
        lines.push(("tool".into(), one(t)));
    }
    if a.kind.is_file() {
        lines.push(("pre-image".into(), image(&a.pre_hash, a.pre_size)));
        lines.push(("post-image".into(), image(&a.post_hash, a.post_size)));
    }
    if let Some(c) = &a.cwd {
        lines.push(("directory".into(), one(c)));
    }
    if let Some(p) = a.parent_id {
        lines.push(("part of".into(), format!("#{p}")));
    }
    if let Some(u) = a.undo_of {
        lines.push(("undo of".into(), format!("#{u}")));
    }
    if let Some(u) = a.undone_by {
        lines.push(("undone by".into(), format!("#{u}")));
    }
    if let Some(n) = &a.note {
        lines.push(("note".into(), one(n)));
    }
    if !children.is_empty() {
        let ids: Vec<String> = children
            .iter()
            .map(|c| format!("#{} {} {}", c.id, c.kind, sanitise(&tilde(&c.target))))
            .collect();
        lines.push(("file changes".into(), ids.join("\n")));
    }
    let w = lines.iter().map(|(l, _)| l.len()).max().unwrap_or(0) + 1;
    lines
        .into_iter()
        .map(|(l, v)| {
            let v = v.replace('\n', &format!("\n{:w$} ", ""));
            format!("{:<w$} {v}\n", format!("{l}:"))
        })
        .collect()
}

fn image(hash: &Option<String>, size: Option<i64>) -> String {
    match (hash, size) {
        (Some(h), Some(s)) => format!("blake3 {h} ({s} bytes)"),
        (None, Some(s)) => format!("not stored ({s} bytes; the note says why)"),
        _ => "none (file did not exist)".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn has_raw_control(s: &str) -> bool {
        s.chars().any(|c| c != '\n' && is_unsafe(c))
    }

    #[test]
    fn every_unsafe_class_is_escaped() {
        let cases = [
            ("\x00", "\\x00"),
            ("\x07", "\\x07"),
            ("\x1b", "\\x1b"),
            ("\n", "\\n"),
            ("\r", "\\r"),
            ("\t", "\\t"),
            ("\x7f", "\\x7f"),
            ("\u{80}", "\\u{80}"),
            ("\u{9b}", "\\u{9b}"),
            ("\u{9f}", "\\u{9f}"),
            ("\u{ad}", "\\u{ad}"),
            ("\u{61c}", "\\u{61c}"),
            ("\u{200e}", "\\u{200e}"),
            ("\u{202a}", "\\u{202a}"),
            ("\u{202e}", "\\u{202e}"),
            ("\u{2066}", "\\u{2066}"),
            ("\u{2069}", "\\u{2069}"),
            ("\u{2028}", "\\u{2028}"),
            ("\u{2029}", "\\u{2029}"),
            ("\u{200b}", "\\u{200b}"),
            ("\u{2060}", "\\u{2060}"),
            ("\u{feff}", "\\u{feff}"),
            ("\u{e0041}", "\\u{e0041}"),
        ];
        for (raw, shown) in cases {
            assert_eq!(sanitise(raw), shown, "{raw:?}");
            assert_eq!(sanitise(&format!("a{raw}b")), format!("a{shown}b"));
        }
    }

    #[test]
    fn invisible_fillers_are_escaped() {
        for c in ['\u{34f}', '\u{115f}', '\u{1160}', '\u{3164}', '\u{ffa0}'] {
            let shown = format!("\\u{{{:x}}}", c as u32);
            assert_eq!(sanitise(&format!("a{c}b")), format!("a{shown}b"), "{c:?}");
        }
    }

    #[test]
    fn joiners_in_emoji_and_ordinary_text_are_kept() {
        let family = "\u{1f468}\u{200d}\u{1f469}\u{200d}\u{1f467} caf\u{e9} \u{65e5}\u{672c}";
        assert!(matches!(sanitise(family), Cow::Borrowed(s) if s == family));
        assert!(matches!(sanitise("plain/path.txt"), Cow::Borrowed(_)));
    }

    #[test]
    fn sanitise_lines_keeps_only_newline_and_tab() {
        assert_eq!(sanitise_lines("a\tb\nc\r\x1b"), "a\tb\nc\\r\\x1b");
    }

    #[test]
    fn clip_never_splits_an_escape() {
        // 66 plain characters leave 3 of the 69 before the dots, too few for an 8-character escape
        let s = format!("{}\u{202e}{}", "x".repeat(66), "y".repeat(20));
        let c = clip(&s, 72);
        assert_eq!(c, format!("{}...", "x".repeat(66)));
        let s = format!("{}\u{202e}{}", "x".repeat(60), "y".repeat(20));
        let c = clip(&s, 72);
        assert_eq!(c, format!("{}\\u{{202e}}{}...", "x".repeat(60), "y"));
        assert_eq!(c.chars().count(), 72);
        for cut in 0..90 {
            let s = format!("{}\x1b[31m{}", "a".repeat(cut), "b".repeat(90));
            let c = clip(&s, 72);
            assert!(c.chars().count() <= 72, "{c}");
            assert!(!has_raw_control(&c), "{c:?}");
            let body = c.trim_end_matches("...");
            assert!(
                !body.ends_with('\\') && !body.ends_with("\\x") && !body.ends_with("\\x1"),
                "{c}"
            );
        }
        assert_eq!(clip("short\nline", 72), "short\\nline");
    }

    fn hostile() -> Action {
        let mut a = Action::new(
            "agent\x1b[2J",
            "sess\u{202e}ion",
            Kind::Command,
            "echo one\necho\ttwo\r\x1b]0;title\x07",
        );
        a.id = 7;
        a.intent = Some("first\nsecond\x1b[1A".into());
        a.tool = Some("Bash\x07".into());
        a.cwd = Some("/work/\u{2028}dir".into());
        a.note = Some("failed: \x1b[31mred\x07".into());
        a
    }

    #[test]
    fn log_table_prints_no_raw_control() {
        let mut file = Action::new("a", "s", Kind::FileWrite, "/x/\x1b[2Jname\u{feff}.txt");
        file.id = 8;
        let t = log_table(&[hostile(), file], &Paint { on: false });
        assert!(!has_raw_control(&t), "{t:?}");
        assert!(t.contains("agent\\x1b[2J"), "{t}");
        assert!(
            t.contains("echo one\\necho\\ttwo\\r\\x1b]0;title\\x07"),
            "{t}"
        );
        assert!(t.contains("\\x1b[2Jname\\u{feff}.txt"), "{t}");
        assert_eq!(t.lines().count(), 3);
    }

    #[test]
    fn show_prints_no_raw_control_and_keeps_command_lines() {
        let mut child = Action::new("a", "s", Kind::FileCreate, "/x/\x1bchild");
        child.id = 9;
        let s = show(&hostile(), &[child]);
        assert!(!has_raw_control(&s), "{s:?}");
        let w = "file changes: ".len();
        let pad = " ".repeat(w);
        assert!(
            s.contains(&format!(
                "command:      echo one\n{pad}echo\\ttwo\\r\\x1b]0;title\\x07\n"
            )),
            "{s}"
        );
        assert!(
            s.contains(&format!("intent:       first\n{pad}second\\x1b[1A\n")),
            "{s}"
        );
        assert!(s.contains("agent:        agent\\x1b[2J\n"), "{s}");
        assert!(s.contains("session:      sess\\u{202e}ion\n"), "{s}");
        assert!(s.contains("tool:         Bash\\x07\n"), "{s}");
        assert!(s.contains("directory:    /work/\\u{2028}dir\n"), "{s}");
        assert!(
            s.contains("note:         failed: \\x1b[31mred\\x07\n"),
            "{s}"
        );
        assert!(s.contains("#9 file_create /x/\\x1bchild\n"), "{s}");
    }

    fn file(id: i64, target: &str) -> Action {
        let mut a = Action::new("a", "s", Kind::FileWrite, target);
        a.id = id;
        a
    }

    #[test]
    fn each_status_has_its_own_state_word() {
        let mut a = file(1, "/x");
        a.status = Status::Recorded;
        a.reversible = true;
        assert_eq!(state(&a), "reversible");
        a.reversible = false;
        assert_eq!(state(&a), "not reversible");
        a.status = Status::Pending;
        assert_eq!(state(&a), "pending");
        // an undone action stays undone whatever it once was
        a.status = Status::Undone;
        assert_eq!(state(&a), "undone");
        a.reversible = true;
        assert_eq!(state(&a), "undone");
    }

    #[test]
    fn clip_keeps_short_text_and_cuts_long_text_at_the_limit() {
        assert_eq!(clip("", 72), "");
        let exact = "x".repeat(72);
        assert_eq!(clip(&exact, 72), exact);
        let long = "y".repeat(73);
        let c = clip(&long, 72);
        assert_eq!(c, format!("{}...", "y".repeat(69)));
        assert_eq!(c.chars().count(), 72);
        // a limit counts characters, not bytes
        let wide = "\u{e9}".repeat(20);
        assert_eq!(clip(&wide, 16), format!("{}...", "\u{e9}".repeat(13)));
        assert_eq!(clip(&wide, 20), wide);
    }

    #[test]
    fn tilde_shortens_the_current_folder_and_the_home_folder() {
        let cwd = std::env::current_dir().unwrap();
        let cwd = crate::platform::canonical(&cwd).unwrap_or(cwd);
        let inside = cwd.join("sub").join("f.txt");
        assert_eq!(
            tilde(&inside.to_string_lossy()),
            std::path::Path::new("sub").join("f.txt").to_string_lossy()
        );
        // the folder itself is never shown as an empty name
        let own = tilde(&cwd.to_string_lossy());
        let last = cwd.file_name().unwrap().to_string_lossy();
        assert!(own.len() > last.len() && own.ends_with(&*last), "{own}");
        if let Some(h) = crate::platform::home_dir()
            && !cwd.starts_with(&h)
        {
            let p = h.join("notes").join("a.md");
            let sep = std::path::MAIN_SEPARATOR;
            assert_eq!(tilde(&p.to_string_lossy()), format!("~{sep}notes{sep}a.md"));
        }
        let elsewhere = if cfg!(windows) {
            "Z:\\nowhere\\f.txt"
        } else {
            "/nowhere/f.txt"
        };
        assert_eq!(tilde(elsewhere), elsewhere);
    }

    #[test]
    fn display_target_names_the_parent_and_the_undone_action() {
        let cwd = std::env::current_dir().unwrap();
        let cwd = crate::platform::canonical(&cwd).unwrap_or(cwd);
        let mut a = file(3, &cwd.join("f.txt").to_string_lossy());
        assert_eq!(display_target(&a), "f.txt");
        a.parent_id = Some(1);
        assert_eq!(display_target(&a), "f.txt (via #1)");
        a.undo_of = Some(2);
        assert_eq!(display_target(&a), "f.txt (via #1) (undo of #2)");
        a.parent_id = None;
        assert_eq!(display_target(&a), "f.txt (undo of #2)");

        // a command is clipped and never treated as a path
        let mut c = Action::new("a", "s", Kind::Command, &"echo ".repeat(20));
        c.id = 4;
        assert_eq!(
            display_target(&c),
            format!("{}...", &"echo ".repeat(20)[..69])
        );
        let mut n = Action::new("a", "s", Kind::Network, "https://example.com/\nx");
        n.id = 5;
        n.parent_id = Some(4);
        assert_eq!(display_target(&n), "https://example.com/\\nx (via #4)");
    }

    #[test]
    fn an_empty_log_says_so() {
        for on in [false, true] {
            assert_eq!(log_table(&[], &Paint { on }), "No actions recorded yet.\n");
        }
    }

    #[test]
    fn image_says_how_each_side_was_kept() {
        assert_eq!(
            image(&Some("ab12".into()), Some(3)),
            "blake3 ab12 (3 bytes)"
        );
        assert_eq!(
            image(&None, Some(1 << 30)),
            "not stored (1073741824 bytes; the note says why)"
        );
        assert_eq!(image(&None, None), "none (file did not exist)");
    }
}
