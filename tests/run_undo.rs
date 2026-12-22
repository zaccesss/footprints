mod common;

use common::{Env, id};
use std::fs;

/// some tests here hold a `Store` (and so the ledger lock) while others spawn footprints. A
/// child briefly holds a copy of that lock between fork and exec, so the tests in this file
/// run one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

#[test]
fn run_records_edit_create_and_delete_and_undo_restores_bytes() {
    let _serial = serial();
    let env = Env::new();
    let original = b"line one\nline two\nline three\n".to_vec();
    let binary: Vec<u8> = (0u8..=255).collect();
    fs::write(env.path("edit.txt"), &original).unwrap();
    fs::write(env.path("doomed.bin"), &binary).unwrap();
    fs::create_dir_all(env.path("skip/.git")).unwrap();
    fs::write(env.path("skip/.git/HEAD"), "ref").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::write(env.path("tool.sh"), "#!/bin/sh\necho hi\n").unwrap();
        fs::set_permissions(env.path("tool.sh"), fs::Permissions::from_mode(0o755)).unwrap();
    }
    fs::write(
        env.path("agent.sh"),
        "printf 'line one\\nline 2\\nline three\\n' > edit.txt\n\
         mkdir -p sub && printf 'brand new\\n' > sub/created.txt\n\
         rm doomed.bin\n\
         rm -f tool.sh\n\
         echo changed > skip/.git/HEAD\n",
    )
    .unwrap();

    let out = env.run(&["run", "--agent", "test-agent", "--", "sh", "agent.sh"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!env.path("doomed.bin").exists());
    assert_eq!(
        fs::read(env.path("sub/created.txt")).unwrap(),
        b"brand new\n"
    );

    let log = env.log();
    assert_eq!(log[0]["kind"], "command");
    assert_eq!(log[0]["agent"], "test-agent");
    assert!(
        !log.iter()
            .any(|a| a["target"].as_str().unwrap().contains(".git")),
        ".git must be skipped"
    );

    let edit = env.find("file_write", &env.path("edit.txt"));
    let created = env.find("file_create", &env.path("sub/created.txt"));
    let deleted = env.find("file_delete", &env.path("doomed.bin"));
    for a in [&edit, &created, &deleted] {
        assert_eq!(a["reversible"], true);
        assert_eq!(a["parent_id"], log[0]["id"]);
    }

    let diff = env.ok(&["diff", &id(&edit)]);
    assert!(diff.contains("-line two"), "{diff}");
    assert!(diff.contains("+line 2"), "{diff}");

    env.ok(&["undo", &id(&edit)]);
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), original);
    env.ok(&["undo", &id(&created)]);
    assert!(!env.path("sub/created.txt").exists());
    env.ok(&["undo", &id(&deleted)]);
    assert_eq!(fs::read(env.path("doomed.bin")).unwrap(), binary);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let tool = env.find("file_delete", &env.path("tool.sh"));
        env.ok(&["undo", &id(&tool)]);
        let mode = fs::metadata(env.path("tool.sh"))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o755, "file mode is restored");
    }

    // a second undo of the same action is refused
    let again = env.run(&["undo", &id(&edit)]);
    assert_eq!(again.status.code(), Some(3));
    let err = String::from_utf8_lossy(&again.stderr);
    assert!(
        err.contains(&format!("#{} was already undone (see #", id(&edit))),
        "{err}"
    );
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), original);
}

/// a folder an undo has to recreate gets the mode the user's own shell would give it, not the
/// 077 umask the CLI keeps for its private files
#[cfg(unix)]
#[test]
fn a_recreated_folder_follows_the_umask_footprints_was_started_with() {
    use std::os::unix::fs::PermissionsExt;
    let _serial = serial();
    for (mask, want) in [("077", 0o700), ("022", 0o755), ("002", 0o775)] {
        let env = Env::new();
        fs::create_dir_all(env.path("gone/deeper")).unwrap();
        fs::write(env.path("gone/deeper/kept.txt"), "kept\n").unwrap();
        let out = env.run(&["run", "--agent", "t", "--", "sh", "-c", "rm -rf gone"]);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let deleted = env.find("file_delete", &env.path("gone/deeper/kept.txt"));
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(format!("umask {mask} && exec \"$0\" \"$@\""))
            .arg(env!("CARGO_BIN_EXE_footprints"))
            .args(["undo", &id(&deleted)])
            .env("FOOTPRINTS_HOME", env.home.path())
            .env("NO_COLOR", "1")
            .current_dir(env.dir())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "umask {mask}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(env.path("gone/deeper/kept.txt")).unwrap(),
            b"kept\n"
        );
        let mode = |rel: &str| fs::metadata(env.path(rel)).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode("gone"), want, "umask {mask}");
        assert_eq!(mode("gone/deeper"), want, "umask {mask}");
    }
}

