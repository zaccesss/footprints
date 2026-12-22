//! `footprints install <agent>`: adds the footprints hooks to an agent's settings file after
//! showing the change as a diff and asking.
//!
//! the merge is planned once as a list of operations on paths, then applied twice: to a parsed
//! `serde_json::Value` and as text splices at byte spans found by a small strict scanner. The
//! spliced text must parse to exactly the merged value, so the file keeps its layout, its key
//! order and every byte footprints did not need to touch. Otherwise nothing is written at all.

use crate::output::{sanitise, sanitise_lines};
use crate::undo::Refused;
use anyhow::{Context, Result};
use serde_json::Value;
use std::fs;
use std::io::{self, BufRead, IsTerminal, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};

/// the agents footprints can connect to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Agent {
    ClaudeCode,
    Cursor,
    Codex,
    Gemini,
}

impl Agent {
    /// the name used on the command line.
    pub fn name(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "claude-code",
            Agent::Cursor => "cursor",
            Agent::Codex => "codex",
            Agent::Gemini => "gemini",
        }
    }

    /// the embedded example configuration, printed as is by `--print`.
    pub fn snippet(self) -> &'static str {
        match self {
            Agent::ClaudeCode => crate::CLAUDE_CODE_SETTINGS,
            Agent::Cursor => crate::CURSOR_HOOKS,
            Agent::Codex => crate::CODEX_HOOKS,
            Agent::Gemini => crate::GEMINI_SETTINGS,
        }
    }

    /// Cursor lists commands straight in each event array. The others wrap them in matcher
    /// groups that hold a `hooks` array.
    fn nested(self) -> bool {
        !matches!(self, Agent::Cursor)
    }

    /// the settings file inside a project folder.
    pub fn project_file(self, dir: &Path) -> PathBuf {
        match self {
            Agent::ClaudeCode => dir.join(".claude").join("settings.json"),
            Agent::Cursor => dir.join(".cursor").join("hooks.json"),
            Agent::Codex => dir.join(".codex").join("hooks.json"),
            Agent::Gemini => dir.join(".gemini").join("settings.json"),
        }
    }

    /// the user-level settings file, with any warning about a vendor variable that was set
    /// but could not be used.
    pub fn user_file(self) -> Result<(PathBuf, Vec<String>)> {
        let mut warnings = Vec::new();
        let (var, inside): (&str, &[&str]) = match self {
            Agent::ClaudeCode => ("CLAUDE_CONFIG_DIR", &["settings.json"]),
            Agent::Codex => ("CODEX_HOME", &["hooks.json"]),
            Agent::Gemini => ("GEMINI_CLI_HOME", &[".gemini", "settings.json"]),
            Agent::Cursor => ("", &[]),
        };
        if !var.is_empty()
            && let Some(v) = std::env::var_os(var)
        {
            let p = PathBuf::from(&v);
            if p.as_os_str().is_empty() {
                warnings.push(format!("{var} is set but empty, so it is ignored"));
            } else if !p.is_absolute() {
                warnings.push(format!(
                    "{var} is not an absolute path ({}), so it is ignored",
                    sanitise(&p.to_string_lossy())
                ));
            } else {
                return Ok((inside.iter().fold(p, |acc, part| acc.join(part)), warnings));
            }
        }
        // Cursor's own site does not document where the user-level file lives on Windows, so
        // guessing could write hooks that never run
        if self == Agent::Cursor && cfg!(windows) {
            return Err(Refused(
                "Cursor's documentation does not give the user-level hooks file on Windows, so \
                 nothing was written. Use --project for .cursor\\hooks.json in this folder or \
                 --file PATH"
                    .into(),
            )
            .into());
        }
        let home = crate::platform::home_dir().ok_or_else(|| {
            Refused(
                "the home folder is not known (HOME or USERPROFILE is not set), so nothing was \
                 written. Use --project or --file PATH"
                    .into(),
            )
        })?;
        let rel: &[&str] = match self {
            Agent::ClaudeCode => &[".claude", "settings.json"],
            Agent::Cursor => &[".cursor", "hooks.json"],
            Agent::Codex => &[".codex", "hooks.json"],
            Agent::Gemini => &[".gemini", "settings.json"],
        };
        Ok((rel.iter().fold(home, |acc, part| acc.join(part)), warnings))
    }

    fn label(self) -> &'static str {
        match self {
            Agent::ClaudeCode => "Claude Code",
            Agent::Cursor => "Cursor",
            Agent::Codex => "Codex",
            Agent::Gemini => "Gemini CLI",
        }
    }
}

/// which file to change.
#[derive(Debug, Clone)]
pub enum Scope {
    User,
    Project,
    File(PathBuf),
}

/// what the command was asked to do.
#[derive(Debug, Clone)]
pub struct Options {
    pub scope: Scope,
    pub yes: bool,
    pub uninstall: bool,
}

// ---------------------------------------------------------------------------------------------
// the scanner

/// the depth serde_json accepts, so the scanner and the parser agree on every input.
const MAX_DEPTH: usize = 127;

#[derive(Debug)]
enum Node {
    Object {
        start: usize,
        end: usize,
        members: Vec<Member>,
    },
    Array {
        start: usize,
        end: usize,
        items: Vec<Node>,
    },
    Scalar {
        start: usize,
        end: usize,
    },
}

#[derive(Debug)]
struct Member {
    key: String,
    key_start: usize,
    value: Node,
}

impl Node {
    fn start(&self) -> usize {
        match self {
            Node::Object { start, .. } | Node::Array { start, .. } | Node::Scalar { start, .. } => {
                *start
            }
        }
    }
    fn end(&self) -> usize {
        match self {
            Node::Object { end, .. } | Node::Array { end, .. } | Node::Scalar { end, .. } => *end,
        }
    }
}

struct Scanner<'a> {
    s: &'a [u8],
    text: &'a str,
    pos: usize,
}

fn is_ws(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r')
}

impl<'a> Scanner<'a> {
    fn ws(&mut self) {
        while self.pos < self.s.len() && is_ws(self.s[self.pos]) {
            self.pos += 1;
        }
    }

    fn err<T>(&self, what: &str) -> Result<T, String> {
        Err(format!("{what} at byte {}", self.pos))
    }

    fn value(&mut self, depth: usize) -> Result<Node, String> {
        self.ws();
        match self.s.get(self.pos) {
            None => self.err("unexpected end"),
            Some(b'{') => self.object(depth + 1),
            Some(b'[') => self.array(depth + 1),
            Some(b'"') => {
                let (start, end) = self.string()?;
                Ok(Node::Scalar { start, end })
            }
            Some(_) => {
                let start = self.pos;
                while self.pos < self.s.len()
                    && !is_ws(self.s[self.pos])
                    && !matches!(self.s[self.pos], b',' | b']' | b'}' | b':')
                {
                    self.pos += 1;
                }
                let slice = &self.text[start..self.pos];
                // serde_json judges each number and literal, so no grammar is repeated here
                match serde_json::from_str::<Value>(slice) {
                    Ok(Value::Null | Value::Bool(_) | Value::Number(_)) => Ok(Node::Scalar {
                        start,
                        end: self.pos,
                    }),
                    _ => self.err("bad literal"),
                }
            }
        }
    }

    fn string(&mut self) -> Result<(usize, usize), String> {
        let start = self.pos;
        self.pos += 1;
        loop {
            match self.s.get(self.pos) {
                None => return self.err("unterminated string"),
                Some(b'\\') => self.pos += 2,
                Some(b'"') => {
                    self.pos += 1;
                    break;
                }
                Some(_) => self.pos += 1,
            }
        }
        if self.pos > self.s.len() {
            return self.err("unterminated string");
        }
        match serde_json::from_str::<String>(&self.text[start..self.pos]) {
            Ok(_) => Ok((start, self.pos)),
            Err(_) => self.err("bad string"),
        }
    }

