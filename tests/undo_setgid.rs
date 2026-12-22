//! Linux gives a folder made inside a set-group-ID folder that bit as well, so files made in
//! it keep the shared group. A folder an undo recreates there must keep the bit, as a folder
//! made by a shell `mkdir` does. Other systems do not hand the bit down, so this is Linux only.

#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

#[test]
fn a_recreated_folder_keeps_the_set_group_id_bit_it_inherits() {
    let root = tempfile::tempdir().unwrap();
    let base = footprints::platform::canonical(root.path()).unwrap();
    let (home, user, work) = (base.join("home"), base.join("user"), base.join("work"));
    let shared = work.join("shared");
    fs::create_dir_all(shared.join("gone")).unwrap();
    fs::create_dir(&user).unwrap();
    fs::set_permissions(&shared, fs::Permissions::from_mode(0o2775)).unwrap();
    if mode(&shared) & 0o2000 == 0 {
        // this file system or account cannot set the bit, so there is nothing to inherit
        return;
    }
    fs::write(shared.join("gone/kept.txt"), "kept\n").unwrap();
    let footprints = |args: &[&str], umask: &str| {
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!("umask {umask} && exec \"$0\" \"$@\""))
            .arg(env!("CARGO_BIN_EXE_footprints"))
            .args(args)
            .env("FOOTPRINTS_HOME", &home)
            .env("FOOTPRINTS_TRASH_DIR", base.join("trash"))
            .env("HOME", &user)
            .env("USERPROFILE", &user)
            .env("NO_COLOR", "1")
            .current_dir(&work)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "footprints {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    footprints(
        &[
            "run",
            "--session",
            "s",
            "--",
            "sh",
            "-c",
            "rm -rf shared/gone",
        ],
        "022",
    );
    let log: serde_json::Value =
        serde_json::from_str(&footprints(&["log", "--all", "--json"], "022")).unwrap();
    let deleted = log
        .as_array()
        .unwrap()
        .iter()
        .find(|a| a["kind"] == "file_delete")
        .expect("the delete was recorded")["id"]
        .as_i64()
        .unwrap();
    // a folder made by the shell under the same umask, to compare with
    let out = Command::new("sh")
        .arg("-c")
        .arg("umask 022 && mkdir shared/by-shell")
        .current_dir(&work)
        .output()
        .unwrap();
    assert!(out.status.success());
    footprints(&["undo", &deleted.to_string()], "022");
    assert_eq!(fs::read(shared.join("gone/kept.txt")).unwrap(), b"kept\n");
    assert_eq!(mode(&shared.join("by-shell")), 0o2755);
    assert_eq!(
        mode(&shared.join("gone")),
        0o2755,
        "the folder the undo made lost the bit a shell mkdir keeps"
    );
}