#[test]
fn undo_refuses_after_outside_edit_and_force_keeps_the_overwritten_copy() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("notes.txt"), "v1\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo v2 > notes.txt"]);
    let edit = env.find("file_write", &env.path("notes.txt"));

    // someone edits the file after the agent did
    fs::write(env.path("notes.txt"), "human edit\n").unwrap();

    let out = env.run(&["undo", &id(&edit)]);
    assert_eq!(out.status.code(), Some(3), "a conflict exits with status 3");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("conflict"), "{err}");
    assert!(err.contains("--force"), "{err}");
    assert_eq!(
        fs::read_to_string(env.path("notes.txt")).unwrap(),
        "human edit\n"
    );

    let forced = env.ok(&["undo", &id(&edit), "--force"]);
    assert!(forced.contains("forced"), "{forced}");
    assert_eq!(fs::read_to_string(env.path("notes.txt")).unwrap(), "v1\n");

    // the forced undo is itself in the ledger, so the human edit can be brought back
    let undo_action = env
        .log()
        .into_iter()
        .find(|a| a["undo_of"] == edit["id"])
        .unwrap();
    env.ok(&["undo", &id(&undo_action)]);
    assert_eq!(
        fs::read_to_string(env.path("notes.txt")).unwrap(),
        "human edit\n"
    );
}

#[test]
fn session_undo_runs_in_reverse_order() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f.txt"), "v1\n").unwrap();
    env.ok(&[
        "run",
        "--session",
        "s1",
        "--",
        "sh",
        "-c",
        "echo v2 > f.txt",
    ]);
    env.ok(&[
        "run",
        "--session",
        "s1",
        "--",
        "sh",
        "-c",
        "echo v3 > f.txt; echo x > g.txt",
    ]);
    assert_eq!(fs::read_to_string(env.path("f.txt")).unwrap(), "v3\n");

    let out = env.ok(&["undo", "--session", "s1"]);
    assert!(out.contains("3 action(s) undone"), "{out}");
    assert_eq!(fs::read_to_string(env.path("f.txt")).unwrap(), "v1\n");
    assert!(!env.path("g.txt").exists());
}

#[test]
fn session_undo_changes_nothing_when_any_step_conflicts() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("a.txt"), "a1\n").unwrap();
    fs::write(env.path("b.txt"), "b1\n").unwrap();
    env.ok(&[
        "run",
        "--session",
        "s2",
        "--",
        "sh",
        "-c",
        "echo a2 > a.txt; echo b2 > b.txt",
    ]);
    fs::write(env.path("b.txt"), "outside\n").unwrap();

    let out = env.run(&["undo", "--session", "s2"]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read_to_string(env.path("a.txt")).unwrap(), "a2\n");
    assert_eq!(fs::read_to_string(env.path("b.txt")).unwrap(), "outside\n");
}

#[test]
fn run_passes_through_the_exit_status() {
    let _serial = serial();
    let env = Env::new();
    let out = env.run(&["run", "--", "sh", "-c", "exit 7"]);
    assert_eq!(out.status.code(), Some(7));
    let log = env.log();
    assert!(log[0]["note"].as_str().unwrap().contains("exit status 7"));
}

#[test]
fn commands_cannot_be_undone() {
    let _serial = serial();
    let env = Env::new();
    env.ok(&["run", "--", "true"]);
    let log = env.log();
    let out = env.run(&["undo", &id(&log[0])]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("shell command"));
}

#[test]
fn export_otel_emits_genai_spans() {
    let _serial = serial();
    let env = Env::new();
    env.ok(&["run", "--", "sh", "-c", "echo hi > out.txt"]);
    let out = env.ok(&["export", "--otel"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    let spans = v["resourceSpans"][0]["scopeSpans"][0]["spans"]
        .as_array()
        .unwrap();
    assert_eq!(spans.len(), 2);
    assert_eq!(spans[0]["traceId"].as_str().unwrap().len(), 32);
    assert_eq!(spans[1]["parentSpanId"], spans[0]["spanId"]);
    let attrs = spans[0]["attributes"].as_array().unwrap();
    assert!(attrs.iter().any(
        |a| a["key"] == "gen_ai.operation.name" && a["value"]["stringValue"] == "execute_tool"
    ));
}

#[test]
fn log_is_plain_text_with_no_color() {
    let _serial = serial();
    let env = Env::new();
    env.ok(&["run", "--", "sh", "-c", "echo hi > out.txt"]);
    let out = env.ok(&["log"]);
    assert!(!out.contains('\x1b'), "no escape codes under NO_COLOR");
    assert!(out.contains("file_create"));
    assert!(out.contains("reversible"));
}

#[test]
fn clicolor_force_colours_a_pipe_unless_no_color_is_set() {
    let _serial = serial();
    let env = Env::new();
    env.ok(&["run", "--", "sh", "-c", "echo hi > out.txt"]);
    let forced = env
        .cmd()
        .env_remove("NO_COLOR")
        .env("CLICOLOR_FORCE", "1")
        .arg("log")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&forced.stdout).contains("\x1b[1m"));
    for (var, value) in [("CLICOLOR_FORCE", "0"), ("NO_COLOR", "1")] {
        let out = env
            .cmd()
            .env("CLICOLOR_FORCE", "1")
            .env(var, value)
            .arg("log")
            .output()
            .unwrap();
        assert!(
            !String::from_utf8_lossy(&out.stdout).contains('\x1b'),
            "{var}={value}"
        );
    }
    let flag = env
        .cmd()
        .env_remove("NO_COLOR")
        .env("CLICOLOR_FORCE", "1")
        .args(["log", "--no-color"])
        .output()
        .unwrap();
    assert!(!String::from_utf8_lossy(&flag.stdout).contains('\x1b'));
}

