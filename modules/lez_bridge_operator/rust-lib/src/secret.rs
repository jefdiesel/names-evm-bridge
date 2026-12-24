//! The password file's guard. Wherever a config names a `password_file` (`configure`, the stored config at load)
//! and before any job opens one ([`open_password_file`]), the file must be a regular file (not a symbolic link),
//! owned by the user the module runs as, and neither readable nor writable by its group or by others. The check
//! looks at the file's metadata only: it never reads the file, and no message carries its contents.

use std::fs::{File, Metadata};
use std::path::Path;

#[cfg(unix)]
extern "C" {
    fn geteuid() -> u32;
}

/// The effective user id of this process.
#[cfg(unix)]
pub fn euid() -> u32 {
    // SAFETY: geteuid takes no argument, cannot fail and touches no memory of ours.
    unsafe { geteuid() }
}

/// Group and other read and write bits: none may be set.
pub const GROUP_OTHER_RW: u32 = 0o066;

fn fix(path: &Path) -> String {
    format!("chmod 600 {}", path.display())
}

/// The rules on `meta` (from `symlink_metadata`, so a link is seen as a link) for a process running as `uid`.
#[cfg(unix)]
pub fn check_metadata(path: &Path, meta: &Metadata, uid: u32) -> Result<(), String> {
    use std::os::unix::fs::MetadataExt;
    let p = path.display();
    let ft = meta.file_type();
    if ft.is_symlink() {
        return Err(format!(
            "password_file {p} is a symbolic link: name the file itself (a regular file of yours: {})",
            fix(path)
        ));
    }
    if !ft.is_file() {
        return Err(format!("password_file {p} is not a regular file: name a regular file of yours ({})", fix(path)));
    }
    if meta.uid() != uid {
        return Err(format!(
            "password_file {p} is owned by uid {}, not by uid {uid} that runs the module: give it to that user \
             (chown), then {}",
            meta.uid(),
            fix(path)
        ));
    }
    let mode = meta.mode() & 0o7777;
    if mode & GROUP_OTHER_RW != 0 {
        return Err(format!(
            "password_file {p} has mode {mode:04o}: its group or others can read or write it; {}",
            fix(path)
        ));
    }
    Ok(())
}

/// Checks the password file at `path` (metadata only; the file is not opened).
#[cfg(unix)]
pub fn check_password_file(path: &Path) -> Result<(), String> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| {
        format!(
            "password_file {}: {e} (create it as a regular file of yours, then {})",
            path.display(),
            fix(path)
        )
    })?;
    check_metadata(path, &meta, euid())
}

/// Opens the password file for a job, after [`check_password_file`]: the file opened must be the file checked
/// (same device and inode), so a file swapped in between is refused too. Nothing is read here.
#[cfg(unix)]
pub fn open_password_file(path: &Path) -> Result<File, String> {
    use std::os::unix::fs::MetadataExt;
    check_password_file(path)?;
    let before = std::fs::symlink_metadata(path).map_err(|e| format!("password_file {}: {e}", path.display()))?;
    let f = File::open(path).map_err(|e| format!("password_file {}: {e}", path.display()))?;
    let opened = f.metadata().map_err(|e| format!("password_file {}: {e}", path.display()))?;
    if (opened.dev(), opened.ino()) != (before.dev(), before.ino()) {
        return Err(format!(
            "password_file {} changed while it was opened: check what replaced it",
            path.display()
        ));
    }
    check_metadata(path, &opened, euid())?;
    Ok(f)
}

#[cfg(not(unix))]
pub fn check_password_file(path: &Path) -> Result<(), String> {
    Err(format!("password_file {}: only checked on Unix systems", path.display()))
}

#[cfg(not(unix))]
pub fn open_password_file(path: &Path) -> Result<File, String> {
    Err(format!("password_file {}: only opened on Unix systems", path.display()))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    fn dir(label: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("lez_op_secret_{label}_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn file(d: &Path, name: &str, mode: u32) -> PathBuf {
        let p = d.join(name);
        std::fs::write(&p, "SECRET_MARKER_8821\n").unwrap();
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(mode)).unwrap();
        p
    }

    #[test]
    fn a_private_regular_file_of_ours_passes_and_nothing_else_does() {
        let d = dir("rules");
        for mode in [0o600, 0o400, 0o200, 0o700] {
            let p = file(&d, &format!("ok{mode:o}"), mode);
            check_password_file(&p).unwrap_or_else(|e| panic!("{mode:o}: {e}"));
        }
        for mode in [0o644, 0o640, 0o604, 0o620, 0o602, 0o666] {
            let p = file(&d, &format!("bad{mode:o}"), mode);
            let e = check_password_file(&p).unwrap_err();
            assert!(e.contains(&format!("chmod 600 {}", p.display())), "{mode:o}: {e}");
            assert!(e.contains(&format!("mode {mode:04o}")), "{mode:o}: {e}");
            assert!(!e.contains("SECRET_MARKER"), "{e}");
        }
        let target = file(&d, "target", 0o600);
        let link = d.join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let e = check_password_file(&link).unwrap_err();
        assert!(e.contains("symbolic link") && e.contains("chmod 600"), "{e}");
        let sub = d.join("a-dir");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::set_permissions(&sub, std::fs::Permissions::from_mode(0o700)).unwrap();
        let e = check_password_file(&sub).unwrap_err();
        assert!(e.contains("not a regular file"), "{e}");
        let e = check_password_file(&d.join("missing")).unwrap_err();
        assert!(e.contains("chmod 600"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn another_users_file_is_refused() {
        let d = dir("owner");
        let p = file(&d, "pw", 0o600);
        let meta = std::fs::symlink_metadata(&p).unwrap();
        check_metadata(&p, &meta, euid()).unwrap();
        let e = check_metadata(&p, &meta, euid().wrapping_add(1)).unwrap_err();
        assert!(e.contains("is owned by uid") && e.contains("chmod 600"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn the_check_never_reads_the_file() {
        // write-only for its owner: a read would fail, the check passes
        let d = dir("noread");
        let p = file(&d, "pw", 0o200);
        check_password_file(&p).unwrap();
        // the open helper opens for reading, so it fails at the open, after the check passed
        let e = open_password_file(&p).unwrap_err();
        assert!(e.contains("ermission denied"), "{e}");
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut s = String::new();
        std::io::Read::read_to_string(&mut open_password_file(&p).unwrap(), &mut s).unwrap();
        assert_eq!(s, "SECRET_MARKER_8821\n");
        let _ = std::fs::remove_dir_all(&d);
    }
}
