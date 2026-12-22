//! the settings file and folders `footprints install` creates are the user's own, not
//! footprints' data, so they get the modes the user's shell would give them. Each case runs the
//! binary through a child shell that sets the umask first, as a person's shell has it set.

#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct T {
    _root: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    data: PathBuf,
}

impl T {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = footprints::platform::canonical(root.path()).unwrap();
        let (home, work, data) = (base.join("home"), base.join("work"), base.join("data"));
        for d in [&home, &work, &data] {
            fs::create_dir(d).unwrap();
        }
        T {
            _root: root,
            home,
            work,
            data,
        }
    }

    /// `footprints install <args>` started from a shell whose umask is `umask`.
    fn install(&self, umask: &str, args: &[&str]) -> Output {
        let out = Command::new("sh")
            .arg("-c")
            .arg(format!("umask {umask} && exec \"$0\" \"$@\""))
            .arg(env!("CARGO_BIN_EXE_footprints"))
            .arg("install")
            .args(args)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("FOOTPRINTS_HOME", &self.data)
            .env("FOOTPRINTS_TRASH_DIR", self.data.join("trash"))
            .env("NO_COLOR", "1")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("GEMINI_CLI_HOME")
            .current_dir(&self.work)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "umask {umask}, install {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }
}

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

#[test]
fn a_new_settings_file_and_the_folders_made_for_it_follow_the_umask() {
    for (umask, folder, file) in [
        ("022", 0o755, 0o644),
        ("077", 0o700, 0o600),
        ("027", 0o750, 0o640),
        // the only mask here that lets more through than 0755 and 0644, so fixed modes
        // narrowed by the umask would fail it
        ("002", 0o775, 0o664),
    ] {
        let t = T::new();
        // at user level, where ~/.claude does not exist yet
        t.install(umask, &["claude-code", "--yes"]);
        let dir = t.home.join(".claude");
        assert_eq!(mode(&dir), folder, "umask {umask}: ~/.claude");
        assert_eq!(
            mode(&dir.join("settings.json")),
            file,
            "umask {umask}: ~/.claude/settings.json"
        );
        assert_eq!(
            fs::read_to_string(dir.join("settings.json")).unwrap(),
            footprints::CLAUDE_CODE_SETTINGS
        );
        assert_eq!(names(&dir), ["settings.json"], "no temporary file is left");
        // at project level
        t.install(umask, &["cursor", "--project", "--yes"]);
        let dir = t.work.join(".cursor");
        assert_eq!(mode(&dir), folder, "umask {umask}: .cursor");
        assert_eq!(
            mode(&dir.join("hooks.json")),
            file,
            "umask {umask}: hooks.json"
        );
        // a named file two missing folders deep: every folder made on the way gets the mode
        let deep = t.work.join("a/b/hooks.json");
        t.install(umask, &["codex", "--file", deep.to_str().unwrap(), "--yes"]);
        assert_eq!(mode(&t.work.join("a")), folder, "umask {umask}: a");
        assert_eq!(mode(&t.work.join("a/b")), folder, "umask {umask}: a/b");
        assert_eq!(mode(&deep), file, "umask {umask}: a/b/hooks.json");
    }
}

#[test]
fn an_existing_file_its_folder_and_the_backup_keep_the_modes_they_had() {
    for umask in ["022", "077"] {
        let t = T::new();
        let dir = t.work.join("conf");
        fs::create_dir(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o710)).unwrap();
        let f = dir.join("settings.json");
        let body = b"{\n  \"a\": 1\n}\n";
        fs::write(&f, body).unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o640)).unwrap();
        t.install(
            umask,
            &["claude-code", "--file", f.to_str().unwrap(), "--yes"],
        );
        assert_eq!(mode(&dir), 0o710, "umask {umask}: the folder");
        assert_eq!(mode(&f), 0o640, "umask {umask}: the settings file");
        assert_ne!(fs::read(&f).unwrap(), body, "the hooks were written");
        let backups: Vec<String> = names(&dir)
            .into_iter()
            .filter(|n| n.contains(".footprints-backup-"))
            .collect();
        assert_eq!(backups.len(), 1, "{backups:?}");
        let backup = dir.join(&backups[0]);
        assert_eq!(mode(&backup), 0o640, "umask {umask}: the backup");
        assert_eq!(fs::read(&backup).unwrap(), body);
        assert_eq!(names(&dir).len(), 2, "no temporary file is left");
    }
}