#[test]
fn a_command_that_cannot_start_leaves_no_entry() {
    let _serial = serial();
    let env = Env::new();
    let out = env.run(&["run", "--", "definitely-not-a-real-program-xyz"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(env.log().is_empty());
}

#[test]
fn files_moved_out_of_a_skipped_directory_are_never_deleted_by_undo() {
    let _serial = serial();
    let env = Env::new();
    fs::create_dir_all(env.path("target")).unwrap();
    fs::write(env.path("target/precious.txt"), "only copy\n").unwrap();
    env.ok(&["run", "--session", "mv", "--", "mv", "target", "deploy"]);
    let moved = env.find("file_create", &env.path("deploy/precious.txt"));
    assert_eq!(moved["reversible"], false);

    let out = env.run(&["undo", "--session", "mv"]);
    assert!(out.status.success());
    assert_eq!(
        fs::read_to_string(env.path("deploy/precious.txt")).unwrap(),
        "only copy\n"
    );
}

#[test]
fn a_same_size_edit_that_keeps_the_mtime_is_still_a_conflict() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f.txt"), "v0\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo v1 > f.txt"]);
    let edit = env.find("file_write", &env.path("f.txt"));
    // the user rewrites the file with the same size and puts the old mtime back
    let ok = std::process::Command::new("sh")
        .current_dir(env.dir())
        .args([
            "-c",
            "cp -p f.txt ref && echo U9 > f.txt && touch -r ref f.txt && rm ref",
        ])
        .status()
        .unwrap();
    assert!(ok.success());
    let out = env.run(&["undo", &id(&edit)]);
    assert_eq!(out.status.code(), Some(3), "the change must be detected");
    assert_eq!(fs::read_to_string(env.path("f.txt")).unwrap(), "U9\n");
}

#[cfg(unix)]
#[test]
fn files_in_a_directory_that_becomes_readable_are_not_treated_as_new() {
    let _serial = serial();
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    fs::create_dir_all(env.path("locked")).unwrap();
    fs::write(env.path("locked/data.txt"), "keep\n").unwrap();
    fs::set_permissions(env.path("locked"), fs::Permissions::from_mode(0o000)).unwrap();
    if fs::read_dir(env.path("locked")).is_ok() {
        // running as root, where permissions do not apply
        fs::set_permissions(env.path("locked"), fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    env.ok(&["run", "--session", "ch", "--", "chmod", "755", "locked"]);
    let seen = env.find("file_create", &env.path("locked/data.txt"));
    assert_eq!(seen["reversible"], false);
    env.ok(&["undo", "--session", "ch"]);
    assert_eq!(
        fs::read_to_string(env.path("locked/data.txt")).unwrap(),
        "keep\n"
    );
}

// regression tests for the second review round

#[test]
fn force_refuses_when_the_current_file_cannot_be_stored_first() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("notes.txt"), "v1\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo v2 > notes.txt"]);
    let edit = env.find("file_write", &env.path("notes.txt"));
    // the user replaces the file with something larger than the store limit
    let big = "u".repeat(5000);
    fs::write(env.path("notes.txt"), &big).unwrap();
    let out = env
        .cmd()
        .args(["undo", &id(&edit), "--force"])
        .env("FOOTPRINTS_MAX_FILE_BYTES", "1000")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("--force is not available"), "{err}");
    assert_eq!(fs::read_to_string(env.path("notes.txt")).unwrap(), big);
}

#[test]
fn force_refuses_over_a_directory() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("d"), "file\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo changed > d"]);
    let edit = env.find("file_write", &env.path("d"));
    fs::remove_file(env.path("d")).unwrap();
    fs::create_dir(env.path("d")).unwrap();
    fs::write(env.path("d/inside"), "keep\n").unwrap();
    let out = env.run(&["undo", &id(&edit), "--force"]);
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains(
            "--force is not available because the current contents cannot be stored first \
             (it is a directory)"
        ),
        "{err}"
    );
    assert!(env.path("d").is_dir());
    assert_eq!(fs::read_to_string(env.path("d/inside")).unwrap(), "keep\n");
}

