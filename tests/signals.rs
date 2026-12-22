//! the Windows console control handlers, met with a real Ctrl+Break.
//!
//! each child starts in a new process group, so the event reaches only that group and never
//! the test runner. Ctrl+Break is used because a new process group ignores Ctrl+C. The event
//! needs a console shared with the test process, which the Windows CI runner has.

#![cfg(windows)]

mod common;

use common::{Env, id};
use std::fs;
use std::io::{BufRead, BufReader};
use std::os::windows::process::CommandExt;
use std::process::{Child, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};
use windows_sys::Win32::System::Threading::CREATE_NEW_PROCESS_GROUP;

/// polls `done` for up to ten seconds, so a slow runner gets time without a fixed sleep.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

fn ctrl_break(child: &Child) {
    // SAFETY: plain call with the id of a process group this test created
    let ok = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) };
    assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
}

fn exit_of(mut child: Child) -> ExitStatus {
    let end = Instant::now() + Duration::from_secs(15);
    loop {
        if let Some(s) = child.try_wait().unwrap() {
            return s;
        }
        if Instant::now() > end {
            child.kill().unwrap();
            panic!("the process did not end after Ctrl+Break");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn ctrl_break_leaves_the_wrapper_recording_and_undo_restores_bytes() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    fs::write(env.path("root/a.txt"), "one\n").unwrap();
    // the child ends on its own a few seconds after the event, so the test only depends on
    // the wrapper surviving it, not on how sh treats Ctrl+Break
    let child = env
        .cmd()
        .args([
            "run",
            "--dir",
            "root",
            "--agent",
            "demo",
            "--",
            "sh",
            "-c",
            "echo two > a.txt; sleep 3",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .unwrap();
    wait_until("the child to write", || {
        fs::read(env.path("root/a.txt")).is_ok_and(|b| b == b"two\n")
    });
    ctrl_break(&child);
    exit_of(child);
    let run = env
        .log()
        .into_iter()
        .find(|a| a["kind"] == "command" && a["agent"] == "demo")
        .unwrap();
    assert_eq!(run["status"], "recorded", "{run}");
    let a = env.find("file_write", &env.path("root/a.txt"));
    assert_eq!(a["reversible"], true, "{a}");
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read(env.path("root/a.txt")).unwrap(), b"one\n");
}

#[test]
fn ctrl_break_stops_the_daemon_after_it_records() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    fs::write(env.path("root/f.txt"), "before\n").unwrap();
    let mut child = env
        .cmd()
        .args(["daemon", "--root", "root", "--snapshot"])
        .stderr(Stdio::piped())
        .creation_flags(CREATE_NEW_PROCESS_GROUP)
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("daemon recording changes") {
        line.clear();
        assert!(err.read_line(&mut line).unwrap() > 0, "the daemon exited");
    }
    std::thread::spawn(move || for _ in err.lines() {});
    fs::write(env.path("root/f.txt"), "after\n").unwrap();
    wait_until("the change to be recorded", || {
        env.log().iter().any(|a| a["kind"] == "file_write")
    });
    ctrl_break(&child);
    let status = exit_of(child);
    assert!(status.success(), "{status:?}");
    let log = env.log();
    let parent = log.iter().find(|a| a["tool"] == "daemon").unwrap();
    assert_eq!(parent["status"], "recorded", "{parent}");
    let note = parent["note"].as_str().unwrap();
    assert!(!note.contains("stopped early"), "{note}");
    let a = env.find("file_write", &env.path("root/f.txt"));
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read(env.path("root/f.txt")).unwrap(), b"before\n");
}