    fn object(&mut self, depth: usize) -> Result<Node, String> {
        if depth > MAX_DEPTH {
            return self.err("too deep");
        }
        let start = self.pos;
        self.pos += 1;
        let mut members = Vec::new();
        self.ws();
        if self.s.get(self.pos) == Some(&b'}') {
            self.pos += 1;
            return Ok(Node::Object {
                start,
                end: self.pos,
                members,
            });
        }
        loop {
            self.ws();
            if self.s.get(self.pos) != Some(&b'"') {
                return self.err("expected a key");
            }
            let (ks, ke) = self.string()?;
            let key: String =
                serde_json::from_str(&self.text[ks..ke]).map_err(|e| e.to_string())?;
            self.ws();
            if self.s.get(self.pos) != Some(&b':') {
                return self.err("expected a colon");
            }
            self.pos += 1;
            let value = self.value(depth)?;
            members.push(Member {
                key,
                key_start: ks,
                value,
            });
            self.ws();
            match self.s.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b'}') => {
                    self.pos += 1;
                    return Ok(Node::Object {
                        start,
                        end: self.pos,
                        members,
                    });
                }
                _ => return self.err("expected a comma or a closing brace"),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<Node, String> {
        if depth > MAX_DEPTH {
            return self.err("too deep");
        }
        let start = self.pos;
        self.pos += 1;
        let mut items = Vec::new();
        self.ws();
        if self.s.get(self.pos) == Some(&b']') {
            self.pos += 1;
            return Ok(Node::Array {
                start,
                end: self.pos,
                items,
            });
        }
        loop {
            items.push(self.value(depth)?);
            self.ws();
            match self.s.get(self.pos) {
                Some(b',') => self.pos += 1,
                Some(b']') => {
                    self.pos += 1;
                    return Ok(Node::Array {
                        start,
                        end: self.pos,
                        items,
                    });
                }
                _ => return self.err("expected a comma or a closing bracket"),
            }
        }
    }
}

/// scans `text` from byte `from` (past any byte order mark) into a tree of byte spans.
fn scan(text: &str, from: usize) -> Result<Node, String> {
    let mut sc = Scanner {
        s: text.as_bytes(),
        text,
        pos: from,
    };
    let root = sc.value(0)?;
    sc.ws();
    if sc.pos != text.len() {
        return sc.err("trailing characters");
    }
    Ok(root)
}

// ---------------------------------------------------------------------------------------------
// the plan

#[derive(Debug, Clone, PartialEq)]
enum Seg {
    Key(String),
    Index(usize),
}

/// a value taken from the embedded example, with its own text so an insert keeps the
/// example's key order and shape.
#[derive(Debug, Clone)]
struct Fragment {
    value: Value,
    text: String,
    /// the indentation level of the line the fragment starts on in the example
    level: usize,
}

#[derive(Debug, Clone)]
enum Op {
    AddMembers {
        obj: Vec<Seg>,
        members: Vec<(String, Fragment)>,
    },
    RemoveMembers {
        obj: Vec<Seg>,
        keys: Vec<String>,
    },
    ReplaceItem {
        arr: Vec<Seg>,
        index: usize,
        with: Fragment,
    },
    RemoveItems {
        arr: Vec<Seg>,
        indices: Vec<usize>,
    },
    AppendItem {
        arr: Vec<Seg>,
        with: Fragment,
    },
}

/// the example's indentation unit (all four use two spaces).
const EXAMPLE_UNIT: usize = 2;

fn line_indent(text: &str, pos: usize) -> &str {
    let ls = text[..pos].rfind('\n').map_or(0, |i| i + 1);
    let line = &text[ls..];
    let n = line
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    &line[..n]
}

fn fragment(text: &str, node: &Node) -> Fragment {
    let t = &text[node.start()..node.end()];
    Fragment {
        value: serde_json::from_str(t).expect("the embedded example is valid JSON"),
        text: t.to_string(),
        level: line_indent(text, node.start()).len() / EXAMPLE_UNIT,
    }
}

fn member<'a>(node: &'a Node, key: &str) -> Option<&'a Node> {
    match node {
        // a repeated key resolves to the last one, as serde_json does
        Node::Object { members, .. } => members
            .iter()
            .rev()
            .find(|m| m.key == key)
            .map(|m| &m.value),
        _ => None,
    }
}

/// the words of a command with the bytes each was written in, split on white space with
/// single and double quotes grouping. Outside quotes a backslash before a space or a tab
/// stands for that one character, as in `My\ Tools` (the form macOS Terminal gives a
/// dragged-in file). Two backslashes in a row stay as written and escape nothing after them.
/// Every other backslash is a plain character, inside quotes or out, since Windows paths are
/// full of them. That includes one before a quote, which sh would read as an escaped quote:
/// the same bytes in `C:\"Program Files"\footprints\footprints.exe` are a path cmd.exe
/// accepts, so the quote opens and closes as usual.
fn tokens(cmd: &str) -> Vec<(String, Range<usize>)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut start: Option<usize> = None;
    let mut quote: Option<char> = None;
    let mut chars = cmd.char_indices().peekable();
    while let Some((i, c)) = chars.next() {
        match quote {
            Some(q) if c == q => quote = None,
            Some(_) => cur.push(c),
            // a doubled backslash is one escaped backslash to sh and two plain ones to cmd.exe,
            // so in both it escapes nothing after it
            None if c == '\\' && chars.peek().is_some_and(|&(_, n)| n == '\\') => {
                chars.next();
                cur.push_str("\\\\");
                start.get_or_insert(i);
            }
            None if c == '\\' && chars.peek().is_some_and(|&(_, n)| matches!(n, ' ' | '\t')) => {
                let (_, n) = chars.next().expect("the next character was just seen");
                cur.push(n);
                start.get_or_insert(i);
            }
            None if c == '"' || c == '\'' => {
                quote = Some(c);
                start.get_or_insert(i);
            }
            None if c.is_whitespace() => {
                if let Some(s) = start.take() {
                    out.push((std::mem::take(&mut cur), s..i));
                }
            }
            None => {
                cur.push(c);
                start.get_or_insert(i);
            }
        }
    }
    if let Some(s) = start {
        out.push((cur, s..cmd.len()));
    }
    out
}

/// true when a command is a `footprints hook` line as the CLI itself would read it. The
/// program's file name must be footprints exactly or footprints.exe in any case, so `env X=1
/// footprints hook` or a wrapper script is never taken for one of ours. A shell
/// metacharacter or any word the hook command does not take makes it someone else's command,
/// so `footprints hook pre && my-guard check` is kept whole rather than deleted with ours.
pub fn is_own_command(cmd: &str) -> bool {
    if cmd.contains([';', '&', '|', '<', '>', '$', '`', '\n', '\r']) {
        return false;
    }
    let t = tokens(cmd);
    // a `#` that starts a word outside quotes starts a shell comment, so `--agent #x` leaves
    // the flag with no value. Inside quotes or inside a word (`a#b`) it is an ordinary byte
    if t.iter().any(|(_, r)| cmd[r.clone()].starts_with('#')) {
        return false;
    }
    let w: Vec<String> = t.into_iter().map(|(w, _)| w).collect();
    let [program, hook, rest @ ..] = w.as_slice() else {
        return false;
    };
    let name = program.rsplit(['/', '\\']).next().unwrap_or("");
    (name == "footprints" || name.eq_ignore_ascii_case("footprints.exe"))
        && hook == "hook"
        && hook_args_are_ours(rest)
}

/// the words after `hook`, read the way clap reads them: exactly one phase (pre or post) plus
/// at most one `--from <agent>` and at most one `--agent <name>`, in any order and in either
/// the `--flag value` or the `--flag=value` form. Any other word means someone else wrote the
/// command.
fn hook_args_are_ours(args: &[String]) -> bool {
    let (mut phase, mut from, mut agent) = (false, false, false);
    let mut i = 0;
    while i < args.len() {
        let word = args[i].as_str();
        let (flag, inline) = match word.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (word, None),
        };
        match flag {
            "pre" | "post" => {
                if phase {
                    return false;
                }
                phase = true;
            }
            "--from" | "--agent" => {
                let seen = if flag == "--from" {
                    &mut from
                } else {
                    &mut agent
                };
                if *seen {
                    return false;
                }
                *seen = true;
                let value = match inline {
                    Some(v) => v,
                    None => {
                        i += 1;
                        // clap takes a following word that starts with a hyphen as a flag
                        match args.get(i) {
                            Some(v) if !v.starts_with('-') => v.as_str(),
                            _ => return false,
                        }
                    }
                };
                let valid = if flag == "--from" {
                    <crate::hook::Dialect as clap::ValueEnum>::from_str(value, false).is_ok()
                } else {
                    !value.is_empty()
                };
                if !valid {
                    return false;
                }
            }
            _ => return false,
        }
        i += 1;
    }
    phase
}

/// what a refresh keeps from a command of ours: the program word and any `--agent` flag,
/// each exactly as written. A full path is usually there because the agent's PATH lacks the
/// binary and an agent name is a deliberate choice, so resetting either would break the hook
/// or relabel its actions.
#[derive(Debug, PartialEq)]
struct Keep {
    program: String,
    agent: Option<String>,
}

/// reads `cmd`, a command [`is_own_command`] accepts.
fn keep_of(cmd: &str) -> Keep {
    let t = tokens(cmd);
    let raw = |i: usize| &cmd[t[i].1.clone()];
    let mut agent = None;
    // the program and `hook` come first. A `--from` value is a dialect, never `--agent`
    for i in 2..t.len() {
        if t[i].0 == "--agent" && i + 1 < t.len() {
            agent = Some(format!("{} {}", raw(i), raw(i + 1)));
            break;
        }
        if t[i].0.starts_with("--agent=") {
            agent = Some(raw(i).to_string());
            break;
        }
    }
    Keep {
        program: if t.is_empty() {
            String::new()
        } else {
            raw(0).to_string()
        },
        agent,
    }
}

/// a command from the example with the kept program word in place of its own and the kept
/// `--agent` flag at the end. Everything else comes from the example, so a change to the
/// example still reaches every user.
fn rebuild(example: &str, keep: &Keep) -> String {
    let t = tokens(example);
    let rest = t.first().map_or(example, |(_, r)| &example[r.end..]);
    let mut out = format!("{}{rest}", keep.program);
    let example_has_agent = t
        .iter()
        .any(|(w, _)| w == "--agent" || w.starts_with("--agent="));
    if let Some(a) = &keep.agent
        && !example_has_agent
    {
        out.push(' ');
        out.push_str(a);
    }
    out
}