#[cfg(unix)]
#[test]
fn a_symlink_replaced_by_a_file_is_never_undone_as_a_delete() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("real.conf"), "real\n").unwrap();
    std::os::unix::fs::symlink("real.conf", env.path("conf")).unwrap();
    env.ok(&[
        "run",
        "--session",
        "ln",
        "--",
        "sh",
        "-c",
        "c=$(cat conf); rm conf; echo \"$c plus edit\" > conf",
    ]);
    let a = env.find("file_write", &env.path("conf"));
    assert_eq!(a["reversible"], false);
    assert!(a["note"].as_str().unwrap().contains("symlink"));
    env.ok(&["undo", "--session", "ln"]);
    assert_eq!(
        fs::read_to_string(env.path("conf")).unwrap(),
        "real plus edit\n"
    );
}

#[test]
fn session_undo_removes_a_file_that_replaced_a_directory_before_restoring_under_it() {
    let _serial = serial();
    let env = Env::new();
    fs::create_dir(env.path("d")).unwrap();
    fs::write(env.path("d/x"), "inside\n").unwrap();
    fs::write(env.path("a"), "a1\n").unwrap();
    env.ok(&[
        "run",
        "--session",
        "flat",
        "--",
        "sh",
        "-c",
        "echo a2 > a; rm -r d; echo flat > d",
    ]);
    let out = env.ok(&["undo", "--session", "flat"]);
    assert!(out.contains("3 action(s) undone"), "{out}");
    assert_eq!(fs::read_to_string(env.path("d/x")).unwrap(), "inside\n");
    assert_eq!(fs::read_to_string(env.path("a")).unwrap(), "a1\n");
}

#[test]
fn session_undo_with_a_missing_pre_image_changes_nothing() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("a"), "a1\n").unwrap();
    fs::write(env.path("b"), "b1\n").unwrap();
    env.ok(&[
        "run",
        "--session",
        "m",
        "--",
        "sh",
        "-c",
        "echo a2 > a; echo b2 > b",
    ]);
    // remove the stored pre-image of b
    let b = env.find("file_write", &env.path("b"));
    let h = b["pre_hash"].as_str().unwrap();
    fs::remove_file(env.home.path().join("blobs").join(&h[..2]).join(&h[2..])).unwrap();
    let out = env.run(&["undo", "--session", "m"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("missing from the blob store"));
    assert_eq!(fs::read_to_string(env.path("a")).unwrap(), "a2\n");
    assert_eq!(fs::read_to_string(env.path("b")).unwrap(), "b2\n");
}

#[cfg(unix)]
#[test]
fn copies_of_a_private_file_are_not_readable_by_others() {
    let _serial = serial();
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    fs::write(env.path(".env"), "TOKEN=secret\n").unwrap();
    fs::set_permissions(env.path(".env"), fs::Permissions::from_mode(0o600)).unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo EXTRA=1 >> .env"]);
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    let blobs = env.home.path().join("blobs");
    assert_eq!(mode(&blobs), 0o700);
    let mut checked = 0;
    for shard in fs::read_dir(&blobs).unwrap() {
        let shard = shard.unwrap().path();
        assert_eq!(mode(&shard), 0o700);
        for f in fs::read_dir(&shard).unwrap() {
            assert_eq!(mode(&f.unwrap().path()), 0o600);
            checked += 1;
        }
    }
    assert!(checked >= 2);
    assert_eq!(mode(&env.home.path().join("staging")), 0o700);
    assert_eq!(mode(&env.home.path().join("ledger.db")), 0o600);
}

#[cfg(unix)]
#[test]
fn a_run_killed_outright_is_recovered_later() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f"), "before\n").unwrap();
    // the child kills the wrapper with SIGKILL, which no handler can catch
    let out = env.run(&[
        "run",
        "--session",
        "k",
        "--",
        "sh",
        "-c",
        "echo after > f; kill -9 $PPID",
    ]);
    assert!(!out.status.success());
    assert_eq!(env.log()[0]["status"], "pending");

    let rec = env.ok(&["recover"]);
    assert!(rec.contains("recovered"), "{rec}");
    let f = env.find("file_write", &env.path("f"));
    assert_eq!(f["reversible"], true);
    env.ok(&["undo", &id(&f)]);
    assert_eq!(fs::read_to_string(env.path("f")).unwrap(), "before\n");
}

/// SIGHUP from a closed terminal, a plain `kill`, Ctrl+C (SIGINT) and SIGQUIT stop the child
/// but never the wrapper, which still records the change in full
#[cfg(unix)]
#[test]
fn hangup_terminate_interrupt_and_quit_do_not_stop_the_record() {
    let _serial = serial();
    let env = Env::new();
    let before: &[u8] = b"before\n\x00\xff";
    fs::write(env.path("f"), before).unwrap();
    for sig in ["HUP", "TERM", "INT", "QUIT"] {
        let script = format!("trap '' {sig}; kill -{sig} $PPID; echo {sig} > f");
        let out = env.run(&["run", "--session", sig, "--", "sh", "-c", &script]);
        assert!(
            out.status.success(),
            "{sig}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(
            fs::read(env.path("f")).unwrap(),
            format!("{sig}\n").as_bytes()
        );
        let rows: Vec<_> = env
            .log()
            .into_iter()
            .filter(|a| a["session"] == sig)
            .collect();
        assert_eq!(rows.len(), 2, "{sig}: {rows:?}");
        assert!(rows.iter().all(|a| a["status"] == "recorded"), "{rows:?}");
        let edit = env.find("file_write", &env.path("f"));
        assert_eq!(edit["session"], sig);
        assert_eq!(edit["reversible"], true);
        env.ok(&["undo", &id(&edit)]);
        assert_eq!(fs::read(env.path("f")).unwrap(), before, "{sig}");
    }
}

