//! the menu bar app undoes through the library and never calls `tighten_umask`, so a folder an
//! undo recreates there must follow the app's own umask, as any folder the app makes does.
//!
//! this file holds exactly one test. The umask belongs to the whole process, so no other test
//! may run beside the one that changes it.

#![cfg(unix)]

use footprints::store::{Action, Kind, Store};
use footprints::undo::{self, UndoOpts};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;

fn mode(p: &Path) -> u32 {
    fs::metadata(p).unwrap().permissions().mode() & 0o7777
}

/// puts the umask back when the test ends, even when it fails.
struct Umask(libc::mode_t);

impl Umask {
    fn set(mask: libc::mode_t) -> Umask {
        // SAFETY: umask only changes this process's file creation mask and cannot fail
        Umask(unsafe { libc::umask(mask) })
    }
}

impl Drop for Umask {
    fn drop(&mut self) {
        // SAFETY: as above
        unsafe { libc::umask(self.0) };
    }
}

/// what the app does in `rows::undo_in`, for a deleted file two missing folders deep. Returns
/// the modes of the two folders the undo made and of a folder made beside them the plain way.
fn app_undo_of_a_delete(root: &Path) -> (u32, u32, u32) {
    let store = Store::open(&root.join("home")).unwrap();
    fs::create_dir(root.join("proj")).unwrap();
    let f = root.join("proj/gone/deeper/kept.txt");
    let mut a = Action::new("tester", "s", Kind::FileDelete, &f.to_string_lossy());
    a.pre_hash = Some(store.blobs.put(b"kept\n").unwrap());
    a.pre_size = Some(5);
    a.pre_mode = Some(0o640);
    a.reversible = true;
    let id = store.insert(&a).unwrap();
    let opts = UndoOpts {
        offer_force: false,
        ..UndoOpts::cli(false)
    };
    undo::undo_one(&store, id, &opts).unwrap();
    assert_eq!(fs::read(&f).unwrap(), b"kept\n", "the bytes came back");
    assert_eq!(mode(&f), 0o640, "a file keeps its recorded mode");
    let plain = root.join("proj/plain");
    fs::create_dir(&plain).unwrap();
    (
        mode(&root.join("proj/gone")),
        mode(&root.join("proj/gone/deeper")),
        mode(&plain),
    )
}

#[test]
fn a_library_undo_recreates_folders_under_the_process_umask() {
    assert_eq!(
        footprints::store::inherited_umask(),
        None,
        "nothing here saved a umask, as nothing in the app does"
    );
    for (mask, want) in [(0o077, 0o700), (0o027, 0o750)] {
        let d = tempfile::tempdir().unwrap();
        let root = footprints::platform::canonical(d.path()).unwrap();
        let _mask = Umask::set(mask);
        let (gone, deeper, plain) = app_undo_of_a_delete(&root);
        assert_eq!(plain, want, "umask {mask:03o}: a folder made the plain way");
        assert_eq!(
            gone, want,
            "umask {mask:03o}: the first folder the undo made"
        );
        assert_eq!(deeper, want, "umask {mask:03o}: the folder inside it");
    }
    assert_eq!(footprints::store::inherited_umask(), None);
}