/// sets every command of ours in `v` to its rebuilt form and notes each change.
fn rewrite_commands(v: &mut Value, keep: &Keep, swaps: &mut Vec<(String, String)>) {
    match v {
        Value::Object(m) => {
            for (k, x) in m.iter_mut() {
                match x {
                    Value::String(cmd) if k == "command" && is_own_command(cmd) => {
                        let new = rebuild(cmd, keep);
                        swaps.push((cmd.clone(), new.clone()));
                        *cmd = new;
                    }
                    _ => rewrite_commands(x, keep, swaps),
                }
            }
        }
        Value::Array(a) => {
            for x in a {
                rewrite_commands(x, keep, swaps);
            }
        }
        _ => {}
    }
}

/// the example entry with each of its commands rebuilt around `keep`, as a value and as text.
fn personalise(want: &Fragment, keep: &Keep) -> Fragment {
    let mut value = want.value.clone();
    let mut swaps = Vec::new();
    rewrite_commands(&mut value, keep, &mut swaps);
    let mut text = want.text.clone();
    for (old, new) in swaps {
        let lit = |s: &str| serde_json::to_string(s).expect("a string serialises");
        text = text.replace(&lit(&old), &lit(&new));
    }
    Fragment {
        value,
        text,
        level: want.level,
    }
}

/// the first command of ours in an entry, standing alone or inside a matcher group.
fn first_own_command(agent: Agent, item: &Value) -> Option<&str> {
    fn own(v: &Value) -> Option<&str> {
        v.get("command")
            .and_then(Value::as_str)
            .filter(|c| is_own_command(c))
    }
    if agent.nested() {
        item.get("hooks")?.as_array()?.iter().find_map(own)
    } else {
        own(item)
    }
}

/// what `item`, an entry holding a command of ours, becomes when refreshed from the example.
fn refreshed(agent: Agent, want: &Fragment, item: &Value) -> Fragment {
    match first_own_command(agent, item) {
        Some(cmd) => personalise(want, &keep_of(cmd)),
        None => want.clone(),
    }
}

enum Class {
    Own,
    /// a matcher group holding our command beside someone else's: the indices of ours
    Mixed(Vec<usize>),
    Other,
}

fn classify(agent: Agent, item: &Value) -> Class {
    let own = |v: &Value| {
        v.get("command")
            .and_then(Value::as_str)
            .is_some_and(is_own_command)
    };
    if !agent.nested() {
        return if own(item) { Class::Own } else { Class::Other };
    }
    let Some(inner) = item.get("hooks").and_then(Value::as_array) else {
        return Class::Other;
    };
    let mine: Vec<usize> = inner
        .iter()
        .enumerate()
        .filter(|(_, h)| own(h))
        .map(|(i, _)| i)
        .collect();
    if mine.is_empty() {
        Class::Other
    } else if mine.len() == inner.len() {
        Class::Own
    } else {
        Class::Mixed(mine)
    }
}

fn path(parts: &[&str]) -> Vec<Seg> {
    parts.iter().map(|p| Seg::Key(p.to_string())).collect()
}

fn refuse<T>(msg: impl Into<String>) -> Result<T> {
    Err(Refused(msg.into()).into())
}

/// the events and entries of the embedded example, in the example's own order.
struct Snippet {
    hooks: Fragment,
    events: Vec<(String, Fragment, Fragment)>,
}

fn snippet(agent: Agent) -> Snippet {
    let text = agent.snippet();
    let root = scan(text, 0).expect("the embedded example scans");
    let hooks = member(&root, "hooks").expect("the example has hooks");
    let Node::Object { members, .. } = hooks else {
        unreachable!("the example's hooks is an object")
    };
    let events = members
        .iter()
        .map(|m| {
            let Node::Array { items, .. } = &m.value else {
                unreachable!("every event in the example is an array")
            };
            (
                m.key.clone(),
                fragment(text, &m.value),
                fragment(text, &items[0]),
            )
        })
        .collect();
    Snippet {
        hooks: fragment(text, hooks),
        events,
    }
}

/// the program word and agent name of the first command of ours in the file, in the order the
/// file is written (`order`, the `hooks` keys). A new entry takes them, so a full path the
/// agent needs reaches every hook rather than only the ones that were there before.
fn first_keep(
    agent: Agent,
    hooks: &serde_json::Map<String, Value>,
    order: &[String],
) -> Option<Keep> {
    // the order is empty when the scan failed, so any key it misses still counts after it
    let written = order.iter().filter_map(|k| hooks.get(k));
    let rest = hooks
        .iter()
        .filter(|(k, _)| !order.contains(k))
        .map(|(_, v)| v);
    written.chain(rest).find_map(|v| {
        v.as_array()?
            .iter()
            .find_map(|item| first_own_command(agent, item))
            .map(keep_of)
    })
}

fn plan_install(agent: Agent, root: &Value, order: &[String]) -> Result<Vec<Op>> {
    let sn = snippet(agent);
    let mut ops = Vec::new();
    let mut root_adds = Vec::new();
    if agent == Agent::Cursor {
        match root.get("version") {
            None => root_adds.push((
                "version".to_string(),
                Fragment {
                    value: Value::from(1),
                    text: "1".into(),
                    level: 0,
                },
            )),
            Some(v) if v == &Value::from(1) => {}
            Some(v) => {
                return refuse(format!(
                    "the file's \"version\" is {} but footprints only knows Cursor's hooks \
                     version 1, so nothing was written",
                    sanitise(&v.to_string())
                ));
            }
        }
    }
    match root.get("hooks") {
        None => root_adds.push(("hooks".to_string(), sn.hooks.clone())),
        Some(Value::Object(hooks)) => {
            let keep = first_keep(agent, hooks, order);
            let mut adds = Vec::new();
            for (event, arr, want) in &sn.events {
                match hooks.get(event) {
                    None => adds.push((
                        event.clone(),
                        keep.as_ref()
                            .map_or_else(|| arr.clone(), |k| personalise(arr, k)),
                    )),
                    Some(Value::Array(items)) => plan_event(
                        agent,
                        items,
                        want,
                        keep.as_ref(),
                        path(&["hooks", event]),
                        &mut ops,
                    ),
                    Some(_) => {
                        return refuse(format!(
                            "\"hooks\".\"{event}\" in the file is not a list, so nothing was \
                             written"
                        ));
                    }
                }
            }
            if !adds.is_empty() {
                ops.push(Op::AddMembers {
                    obj: path(&["hooks"]),
                    members: adds,
                });
            }
        }
        Some(_) => return refuse("\"hooks\" in the file is not an object, so nothing was written"),
    }
    if !root_adds.is_empty() {
        ops.push(Op::AddMembers {
            obj: Vec::new(),
            members: root_adds,
        });
    }
    Ok(ops)
}

/// one event. An entry of ours that already matches the example (apart from its program word
/// and agent name) stays as it is. A stale one is refreshed where it is, keeping those two.
/// A second copy of ours goes and a mixed group keeps the other command and loses ours. A new
/// entry takes `keep`, the program word and agent name already used in the file.
fn plan_event(
    agent: Agent,
    items: &[Value],
    want: &Fragment,
    keep: Option<&Keep>,
    at: Vec<Seg>,
    ops: &mut Vec<Op>,
) {
    let classes: Vec<Class> = items.iter().map(|i| classify(agent, i)).collect();
    let fresh: Vec<Option<Fragment>> = items
        .iter()
        .zip(&classes)
        .map(|(item, c)| matches!(c, Class::Own).then(|| refreshed(agent, want, item)))
        .collect();
    let current = |i: usize| fresh[i].as_ref().is_some_and(|f| f.value == items[i]);
    let target = (0..items.len())
        .find(|&i| current(i))
        .or_else(|| classes.iter().position(|c| matches!(c, Class::Own)));
    let mut remove = Vec::new();
    for (i, c) in classes.iter().enumerate() {
        match c {
            Class::Own if Some(i) != target => remove.push(i),
            Class::Mixed(mine) => {
                let mut inner = at.clone();
                inner.push(Seg::Index(i));
                inner.push(Seg::Key("hooks".into()));
                ops.push(Op::RemoveItems {
                    arr: inner,
                    indices: mine.clone(),
                });
            }
            _ => {}
        }
    }
    match target {
        Some(t) if !current(t) => ops.push(Op::ReplaceItem {
            arr: at.clone(),
            index: t,
            with: fresh[t].clone().expect("the target is an entry of ours"),
        }),
        Some(_) => {}
        None => {
            // no entry of ours stands alone. One inside a mixed group here says which program
            // word and agent name to keep, otherwise the first command of ours in the file
            let with = items
                .iter()
                .zip(&classes)
                .find(|(_, c)| matches!(c, Class::Mixed(_)))
                .map(|(item, _)| refreshed(agent, want, item))
                .or_else(|| keep.map(|k| personalise(want, k)))
                .unwrap_or_else(|| want.clone());
            ops.push(Op::AppendItem {
                arr: at.clone(),
                with,
            });
        }
    }
    if !remove.is_empty() {
        ops.push(Op::RemoveItems {
            arr: at,
            indices: remove,
        });
    }
}