/// writes the marker a waiting child loops on when it is dropped, so a failed test never
/// leaves that child running
struct Go(std::path::PathBuf);

impl Drop for Go {
    fn drop(&mut self) {
        let _ = fs::write(&self.0, "");
    }
}

/// waits up to 20 seconds for `path` to exist
fn wait_for(path: &std::path::Path) {
    let start = std::time::Instant::now();
    while !path.exists() {
        assert!(
            start.elapsed().as_secs() < 20,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
}

#[test]
fn overlapping_runs_are_refused() {
    let _serial = serial();
    let env = Env::new();
    fs::create_dir(env.path("sub")).unwrap();
    let _go = Go(env.path("go"));
    // the child says it started, then waits for a marker, so the second run is sure to meet
    // the first while it runs
    let first = env
        .cmd()
        .args([
            "run",
            "--",
            "sh",
            "-c",
            "echo up > started; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done",
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    wait_for(&env.path("started"));
    let out = env.run(&["run", "--dir", "sub", "--", "sh", "-c", "echo x > made"]);
    fs::write(env.path("go"), "").unwrap();
    let done = first.wait_with_output().unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("another footprints run"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !env.path("sub/made").exists(),
        "the refused child never ran"
    );
    // once the first has finished, the same directory is free again
    env.ok(&["run", "--dir", "sub", "--", "sh", "-c", "echo x > made"]);
    assert_eq!(fs::read(env.path("sub/made")).unwrap(), b"x\n");
}

#[test]
fn run_dir_runs_the_child_in_that_directory() {
    let _serial = serial();
    let env = Env::new();
    fs::create_dir(env.path("site")).unwrap();
    env.ok(&[
        "run",
        "--dir",
        "site",
        "--",
        "sh",
        "-c",
        "echo here > made.txt",
    ]);
    assert!(env.path("site/made.txt").exists());
    assert!(!env.path("made.txt").exists());
}

#[test]
fn undoing_an_undo_restores_the_change_and_batches_stay_separate() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f"), "v0\n").unwrap();
    fs::write(env.path("g"), "g0\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo v1 > f; echo g1 > g"]);
    let f = env.find("file_write", &env.path("f"));
    let g = env.find("file_write", &env.path("g"));
    let first = env.ok(&["undo", &id(&f)]);
    env.ok(&["undo", &id(&g)]);
    let batch = first
        .split("in session ")
        .nth(1)
        .unwrap()
        .trim()
        .trim_end_matches(')')
        .to_string();
    // reversing the first batch only touches f
    env.ok(&["undo", "--session", &batch]);
    assert_eq!(fs::read_to_string(env.path("f")).unwrap(), "v1\n");
    assert_eq!(fs::read_to_string(env.path("g")).unwrap(), "g0\n");
    // and the original change to f can be undone again
    let again = env.log().into_iter().find(|a| a["id"] == f["id"]).unwrap();
    assert_eq!(again["status"], "recorded");
    env.ok(&["undo", &id(&f)]);
    assert_eq!(fs::read_to_string(env.path("f")).unwrap(), "v0\n");
}

#[test]
fn a_wrapper_killed_from_outside_is_recovered_on_every_platform() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f"), "before\n").unwrap();
    // the child edits f, then waits for a marker (30 seconds at most) so the wrapper can be
    // killed while it runs
    let mut wrapper = env
        .cmd()
        .args([
            "run",
            "--session",
            "killed",
            "--",
            "sh",
            "-c",
            "echo after > f; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; echo bye > exited",
        ])
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while fs::read_to_string(env.path("f")).unwrap_or_default() != "after\n" {
        assert!(start.elapsed().as_secs() < 20, "the child never ran");
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    // TerminateProcess on Windows and SIGKILL on Unix: no handler runs
    wrapper.kill().unwrap();
    wrapper.wait().unwrap();
    fs::write(env.path("go"), "").unwrap();
    // the orphaned child must be gone before the work folder is removed
    wait_for(&env.path("exited"));

    let rec = env.ok(&["recover"]);
    assert!(rec.contains("recovered"), "{rec}");
    let f = env.find("file_write", &env.path("f"));
    assert_eq!(f["reversible"], true);
    env.ok(&["undo", &id(&f)]);
    assert_eq!(fs::read_to_string(env.path("f")).unwrap(), "before\n");
}

/// a staging path in the ledger that is not a folder directly inside `<home>/staging`, as an
/// imported archive or a damaged row could hold, is never read or removed by recover.
#[test]
fn recover_leaves_a_staging_path_outside_the_staging_folder_alone() {
    let _serial = serial();
    use footprints::store::{Action, Kind, Status, Store};
    let env = Env::new();
    fs::write(env.path("f.txt"), "v1\n").unwrap();
    // a real run first, so <home>/staging exists and there is a real manifest to point at
    env.ok(&["run", "--", "sh", "-c", "echo v2 > f.txt"]);
    let manifest = {
        let store = Store::open(env.home.path()).unwrap();
        store
            .list(&Default::default())
            .unwrap()
            .into_iter()
            .find(|a| a.kind == Kind::Command)
            .unwrap()
            .manifest_hash
    };
    let outside = tempfile::tempdir().unwrap();
    // a dead process id in the name, as a real staging folder has
    let victims: Vec<std::path::PathBuf> = vec![
        outside.path().join("999999-1"),
        env.home.path().join("staging/999999-2/nested"),
    ];
    for v in &victims {
        fs::create_dir_all(v).unwrap();
        fs::write(v.join("keep.txt"), "must survive\n").unwrap();
    }
    #[cfg(unix)]
    let linked = {
        let l = env.home.path().join("staging/999999-3");
        std::os::unix::fs::symlink(outside.path().join("999999-1"), &l).unwrap();
        l
    };
    #[allow(unused_mut)]
    let mut stagings: Vec<std::path::PathBuf> = victims.clone();
    #[cfg(unix)]
    stagings.push(linked.clone());
    let ids: Vec<i64> = {
        let store = Store::open(env.home.path()).unwrap();
        stagings
            .iter()
            .map(|st| {
                let mut a = Action::new("hostile", "h", Kind::Command, "sh x");
                a.status = Status::Pending;
                a.tool = Some("run".into());
                a.cwd = Some(env.dir().to_string_lossy().into_owned());
                a.manifest_hash = manifest.clone();
                a.staging = Some(st.to_string_lossy().into_owned());
                store.insert(&a).unwrap()
            })
            .collect()
    };
    let out = env.ok(&["recover"]);
    for id in &ids {
        assert!(
            out.contains(&format!("#{id} could not be recovered")),
            "{out}"
        );
    }
    for v in &victims {
        assert_eq!(
            fs::read_to_string(v.join("keep.txt")).unwrap(),
            "must survive\n",
            "{}",
            v.display()
        );
    }
    #[cfg(unix)]
    assert!(fs::symlink_metadata(&linked).is_ok());
    // nothing was recorded from the outside folder
    assert!(
        !env.log()
            .iter()
            .any(|a| a["agent"] == "hostile" && a["kind"] != "command"),
        "no change may be recorded under a hostile row"
    );
}

/// footprints keeps its own files private with umask 077, but the command it wraps creates
/// files exactly as it would have without footprints.
#[cfg(unix)]
#[test]
fn the_child_keeps_the_callers_umask_while_footprints_files_stay_private() {
    let _serial = serial();
    use std::os::unix::fs::PermissionsExt;
    let env = Env::new();
    fs::write(env.path("readable.txt"), "anyone may read this\n").unwrap();
    fs::set_permissions(env.path("readable.txt"), fs::Permissions::from_mode(0o644)).unwrap();
    // the staging copy of readable.txt exists while the child runs, so the child looks for
    // anything under the data directory that others could read
    let script = "umask > mask.txt; echo hi > made.txt; \
                  find \"$FOOTPRINTS_HOME\" \\( -perm -004 -o -perm -040 \\) -print > leaks.txt";
    let out = std::process::Command::new("sh")
        .args(["-c", "umask 022; exec \"$0\" \"$@\""])
        .arg(env!("CARGO_BIN_EXE_footprints"))
        .args(["run", "--", "sh", "-c", script])
        .env("FOOTPRINTS_HOME", env.home.path())
        .env("NO_COLOR", "1")
        .current_dir(env.dir())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        fs::read_to_string(env.path("mask.txt")).unwrap().trim(),
        "0022"
    );
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&env.path("made.txt")), 0o644);
    assert_eq!(
        fs::read_to_string(env.path("leaks.txt")).unwrap(),
        "",
        "nothing under the data directory may be readable by others while the child runs"
    );
    assert!(all_private(env.home.path()) > 3);
}

/// every file under `dir` is 0600 and every folder 0700. Returns the files checked.
#[cfg(unix)]
fn all_private(dir: &std::path::Path) -> usize {
    use std::os::unix::fs::PermissionsExt;
    let mut n = 0;
    for e in fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        let md = fs::symlink_metadata(&p).unwrap();
        let mode = md.permissions().mode() & 0o777;
        if md.is_dir() {
            assert_eq!(mode, 0o700, "{}", p.display());
            n += all_private(&p);
        } else {
            assert_eq!(mode, 0o600, "{}", p.display());
            n += 1;
        }
    }
    n
}

#[cfg(unix)]
struct Umask(libc::mode_t);

#[cfg(unix)]
impl Umask {
    fn set(m: libc::mode_t) -> Self {
        // SAFETY: umask only changes this process's file creation mask
        Umask(unsafe { libc::umask(m) })
    }
}

#[cfg(unix)]
impl Drop for Umask {
    fn drop(&mut self) {
        // SAFETY: as above
        unsafe { libc::umask(self.0) };
    }
}

/// the library keeps its files private by explicit mode, not only through the binary's
/// umask, since the menu bar app opens the store without changing its umask.
#[cfg(unix)]
#[test]
fn a_store_opened_under_a_loose_umask_is_private() {
    let _serial = serial();
    use footprints::store::{Action, Kind, Store};
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    {
        let _mask = Umask::set(0o022);
        let store = Store::open(&home).unwrap();
        let mut a = Action::new("t", "s", Kind::FileWrite, "/x");
        a.pre_hash = Some(store.blobs.put(b"secret\n").unwrap());
        store.insert(&a).unwrap();
        // checked while the store is open: ledger.db, its -wal and -shm, the ledger lock and
        // one blob
        assert!(all_private(&home) >= 5);
    }
    assert!(all_private(&home) >= 3);
}