fn plan_uninstall(agent: Agent, root: &Value) -> Result<Vec<Op>> {
    let sn = snippet(agent);
    let hooks = match root.get("hooks") {
        None => return Ok(Vec::new()),
        Some(Value::Object(h)) => h,
        Some(_) => return refuse("\"hooks\" in the file is not an object, so nothing was written"),
    };
    let mut ops = Vec::new();
    let mut emptied = Vec::new();
    for (event, v) in hooks {
        let Value::Array(items) = v else {
            if sn.events.iter().any(|(e, _, _)| e == event) {
                return refuse(format!(
                    "\"hooks\".\"{event}\" in the file is not a list, so nothing was written"
                ));
            }
            continue;
        };
        let at = path(&["hooks", event]);
        let mut remove = Vec::new();
        let mut inner_ops = Vec::new();
        for (i, item) in items.iter().enumerate() {
            match classify(agent, item) {
                Class::Own => remove.push(i),
                Class::Mixed(mine) => {
                    let mut inner = at.clone();
                    inner.push(Seg::Index(i));
                    inner.push(Seg::Key("hooks".into()));
                    inner_ops.push(Op::RemoveItems {
                        arr: inner,
                        indices: mine,
                    });
                }
                Class::Other => {}
            }
        }
        if !items.is_empty() && remove.len() == items.len() {
            emptied.push(event.clone());
            continue;
        }
        ops.extend(inner_ops);
        if !remove.is_empty() {
            ops.push(Op::RemoveItems {
                arr: at,
                indices: remove,
            });
        }
    }
    if !emptied.is_empty() {
        if emptied.len() == hooks.len() {
            ops.push(Op::RemoveMembers {
                obj: Vec::new(),
                keys: vec!["hooks".into()],
            });
        } else {
            ops.push(Op::RemoveMembers {
                obj: path(&["hooks"]),
                keys: emptied,
            });
        }
    }
    Ok(ops)
}

// ---------------------------------------------------------------------------------------------
// applying the plan to a value

fn value_at<'a>(mut v: &'a mut Value, at: &[Seg]) -> &'a mut Value {
    for s in at {
        v = match s {
            Seg::Key(k) => v.get_mut(k.as_str()),
            Seg::Index(i) => v.get_mut(*i),
        }
        .expect("the plan only names paths that exist");
    }
    v
}

fn apply_value(root: &Value, ops: &[Op]) -> Value {
    let mut v = root.clone();
    for op in ops {
        match op {
            Op::AddMembers { obj, members } => {
                let o = value_at(&mut v, obj).as_object_mut().expect("an object");
                for (k, f) in members {
                    o.insert(k.clone(), f.value.clone());
                }
            }
            Op::RemoveMembers { obj, keys } => {
                let o = value_at(&mut v, obj).as_object_mut().expect("an object");
                for k in keys {
                    o.remove(k);
                }
            }
            Op::ReplaceItem { arr, index, with } => {
                value_at(&mut v, arr)[*index] = with.value.clone();
            }
            Op::RemoveItems { arr, indices } => {
                let a = value_at(&mut v, arr).as_array_mut().expect("an array");
                let mut i = 0;
                a.retain(|_| {
                    let keep = !indices.contains(&i);
                    i += 1;
                    keep
                });
            }
            Op::AppendItem { arr, with } => {
                value_at(&mut v, arr)
                    .as_array_mut()
                    .expect("an array")
                    .push(with.value.clone());
            }
        }
    }
    v
}

// ---------------------------------------------------------------------------------------------
// applying the plan to text

#[derive(Debug)]
struct Edit {
    start: usize,
    end: usize,
    with: String,
}

struct Layout<'a> {
    text: &'a str,
    nl: &'static str,
    unit: String,
    flat: bool,
}

impl<'a> Layout<'a> {
    fn of(text: &'a str) -> Self {
        let nl = if text.contains("\r\n") { "\r\n" } else { "\n" };
        // the first indented line gives the unit: a tab or that line's run of spaces
        let unit = text
            .split('\n')
            .skip(1)
            .find_map(|l| {
                let n = l.bytes().take_while(|b| *b == b' ' || *b == b'\t').count();
                (n > 0 && l.len() > n).then(|| {
                    if l.starts_with('\t') {
                        "\t".to_string()
                    } else {
                        " ".repeat(n)
                    }
                })
            })
            .unwrap_or_else(|| "  ".to_string());
        Layout {
            text,
            nl,
            unit,
            flat: !text.contains('\n'),
        }
    }

    /// the example's text moved to an indentation of `indent`, in this file's unit and line
    /// ending. A file on one line gets the value on one line too.
    fn render(&self, f: &Fragment, indent: &str) -> String {
        if self.flat {
            return minify(&f.text);
        }
        let mut out = String::new();
        for (n, line) in f.text.split('\n').enumerate() {
            if n == 0 {
                out.push_str(line);
                continue;
            }
            let spaces = line.bytes().take_while(|b| *b == b' ').count();
            let level = (spaces / EXAMPLE_UNIT).saturating_sub(f.level);
            out.push_str(self.nl);
            out.push_str(indent);
            out.push_str(&self.unit.repeat(level));
            out.push_str(&line[spaces..]);
        }
        out
    }

    fn child_indent(&self, container: &Node) -> String {
        format!("{}{}", line_indent(self.text, container.start()), self.unit)
    }
}

/// the example's text with the white space outside strings removed, so a file kept on one
/// line stays on one line with the example's key order.
fn minify(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let (mut in_str, mut escaped) = (false, false);
    for c in text.chars() {
        if in_str {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                escaped = true;
            } else if c == '"' {
                in_str = false;
            }
        } else if c == '"' {
            in_str = true;
            out.push(c);
        } else if !c.is_ascii_whitespace() {
            out.push(c);
        }
    }
    out
}

/// the start of each child: a key for an object member, the value for an array item.
fn child_spans(node: &Node) -> Vec<(usize, usize)> {
    match node {
        Node::Object { members, .. } => members
            .iter()
            .map(|m| (m.key_start, m.value.end()))
            .collect(),
        Node::Array { items, .. } => items.iter().map(|i| (i.start(), i.end())).collect(),
        Node::Scalar { .. } => Vec::new(),
    }
}

fn node_at<'n>(mut node: &'n Node, at: &[Seg]) -> Result<&'n Node> {
    for s in at {
        node = match (s, node) {
            (Seg::Key(k), _) => member(node, k),
            (Seg::Index(i), Node::Array { items, .. }) => items.get(*i),
            _ => None,
        }
        .context("the text does not match the parsed file")?;
    }
    Ok(node)
}

/// edits that insert `parts` (already rendered, keys included) after the last child of
/// `node`, copying the separator the file already uses.
fn insert_children(l: &Layout, node: &Node, parts: Vec<String>) -> Edit {
    let spans = child_spans(node);
    let (open, close) = (node.start() + 1, node.end() - 1);
    if spans.is_empty() {
        let indent = l.child_indent(node);
        let outer = line_indent(l.text, node.start());
        let mut with = String::new();
        for (n, p) in parts.iter().enumerate() {
            if n > 0 {
                with.push(',');
            }
            if !l.flat {
                with.push_str(l.nl);
                with.push_str(&indent);
            }
            with.push_str(p);
        }
        if !l.flat {
            with.push_str(l.nl);
            with.push_str(outer);
        }
        return Edit {
            start: open,
            end: close,
            with,
        };
    }
    let sep = if spans.len() >= 2 {
        l.text[spans[spans.len() - 2].1..spans[spans.len() - 1].0].to_string()
    } else {
        format!(",{}", &l.text[open..spans[0].0])
    };
    let last = spans[spans.len() - 1].1;
    Edit {
        start: last,
        end: last,
        with: parts.iter().map(|p| format!("{sep}{p}")).collect(),
    }
}

/// edits that remove the children at `gone`, each with the comma and space before it (or
/// after it, for children before the first one kept).
fn remove_children(node: &Node, gone: &[usize]) -> Vec<Edit> {
    let spans = child_spans(node);
    let Some(first_kept) = (0..spans.len()).find(|i| !gone.contains(i)) else {
        return vec![Edit {
            start: node.start() + 1,
            end: node.end() - 1,
            with: String::new(),
        }];
    };
    let mut edits = Vec::new();
    if first_kept > 0 {
        edits.push(Edit {
            start: spans[0].0,
            end: spans[first_kept].0,
            with: String::new(),
        });
    }
    for &i in gone.iter().filter(|i| **i > first_kept) {
        edits.push(Edit {
            start: spans[i - 1].1,
            end: spans[i].1,
            with: String::new(),
        });
    }
    edits
}

fn edits_for(l: &Layout, root: &Node, ops: &[Op]) -> Result<Vec<Edit>> {
    let mut edits = Vec::new();
    for op in ops {
        match op {
            Op::AddMembers { obj, members } => {
                let node = node_at(root, obj)?;
                let colon = match node {
                    Node::Object { members: m, .. } if !m.is_empty() => {
                        colon_text(l.text, &m[m.len() - 1])
                    }
                    _ if l.flat => ":".to_string(),
                    _ => ": ".to_string(),
                };
                let indent = l.child_indent(node);
                let parts = members
                    .iter()
                    .map(|(k, f)| {
                        format!(
                            "{}{colon}{}",
                            serde_json::to_string(k).expect("a key serialises"),
                            l.render(f, &indent)
                        )
                    })
                    .collect();
                edits.push(insert_children(l, node, parts));
            }
            Op::RemoveMembers { obj, keys } => {
                let node = node_at(root, obj)?;
                let Node::Object { members, .. } = node else {
                    anyhow::bail!("not an object");
                };
                let gone: Vec<usize> = keys
                    .iter()
                    .filter_map(|k| members.iter().rposition(|m| &m.key == k))
                    .collect();
                edits.extend(remove_children(node, &gone));
            }
            Op::ReplaceItem { arr, index, with } => {
                let node = node_at(root, arr)?;
                let item = node_at(node, &[Seg::Index(*index)])?;
                let indent = line_indent(l.text, item.start()).to_string();
                edits.push(Edit {
                    start: item.start(),
                    end: item.end(),
                    with: l.render(with, &indent),
                });
            }
            Op::RemoveItems { arr, indices } => {
                edits.extend(remove_children(node_at(root, arr)?, indices));
            }
            Op::AppendItem { arr, with } => {
                let node = node_at(root, arr)?;
                let indent = match node {
                    Node::Array { items, .. } if !items.is_empty() => {
                        line_indent(l.text, items[items.len() - 1].start()).to_string()
                    }
                    _ => l.child_indent(node),
                };
                edits.push(insert_children(l, node, vec![l.render(with, &indent)]));
            }
        }
    }
    Ok(edits)
}

/// the colon and white space between a member's key and its value, copied for new members.
fn colon_text(text: &str, m: &Member) -> String {
    // the key's closing quote is the last quote before the colon that precedes the value
    let between = &text[m.key_start..m.value.start()];
    let colon = between.rfind(':').expect("a member has a colon");
    let key_end = between[..colon]
        .rfind('"')
        .expect("a key ends with a quote")
        + 1;
    between[key_end..].to_string()
}

/// applies edits from the end backwards. Edits that overlap are refused, since two changes to
/// the same bytes cannot both be right.
fn splice(text: &str, mut edits: Vec<Edit>) -> Result<String> {
    edits.sort_by_key(|e| (e.start, e.end));
    for w in edits.windows(2) {
        if w[1].start < w[0].end {
            return refuse(
                "two planned changes overlap in the file, so nothing was written. Run with \
                 --print and merge the hooks by hand",
            );
        }
    }
    let mut out = text.to_string();
    for e in edits.iter().rev() {
        out.replace_range(e.start..e.end, &e.with);
    }
    Ok(out)
}

const BOM: &str = "\u{feff}";

/// the new text of the file. `None` when nothing needs to change.
fn merged_text(agent: Agent, text: &str, uninstall: bool) -> Result<Option<String>> {
    let body_at = if text.starts_with(BOM) { BOM.len() } else { 0 };
    let body = &text[body_at..];
    if body
        .trim_matches(|c: char| c.is_ascii() && is_ws(c as u8))
        .is_empty()
    {
        // a missing or blank file gets the example as it stands, byte order mark kept
        return Ok((!uninstall).then(|| format!("{}{}", &text[..body_at], agent.snippet())));
    }
    let root: Value = serde_json::from_str(body).map_err(|e| {
        Refused(format!(
            "the file is not valid JSON (line {}, column {}: {}), so nothing was written. \
             Comments and trailing commas are not supported. Run with --print and merge the \
             hooks by hand",
            e.line(),
            e.column(),
            sanitise(&e.to_string())
        ))
    })?;
    if !root.is_object() {
        return refuse("the file's top level is not an object, so nothing was written");
    }
    let tree = scan(text, body_at);
    let ops = if uninstall {
        plan_uninstall(agent, &root)?
    } else {
        let order = tree.as_ref().map(event_order).unwrap_or_default();
        plan_install(agent, &root, &order)?
    };
    if ops.is_empty() {
        return Ok(None);
    }
    let merged = apply_value(&root, &ops);
    let out = splice_checked(text, body_at, tree, &ops, &merged)?;
    Ok(Some(out))
}

/// the keys of the file's `hooks` object in the order they are written. A repeated key counts
/// where it last appears, since that is the one that holds.
fn event_order(tree: &Node) -> Vec<String> {
    let Some(Node::Object { members, .. }) = member(tree, "hooks") else {
        return Vec::new();
    };
    let mut keys: Vec<String> = Vec::new();
    for m in members {
        keys.retain(|k| k != &m.key);
        keys.push(m.key.clone());
    }
    keys
}

fn splice_checked(
    text: &str,
    body_at: usize,
    tree: Result<Node, String>,
    ops: &[Op],
    merged: &Value,
) -> Result<String> {
    let tree = tree.map_err(|e| {
        Refused(format!(
            "the file could not be scanned ({e}), so nothing was written. Run with --print and \
             merge the hooks by hand"
        ))
    })?;
    let edits = edits_for(&Layout::of(text), &tree, ops)?;
    let out = splice(text, edits)?;
    check_splice(&out[body_at..], merged)?;
    Ok(out)
}

/// the last guard on the text route: whatever the splice produced must mean exactly what the
/// merge meant. Otherwise the file is left alone.
fn check_splice(out: &str, merged: &Value) -> Result<()> {
    match serde_json::from_str::<Value>(out) {
        Ok(v) if &v == merged => Ok(()),
        _ => refuse(
            "the change could not be made while keeping the file's layout, so nothing was \
             written. Run with --print and merge the hooks by hand",
        ),
    }
}

/// true when the file at `p` already holds a footprints hook. Any problem reading it counts
/// as no.
fn holds_hooks(agent: Agent, p: &Path) -> bool {
    let Ok(text) = fs::read_to_string(p) else {
        return false;
    };
    let Ok(root) = serde_json::from_str::<Value>(text.trim_start_matches(BOM)) else {
        return false;
    };
    plan_uninstall(agent, &root).is_ok_and(|ops| !ops.is_empty())
}

/// the commands of ours in the file's hooks, events `install` does not manage included.
fn own_commands(agent: Agent, root: &Value) -> Vec<&str> {
    let Some(hooks) = root.get("hooks").and_then(Value::as_object) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for item in hooks.values().filter_map(Value::as_array).flatten() {
        let commands = if agent.nested() {
            item.get("hooks")
                .and_then(Value::as_array)
                .map_or(&[][..], Vec::as_slice)
        } else {
            std::slice::from_ref(item)
        };
        out.extend(
            commands
                .iter()
                .filter_map(|h| h.get("command").and_then(Value::as_str))
                .filter(|c| is_own_command(c)),
        );
    }
    out
}

/// the file a command of ours starts, as a shell finds it: the first word with its quotes and
/// escapes taken out and a leading `~/` outside quotes read as the home folder. `None` when
/// that is not an absolute path here, such as a bare `footprints` found through PATH, a
/// relative path or a Windows path read on macOS.
fn program_path(cmd: &str) -> Option<PathBuf> {
    let (word, at) = tokens(cmd).into_iter().next()?;
    let p = if cmd[at].starts_with("~/") {
        word["~/".len()..]
            .split('/')
            .fold(crate::platform::home_dir()?, |p, part| p.join(part))
    } else {
        PathBuf::from(word)
    };
    p.is_absolute().then_some(p)
}