#[cfg(unix)]
#[test]
fn files_an_earlier_version_left_readable_are_narrowed() {
    let _serial = serial();
    use footprints::store::Store;
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    drop(Store::open(&home).unwrap());
    let wide = |p: &std::path::Path| {
        fs::set_permissions(p, fs::Permissions::from_mode(0o644)).unwrap();
    };
    wide(&home.join("ledger.db"));
    wide(&home.join("locks/ledger.lock"));
    let store = Store::open(&home).unwrap();
    let mode = |p: &std::path::Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&home.join("ledger.db")), 0o600);
    assert_eq!(mode(&home.join("locks/ledger.lock")), 0o600);
    drop(store);
}

#[test]
fn run_stores_intent_and_default_agent() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("notes.txt"), "v1\n").unwrap();
    env.ok(&[
        "run",
        "--intent",
        "tidy the notes",
        "--",
        "sh",
        "-c",
        "echo v2 > notes.txt",
    ]);
    let log = env.log();
    assert_eq!(log[0]["kind"], "command");
    assert_eq!(
        log[0]["agent"], "sh",
        "the agent defaults to the program name"
    );
    assert_eq!(log[0]["intent"], "tidy the notes");
    let edit = env.find("file_write", &env.path("notes.txt"));
    assert_eq!(edit["agent"], "sh");
    assert_eq!(edit["intent"], "tidy the notes");
    env.ok(&["undo", &id(&edit)]);
    assert_eq!(fs::read(env.path("notes.txt")).unwrap(), b"v1\n");

    // a program given by its path is named after its file name
    #[cfg(unix)]
    {
        env.ok(&["run", "--session", "path", "--", "/bin/sh", "-c", "true"]);
        let cmd = env
            .log()
            .into_iter()
            .find(|a| a["session"] == "path")
            .unwrap();
        assert_eq!(cmd["agent"], "sh");
        assert!(cmd["intent"].is_null());
    }
}

#[test]
fn the_child_sees_its_session_name() {
    let _serial = serial();
    let env = Env::new();
    let script = "printf %s \"$FOOTPRINTS_SESSION\" > s.txt";
    env.ok(&["run", "--", "sh", "-c", script]);
    let session = env.log()[0]["session"].as_str().unwrap().to_string();
    assert!(session.starts_with("run-"), "{session}");
    assert_eq!(fs::read_to_string(env.path("s.txt")).unwrap(), session);
    env.ok(&["run", "--session", "mine", "--", "sh", "-c", script]);
    assert_eq!(fs::read_to_string(env.path("s.txt")).unwrap(), "mine");
}

#[test]
fn run_refuses_a_missing_or_internal_dir() {
    let _serial = serial();
    let env = Env::new();
    let script = "echo x > made";
    let out = env.run(&["run", "--dir", "nope", "--", "sh", "-c", script]);
    assert_eq!(out.status.code(), Some(1));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("watched directory nope does not exist"),
        "{err}"
    );
    assert!(!env.path("nope").exists());
    assert!(!env.path("made").exists());

    let home = env.home.path().to_path_buf();
    let blobs = home.join("blobs");
    for dir in [&home, &blobs] {
        let out = env.run(&[
            "run",
            "--dir",
            &dir.to_string_lossy(),
            "--",
            "sh",
            "-c",
            script,
        ]);
        assert_eq!(out.status.code(), Some(1), "{}", dir.display());
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(
            err.contains("the watched directory is inside the footprints data directory"),
            "{err}"
        );
        assert!(!dir.join("made").exists(), "{}", dir.display());
    }
    assert!(env.log().is_empty());
}