/// one warning for each absolute program path in the hooks of ours in `text` with nothing
/// there. Keeping the path as written means a stale one survives every reinstall, so the
/// warning says how to fix it. It changes neither the file nor the exit status.
fn warn_missing_programs(
    err: &mut impl Write,
    agent: Agent,
    shown: &str,
    text: &str,
) -> io::Result<()> {
    let Ok(root) = serde_json::from_str::<Value>(text.trim_start_matches(BOM)) else {
        return Ok(());
    };
    let mut seen = Vec::new();
    for p in own_commands(agent, &root)
        .into_iter()
        .filter_map(program_path)
    {
        let key = crate::platform::path_key(&p);
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        let missing = matches!(
            fs::metadata(&p),
            Err(e) if matches!(e.kind(), io::ErrorKind::NotFound | io::ErrorKind::NotADirectory)
        );
        if missing {
            writeln!(
                err,
                "footprints: warning: {} does not exist, so the footprints hooks in {shown} that \
                 run it cannot start. Edit the path in that file or run this command again with \
                 --uninstall, then once more without it",
                sanitise(&p.to_string_lossy())
            )?;
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// reading and writing

struct Current {
    /// the file to change, with symlinks resolved
    real: PathBuf,
    /// the bytes read. `None` when the file does not exist yet
    bytes: Option<Vec<u8>>,
    perms: Option<fs::Permissions>,
}

/// settings files are a few KiB. Anything this large is not one and would cost far more
/// memory to scan, diff and check than it is worth.
const MAX_FILE: u64 = 4 * 1024 * 1024;

fn read_current(p: &Path) -> Result<Current> {
    let shown = sanitise(&p.to_string_lossy()).into_owned();
    let real = match fs::symlink_metadata(p) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            return Ok(Current {
                real: p.to_path_buf(),
                bytes: None,
                perms: None,
            });
        }
        Err(e) => return Err(e).with_context(|| format!("reading {shown}")),
        Ok(md) if md.file_type().is_symlink() => match crate::platform::canonical(p) {
            Ok(r) => r,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return refuse(format!(
                    "{shown} is a link to a file that does not exist, so nothing was written"
                ));
            }
            Err(e) => {
                return refuse(format!(
                    "{shown} is a link that cannot be followed ({}), so nothing was written",
                    sanitise(&e.to_string())
                ));
            }
        },
        Ok(_) => p.to_path_buf(),
    };
    let md = fs::metadata(&real).with_context(|| format!("reading {shown}"))?;
    if !md.is_file() {
        return refuse(format!(
            "{shown} is not a regular file, so nothing was written"
        ));
    }
    if md.len() > MAX_FILE {
        return refuse(format!(
            "{shown} is larger than 4 MiB, which no agent settings file should be, so nothing \
             was written. Run with --print and merge the hooks by hand"
        ));
    }
    let writable =
        !md.permissions().readonly() && fs::OpenOptions::new().write(true).open(&real).is_ok();
    if !writable {
        return refuse(format!("{shown} is read-only, so nothing was written"));
    }
    let bytes = fs::read(&real).with_context(|| format!("reading {shown}"))?;
    Ok(Current {
        real,
        bytes: Some(bytes),
        perms: Some(md.permissions()),
    })
}

/// removes the temporary file and a fresh backup unless the write got all the way through.
struct Cleanup {
    paths: Vec<PathBuf>,
    armed: bool,
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if self.armed {
            for p in &self.paths {
                let _ = fs::remove_file(p);
            }
        }
    }
}

fn create_new(p: &Path) -> io::Result<fs::File> {
    let mut o = fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.custom_flags(libc::O_NOFOLLOW).mode(0o600);
    }
    o.open(p)
}

/// a new file beside `real` named `<name><suffix>`, then `-2`, `-3` and so on when taken.
fn create_beside(real: &Path, prefix: &str, suffix: &str) -> Result<(PathBuf, fs::File)> {
    let dir = real.parent().unwrap_or(Path::new("."));
    let name = real
        .file_name()
        .context("the settings path has no file name")?
        .to_string_lossy();
    for n in 1..1000 {
        let extra = if n == 1 {
            String::new()
        } else {
            format!("-{n}")
        };
        let p = dir.join(format!("{prefix}{name}{suffix}{extra}"));
        match create_new(&p) {
            Ok(f) => return Ok((p, f)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(cannot_create(&p, e)),
        }
    }
    anyhow::bail!("no free name beside {}", sanitise(&real.to_string_lossy()))
}

/// a folder footprints may not write in is a refusal like a read-only file, since nothing
/// was changed. Any other failure is reported as the error it is.
fn cannot_create(p: &Path, e: io::Error) -> anyhow::Error {
    let shown = sanitise(&p.to_string_lossy()).into_owned();
    let why = match e.kind() {
        io::ErrorKind::PermissionDenied => "its folder is not writable",
        io::ErrorKind::ReadOnlyFilesystem => "its folder is on a read-only file system",
        _ => return anyhow::Error::new(e).context(format!("creating {shown}")),
    };
    Refused(format!(
        "{shown} cannot be created because {why}, so nothing was written"
    ))
    .into()
}

fn still_holds(real: &Path, original: Option<&[u8]>) -> Result<()> {
    let now = match fs::read(real) {
        Ok(b) => Some(b),
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e).context("reading the settings file again"),
    };
    if now.as_deref() != original {
        return refuse(format!(
            "{} changed since it was read, so nothing was written. Run the command again",
            sanitise(&real.to_string_lossy())
        ));
    }
    Ok(())
}