#[cfg(unix)]
#[test]
fn a_child_killed_by_a_signal_exits_128_plus_the_signal() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f"), "before\n").unwrap();
    let out = env.run(&["run", "--", "sh", "-c", "echo after > f; kill -KILL $$"]);
    assert_eq!(
        out.status.code(),
        Some(128 + 9),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = env.log();
    assert_eq!(log[0]["status"], "recorded");
    let note = log[0]["note"].as_str().unwrap();
    assert!(
        note.starts_with("exit status 137; 1 file change(s)"),
        "{note}"
    );
    let edit = env.find("file_write", &env.path("f"));
    env.ok(&["undo", &id(&edit)]);
    assert_eq!(fs::read(env.path("f")).unwrap(), b"before\n");
}

#[test]
fn recover_with_nothing_to_do_says_so() {
    let _serial = serial();
    let env = Env::new();
    assert_eq!(env.ok(&["recover"]), "nothing to recover\n");
    fs::write(env.path("f"), "v1\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo v2 > f"]);
    let before = env.log();
    assert_eq!(env.ok(&["recover"]), "nothing to recover\n");
    assert_eq!(env.log(), before, "a finished run is left as it was");
}

#[test]
fn recover_without_a_staging_area_marks_the_run_unknown() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f"), "before\n").unwrap();
    let _go = Go(env.path("go"));
    let mut wrapper = env
        .cmd()
        .args([
            "run",
            "--session",
            "lost",
            "--",
            "sh",
            "-c",
            "echo after > f; i=0; while [ ! -e go ] && [ $i -lt 600 ]; do sleep 0.05; i=$((i+1)); done; echo bye > exited",
        ])
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    while fs::read_to_string(env.path("f")).unwrap_or_default() != "after\n" {
        assert!(start.elapsed().as_secs() < 20, "the child never ran");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    wrapper.kill().unwrap();
    wrapper.wait().unwrap();
    fs::write(env.path("go"), "").unwrap();
    // the orphaned child must be gone before the work folder is removed
    wait_for(&env.path("exited"));
    let staging: Vec<_> = fs::read_dir(env.home.path().join("staging"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(staging.len(), 1, "{staging:?}");
    fs::remove_dir_all(&staging[0]).unwrap();

    let cmd = env.log()[0].clone();
    assert_eq!(cmd["status"], "pending");
    let out = env.ok(&["recover"]);
    assert_eq!(
        out,
        format!(
            "#{} could not be recovered: staging area missing\n",
            id(&cmd)
        )
    );
    let log = env.log();
    assert_eq!(log.len(), 1, "no change is guessed: {log:?}");
    assert_eq!(log[0]["status"], "recorded");
    assert!(
        log[0]["note"]
            .as_str()
            .unwrap()
            .contains("so the file changes of this command are unknown"),
        "{}",
        log[0]
    );
    assert_eq!(fs::read(env.path("f")).unwrap(), b"after\n");
    assert_eq!(env.ok(&["recover"]), "nothing to recover\n");
}

#[test]
fn a_lock_left_by_a_dead_process_does_not_block_a_run() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f"), "v1\n").unwrap();
    // the data folder and its locks folder, made the way footprints makes them
    env.ok(&["run", "--", "true"]);
    let locks = env.home.path().join("locks");
    let root = env.dir().to_string_lossy().into_owned();

    // a lock held by a live process over the same folder is honoured
    let live = locks.join(format!("{}.lock", std::process::id()));
    fs::write(&live, &root).unwrap();
    let out = env.run(&["run", "--", "sh", "-c", "echo v2 > f"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("another footprints run"));
    assert_eq!(fs::read(env.path("f")).unwrap(), b"v1\n");
    fs::remove_file(&live).unwrap();

    let dead = {
        let mut c = std::process::Command::new("sh")
            .args(["-c", "exit 0"])
            .spawn()
            .unwrap();
        let pid = c.id();
        c.wait().unwrap();
        pid
    };
    let stale = locks.join(format!("{dead}.lock"));
    fs::write(&stale, &root).unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo v2 > f"]);
    assert!(!stale.exists(), "the dead process's lock is cleared");
    let edit = env.find("file_write", &env.path("f"));
    env.ok(&["undo", &id(&edit)]);
    assert_eq!(fs::read(env.path("f")).unwrap(), b"v1\n");
}

#[test]
fn a_same_size_rewrite_inside_one_tick_is_still_recorded() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("f"), "bbbb").unwrap();
    // same size and the old mtime put back, as a fast rewrite inside one tick would leave it
    env.ok(&[
        "run",
        "--",
        "sh",
        "-c",
        "touch -r f ref; printf aaaa > f; touch -r ref f; rm ref",
    ]);
    assert_eq!(fs::read(env.path("f")).unwrap(), b"aaaa");
    let edit = env.find("file_write", &env.path("f"));
    assert_eq!(edit["reversible"], true);
    assert!(
        !env.log()
            .iter()
            .any(|a| a["target"].as_str().is_some_and(|t| t.ends_with("ref"))),
        "a file made and removed inside the run is not recorded"
    );
    env.ok(&["undo", &id(&edit)]);
    assert_eq!(fs::read(env.path("f")).unwrap(), b"bbbb");
}