#[cfg(test)]
thread_local! {
    /// makes the last step of [`write_file`] fail, so a test can see what a failed write
    /// leaves behind.
    static FAIL_REPLACE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// the mode for a settings folder and for a settings file that install creates. These are the
/// user's own files, not footprints' data, so they get what the shell that started footprints
/// would give them: `0o777` and `0o666` less the umask it was started with. With no saved
/// umask, which only a caller other than the command line has, both stay private.
#[cfg(unix)]
fn new_modes() -> (u32, u32) {
    match crate::store::inherited_umask() {
        Some(mask) => (0o777 & !mask, 0o666 & !mask),
        None => (0o700, 0o600),
    }
}

/// creates `dir` and every missing folder above it. Each folder made here is created private
/// and then given `mode` through its own handle, never through a path that could have been
/// swapped for a link. A folder that already exists keeps the mode it has.
#[cfg(unix)]
fn create_folders(dir: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
    let mut missing = Vec::new();
    let mut cur = Some(dir);
    while let Some(d) = cur {
        if d.as_os_str().is_empty() || fs::symlink_metadata(d).is_ok() {
            break;
        }
        missing.push(d);
        cur = d.parent();
    }
    for d in missing.into_iter().rev() {
        match fs::DirBuilder::new().mode(0o700).create(d) {
            Ok(()) => fs::OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
                .open(d)?
                .set_permissions(fs::Permissions::from_mode(mode))?,
            // made by someone else meanwhile, so its mode is theirs to choose
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists && d.is_dir() => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(not(unix))]
fn create_folders(dir: &Path, _mode: u32) -> io::Result<()> {
    fs::create_dir_all(dir)
}

/// writes `new` over `cur.real` through a temporary file beside it, after a backup of the
/// original. Returns the backup's path.
fn write_file(cur: &Current, new: &[u8]) -> Result<Option<PathBuf>> {
    let real = &cur.real;
    #[cfg(unix)]
    let (folder_mode, file_mode) = new_modes();
    #[cfg(not(unix))]
    let folder_mode = 0;
    if cur.bytes.is_none()
        && let Some(dir) = real.parent().filter(|d| !d.as_os_str().is_empty())
    {
        create_folders(dir, folder_mode).map_err(|e| cannot_create(dir, e))?;
    }
    still_holds(real, cur.bytes.as_deref())?;
    let mut cleanup = Cleanup {
        paths: Vec::new(),
        armed: true,
    };
    let backup = match (&cur.bytes, &cur.perms) {
        (Some(bytes), Some(perms)) => {
            let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
            let (p, mut f) = create_beside(real, "", &format!(".footprints-backup-{stamp}"))?;
            cleanup.paths.push(p.clone());
            f.write_all(bytes)?;
            f.set_permissions(perms.clone())?;
            f.sync_all()?;
            Some(p)
        }
        _ => None,
    };
    let (tmp, mut f) = create_beside(
        real,
        ".",
        &format!(".footprints-tmp-{}", std::process::id()),
    )?;
    cleanup.paths.push(tmp.clone());
    f.write_all(new)?;
    f.sync_all()?;
    // a new file follows the umask on Unix. Windows has no mode bits, so it keeps the folder's
    // defaults
    #[cfg(unix)]
    let fresh = Some(<fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(file_mode));
    #[cfg(not(unix))]
    let fresh: Option<fs::Permissions> = None;
    if let Some(p) = cur.perms.clone().or(fresh) {
        f.set_permissions(p)?;
    }
    drop(f);
    let mut back = Vec::new();
    fs::File::open(&tmp)?.read_to_end(&mut back)?;
    if back != new {
        anyhow::bail!("the temporary file did not read back as written");
    }
    still_holds(real, cur.bytes.as_deref())?;
    #[cfg(test)]
    if FAIL_REPLACE.with(|f| f.get()) {
        anyhow::bail!("replace failed on purpose in a test");
    }
    crate::platform::replace(&tmp, real)
        .with_context(|| format!("replacing {}", sanitise(&real.to_string_lossy())))?;
    // the temporary file is gone and the backup is the one thing to keep
    cleanup.armed = false;
    Ok(backup)
}

// ---------------------------------------------------------------------------------------------
// the command

/// reads one answer. Only y or yes (any case, white space trimmed) agrees; anything else,
/// an empty line and end of input decline.
pub fn confirm(mut input: impl BufRead) -> bool {
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) | Err(_) => false,
        Ok(_) => {
            let a = line.trim();
            a.eq_ignore_ascii_case("y") || a.eq_ignore_ascii_case("yes")
        }
    }
}

/// the diff shown before the prompt: control characters escaped, a CRLF shown as a plain line
/// break and the byte order mark left out.
fn show_diff(path: &str, old: &str, new: &str) -> String {
    let clean = |s: &str| s.trim_start_matches(BOM).replace("\r\n", "\n");
    let (old, new) = (clean(old), clean(new));
    let d = similar::TextDiff::from_lines(&old, &new)
        .unified_diff()
        .header(path, path)
        .to_string();
    sanitise_lines(&d).into_owned()
}

/// runs `footprints install <agent>` without `--print`.
pub fn run(agent: Agent, o: &Options) -> Result<()> {
    let cwd = std::env::current_dir().context("finding the current folder")?;
    let (file, other, warnings) = match &o.scope {
        Scope::File(p) => (p.clone(), None, Vec::new()),
        Scope::Project => {
            let other = agent.user_file().ok().map(|(p, _)| p);
            (agent.project_file(&cwd), other, Vec::new())
        }
        Scope::User => {
            let (p, w) = agent.user_file()?;
            (p, Some(agent.project_file(&cwd)), w)
        }
    };
    let shown = sanitise(&file.to_string_lossy()).into_owned();
    let mut err = io::stderr().lock();
    for w in &warnings {
        writeln!(err, "footprints: warning: {w}")?;
    }
    writeln!(err, "footprints: using {shown}")?;
    let cur = read_current(&file)?;
    if o.uninstall && cur.bytes.is_none() {
        println!("{shown} does not exist, so there are no hooks to remove.");
        return Ok(());
    }
    let old = match &cur.bytes {
        Some(b) => String::from_utf8(b.clone())
            .map_err(|_| Refused(format!("{shown} is not UTF-8 text, so nothing was written")))?,
        None => String::new(),
    };
    let Some(new) = merged_text(agent, &old, o.uninstall)? else {
        if o.uninstall {
            println!("{shown} holds no footprints hooks. Nothing to remove.");
        } else {
            println!("{shown} already holds the footprints hooks. Nothing to change.");
            warn_missing_programs(&mut err, agent, &shown, &old)?;
        }
        return Ok(());
    };
    if let Some(other) = other.filter(|p| !crate::platform::same_key(p, &file))
        && holds_hooks(agent, &other)
    {
        let other = sanitise(&other.to_string_lossy()).into_owned();
        if o.uninstall {
            writeln!(
                err,
                "footprints: warning: {other} also holds the footprints hooks and is not changed"
            )?;
        } else {
            writeln!(
                err,
                "footprints: warning: {other} already holds the footprints hooks, so {} may \
                 run them twice",
                agent.label()
            )?;
        }
    }
    let diff = show_diff(&shown, &old, &new);
    if o.yes {
        print!("{diff}");
        io::stdout().flush()?;
    } else {
        // the diff goes beside the prompt, so a redirected standard output can never leave a
        // question on screen without the change it asks about
        write!(err, "{diff}")?;
    }
    if !o.uninstall {
        warn_missing_programs(&mut err, agent, &shown, &new)?;
    }
    if !o.yes {
        err.flush()?;
        if !io::stdin().is_terminal() {
            return refuse(
                "standard input is not a terminal, so nothing was written. Run again with --yes \
                 to write this change",
            );
        }
        write!(err, "Write this change to {shown}? [y/N] ")?;
        err.flush()?;
        if !confirm(io::stdin().lock()) {
            println!("Nothing was written.");
            return Ok(());
        }
    }
    let backup = write_file(&cur, new.as_bytes())?;
    match backup {
        Some(b) => println!(
            "Wrote {shown}. The original is kept in {}.",
            sanitise(&b.to_string_lossy())
        ),
        None => println!("Wrote {shown}."),
    }
    if agent == Agent::Codex && !o.uninstall {
        println!(
            "Codex runs new hooks only after review: open /hooks in Codex to review and trust them."
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn confirm_takes_only_y_or_yes() {
        for (input, want) in [
            ("y\n", true),
            ("yes\n", true),
            (" Y \n", true),
            ("YES\r\n", true),
            ("n\n", false),
            ("\n", false),
            ("", false),
            ("yess\n", false),
        ] {
            assert_eq!(confirm(input.as_bytes()), want, "{input:?}");
        }
    }

    fn agrees(s: &str) {
        let serde = serde_json::from_str::<Value>(s).is_ok();
        let ours = scan(s, 0).is_ok();
        assert_eq!(ours, serde, "scanner and serde_json disagree on {s:?}");
    }

    #[test]
    fn scanner_agrees_with_serde_json() {
        for s in [
            "{}",
            "[]",
            " { \"a\" : [1, -2.5e3, true, false, null, \"x\\\"y\\u00e9\"] } ",
            "{\"a\":{\"b\":{}}}",
            "\"\\ud83d\\ude00\"",
            "{",
            "{\"a\":1,}",
            "[1,]",
            "{\"a\" 1}",
            "[01]",
            "[1.]",
            "[tru]",
            "[\"a\nb\"]",
            "[\"\\x\"]",
            "{\"a\":1} x",
            "// c\n{}",
            "{'a':1}",
            "[1 2]",
            "{\"a\":1 \"b\":2}",
            "\"unterminated",
            "[\"\\",
            "",
            "{\"a\":[1]}}",
        ] {
            agrees(s);
        }
        for n in [126, 127, 128, 129] {
            agrees(&format!("{}{}", "[".repeat(n), "]".repeat(n)));
            agrees(&format!("{}1{}", "{\"a\":".repeat(n), "}".repeat(n)));
        }
        assert!(scan(&format!("{}{}", "[".repeat(127), "]".repeat(127)), 0).is_ok());
        assert!(scan(&format!("{}{}", "[".repeat(128), "]".repeat(128)), 0).is_err());
    }

    #[test]
    fn splice_check_refuses_a_mismatch() {
        let merged: Value = serde_json::json!({ "a": 1 });
        assert!(check_splice("{\"a\": 1}", &merged).is_ok());
        let e = check_splice("{\"a\": 2}", &merged).unwrap_err();
        assert!(e.is::<Refused>(), "{e}");
        assert!(check_splice("{\"a\": 1,}", &merged).is_err());
    }

    #[test]
    fn overlapping_edits_are_refused() {
        let edits = vec![
            Edit {
                start: 1,
                end: 4,
                with: String::new(),
            },
            Edit {
                start: 3,
                end: 5,
                with: String::new(),
            },
        ];
        let e = splice("0123456", edits).unwrap_err();
        assert!(e.is::<Refused>(), "{e}");
        let ok = vec![
            Edit {
                start: 4,
                end: 5,
                with: "x".into(),
            },
            Edit {
                start: 1,
                end: 4,
                with: String::new(),
            },
        ];
        assert_eq!(splice("0123456", ok).unwrap(), "0x56");
    }

    #[test]
    fn a_file_changed_since_it_was_read_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        fs::write(&p, "{}\n").unwrap();
        let cur = read_current(&p).unwrap();
        fs::write(&p, "{\"changed\": true}\n").unwrap();
        let e = write_file(&cur, b"{\"new\": 1}\n").unwrap_err();
        assert!(e.is::<Refused>(), "{e}");
        assert_eq!(fs::read(&p).unwrap(), b"{\"changed\": true}\n");
        // no backup and no temporary file is left behind
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn a_failed_write_leaves_only_the_original() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("settings.json");
        fs::write(&p, "{}\n").unwrap();
        let cur = read_current(&p).unwrap();
        FAIL_REPLACE.with(|f| f.set(true));
        let r = write_file(&cur, b"{\"new\": 1}\n");
        FAIL_REPLACE.with(|f| f.set(false));
        assert!(r.is_err());
        assert_eq!(fs::read(&p).unwrap(), b"{}\n");
        let left: Vec<_> = fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["settings.json"], "no temporary file and no backup");
    }

    #[test]
    fn a_refresh_keeps_the_program_and_agent_as_written() {
        let keep = |c: &str| keep_of(c);
        assert_eq!(
            keep("\"C:\\Program Files\\footprints\\footprints.exe\" hook pre --agent=\"my agent\""),
            Keep {
                program: "\"C:\\Program Files\\footprints\\footprints.exe\"".into(),
                agent: Some("--agent=\"my agent\"".into()),
            }
        );
        assert_eq!(
            keep("footprints hook --agent pre post --from codex"),
            Keep {
                program: "footprints".into(),
                agent: Some("--agent pre".into()),
            }
        );
        assert_eq!(keep("footprints hook pre").agent, None);
        assert_eq!(
            rebuild(
                "footprints hook pre --from codex",
                &keep("/opt/homebrew/bin/footprints hook pre --agent  work")
            ),
            "/opt/homebrew/bin/footprints hook pre --from codex --agent work"
        );
        // every example still parses to its value once personalised
        for agent in [
            Agent::ClaudeCode,
            Agent::Cursor,
            Agent::Codex,
            Agent::Gemini,
        ] {
            for (_, _, entry) in snippet(agent).events {
                let p = personalise(&entry, &keep("'/a b/footprints' hook pre --agent=\"x\\y\""));
                let back: Value = serde_json::from_str(&p.text).unwrap();
                assert_eq!(back, p.value, "{agent:?}");
                assert_ne!(p.value, entry.value, "{agent:?}");
            }
        }
    }

    #[test]
    fn a_folder_that_cannot_be_written_is_a_refusal() {
        let p = Path::new("settings.json");
        for kind in [
            io::ErrorKind::PermissionDenied,
            io::ErrorKind::ReadOnlyFilesystem,
        ] {
            let e = cannot_create(p, io::Error::from(kind));
            assert!(e.is::<Refused>(), "{kind:?}: {e}");
        }
        let e = cannot_create(p, io::Error::from(io::ErrorKind::Other));
        assert!(!e.is::<Refused>(), "{e}");
    }

    #[test]
    fn own_commands_are_recognised_by_program_name() {
        for c in [
            "footprints hook pre",
            "/usr/local/bin/footprints hook post --from codex",
            "\"/Users/a b/bin/footprints\" hook pre",
            "'C:\\Program Files\\footprints\\FOOTPRINTS.EXE' hook pre",
            "C:\\tools\\footprints.exe hook post",
            // every form the CLI accepts after `hook`
            "footprints hook pre --agent work",
            "footprints hook --from cursor pre",
            "footprints hook post --from=gemini --agent=x",
            "footprints hook --agent=work --from codex post",
            "footprints hook --agent pre post",
            "~/.cargo/bin/footprints hook pre --from claude-code",
            // the form macOS Terminal gives a dragged-in file
            "/Users/a/My\\ Tools/footprints hook post --from cursor",
            // a backslash before a quote is plain, so the path reads as cmd.exe reads it
            "C:\\\"Program Files\"\\footprints\\footprints.exe hook pre",
            // a UNC path keeps its leading pair of backslashes
            "\\\\server\\share\\footprints.exe hook pre",
            // a backslash inside quotes is plain, so the quote closes after the folder
            "\"C:\\Program Files\\\"footprints.exe hook pre",
            // a `#` inside quotes or inside a word starts no comment
            "footprints hook pre --agent \"#x\"",
            "footprints hook pre --agent a#b",
            "footprints hook pre --agent=#x",
        ] {
            assert!(is_own_command(c), "{c}");
        }
        for c in [
            // each of the first three is the one that catches a broken phase check
            "footprints hook log",
            "footprints hook pre2",
            "footprints hook pre post",
            "footprints hook --from codex",
            "footprints hook pre --from cursor --from codex",
            "footprints hook pre --agent a --agent b",
            "footprints hook pre --agent",
            "footprints hook pre --agent=",
            "footprints hook pre --agent --from codex",
            "footprints hook pre --agent -x",
            "footprints hook pre --from Cursor",
            "footprints hook pre --from=",
            "footprints hook pre --no-color",
            "footprints hook pre=x",
            "env X=1 footprints hook pre",
            "footprints-wrapper hook pre",
            "footprints log",
            "myfootprints hook pre",
            "FOOTPRINTS hook pre",
            "footprints",
            "",
            "footprints hook pre && my-guard check",
            "footprints hook pre; other-audit --log",
            "footprints hook pre | tee log.txt",
            "footprints hook pre 2>&1 >/dev/null || true",
            "footprints hook pre --from codex extra",
            "footprints hook pre --from nobody",
            "footprints hook",
            "footprints hook pre $(whoami)",
            "footprints hook pre\nrm -rf x",
            // only the metacharacter check catches these two: their words alone look like ours
            "footprints hook pre --from codex\n",
            "footprints hook post\r",
            // only the comment check catches this one: sh drops `#x`, which leaves --agent bare
            "footprints hook pre --agent #x",
            "#footprints hook pre",
            // an escaped space joins the program and `hook` into one word, for sh as for us
            "/Users/a/My\\ Tools/footprints\\ hook post",
            // two backslashes escape nothing, so sh reads the agent name a\ and then a stray b. In
            // the program word they leave the folder name /Users/a/My\ as the program
            "footprints hook pre --agent a\\\\ b",
            "/Users/a/My\\\\ Tools/footprints hook pre",
        ] {
            assert!(!is_own_command(c), "{c}");
        }
    }

    #[test]
    fn a_backslash_escapes_white_space_outside_quotes_only() {
        let split = |c: &'static str| -> Vec<(String, &'static str)> {
            tokens(c).into_iter().map(|(w, r)| (w, &c[r])).collect()
        };
        let words =
            |c: &'static str| -> Vec<String> { split(c).into_iter().map(|(w, _)| w).collect() };
        // the word drops the backslash and the written bytes keep it
        assert_eq!(
            split("/Users/a/My\\ Tools/footprints hook post"),
            [
                (
                    "/Users/a/My Tools/footprints".to_string(),
                    "/Users/a/My\\ Tools/footprints"
                ),
                ("hook".to_string(), "hook"),
                ("post".to_string(), "post"),
            ]
        );
        assert_eq!(
            split("\\ a b"),
            [(" a".to_string(), "\\ a"), ("b".to_string(), "b")]
        );
        assert_eq!(words("a\\\tb"), ["a\tb"]);
        // only a space or a tab is escaped. Other white space still splits
        assert_eq!(words("a\\\nb a\\\u{a0}b"), ["a\\", "b", "a\\", "b"]);
        // two backslashes in a row escape nothing, so sh and cmd.exe both split after them.
        // An odd run ends in a backslash that escapes the space, as in sh
        assert_eq!(words("a\\\\ b"), ["a\\\\", "b"]);
        assert_eq!(words("a\\\\\\ b"), ["a\\\\ b"]);
        assert_eq!(words("a\\\\\\\\ b"), ["a\\\\\\\\", "b"]);
        // a UNC path and doubled separators keep every backslash
        assert_eq!(
            split("\\\\server\\share\\footprints.exe C:\\\\tools\\\\footprints.exe"),
            [
                (
                    "\\\\server\\share\\footprints.exe".to_string(),
                    "\\\\server\\share\\footprints.exe"
                ),
                (
                    "C:\\\\tools\\\\footprints.exe".to_string(),
                    "C:\\\\tools\\\\footprints.exe"
                ),
            ]
        );
        // a backslash before a quote is plain, so the quote opens and closes the way cmd.exe
        // reads this path
        assert_eq!(
            split("C:\\\"Program Files\"\\footprints\\footprints.exe hook"),
            [
                (
                    "C:\\Program Files\\footprints\\footprints.exe".to_string(),
                    "C:\\\"Program Files\"\\footprints\\footprints.exe"
                ),
                ("hook".to_string(), "hook"),
            ]
        );
        // sh would end the word at `x\"` and read --from cursor after it
        assert_eq!(
            words("footprints hook pre --agent x\\\" --from cursor"),
            ["footprints", "hook", "pre", "--agent", "x\\ --from cursor"]
        );
        assert_eq!(words("a\\'b c'"), ["a\\b c"]);
        // inside quotes a backslash stays, so a quoted Windows folder may end in one
        assert_eq!(
            split("\"C:\\Program Files\\\"footprints.exe hook"),
            [
                (
                    "C:\\Program Files\\footprints.exe".to_string(),
                    "\"C:\\Program Files\\\"footprints.exe"
                ),
                ("hook".to_string(), "hook"),
            ]
        );
        assert_eq!(words("'a\\ b' c"), ["a\\ b", "c"]);
        // any other backslash stays too, so an unquoted Windows path is one word as before
        assert_eq!(
            words("C:\\tools\\footprints.exe hook \\x"),
            ["C:\\tools\\footprints.exe", "hook", "\\x"]
        );
        // a refresh keeps the bytes as written
        assert_eq!(
            keep_of("/Users/a/My\\ Tools/footprints hook pre --agent my\\ agent"),
            Keep {
                program: "/Users/a/My\\ Tools/footprints".into(),
                agent: Some("--agent my\\ agent".into()),
            }
        );
        assert_eq!(
            keep_of("C:\\\"Program Files\"\\footprints\\footprints.exe hook pre"),
            Keep {
                program: "C:\\\"Program Files\"\\footprints\\footprints.exe".into(),
                agent: None,
            }
        );
    }

    #[test]
    fn a_program_path_is_looked_for_only_when_absolute_here() {
        // a bare name is found through PATH and a relative path from the agent's own folder.
        // A quoted `~/` is not expanded by the shell, so it stays relative
        for c in [
            "footprints hook pre",
            "./tools/footprints hook pre",
            "tools/footprints hook pre",
            "\"~/bin/footprints\" hook pre",
        ] {
            assert_eq!(program_path(c), None, "{c}");
        }
        #[cfg(not(windows))]
        {
            assert_eq!(program_path("C:\\tools\\footprints.exe hook pre"), None);
            assert_eq!(
                program_path("'/opt/my tools/footprints' hook pre"),
                Some(PathBuf::from("/opt/my tools/footprints"))
            );
            assert_eq!(
                program_path("/Users/a/My\\ Tools/footprints hook pre"),
                Some(PathBuf::from("/Users/a/My Tools/footprints"))
            );
        }
        #[cfg(windows)]
        {
            assert_eq!(program_path("/opt/footprints hook pre"), None);
            assert_eq!(
                program_path("\"C:\\Program Files\\footprints\\footprints.exe\" hook pre"),
                Some(PathBuf::from(
                    "C:\\Program Files\\footprints\\footprints.exe"
                ))
            );
        }
    }
}
