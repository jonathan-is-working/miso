//! Files only their owner can read: conversations, logs and pictures say what the user works on.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{Result, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

const DIR: u32 = 0o700;
const FILE: u32 = 0o600;

/// Creates a folder (and the missing ones above it), and closes it if it was open.
pub fn dir(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(DIR).create(path)?;
    close(path, DIR)
}

/// An empty file, whatever was there before.
pub fn create(path: &Path) -> Result<File> {
    open(path, OpenOptions::new().write(true).truncate(true))
}

/// A file to add to.
pub fn append(path: &Path) -> Result<File> {
    open(path, OpenOptions::new().append(true))
}

/// Writes a file whole or not at all, through `tmp`.
pub fn write_via(tmp: &Path, path: &Path, body: &[u8]) -> Result<()> {
    let done = create(tmp).and_then(|mut f| f.write_all(body)).and_then(|()| std::fs::rename(tmp, path));
    if done.is_err() {
        let _ = std::fs::remove_file(tmp);
    }
    done
}

/// Closes a folder and all it holds, written before these files were private. Links are not
/// followed.
pub fn tighten(path: &Path) {
    let _ = close(path, DIR);
    for e in std::fs::read_dir(path).into_iter().flatten().flatten() {
        match e.file_type() {
            Ok(t) if t.is_dir() => tighten(&e.path()),
            Ok(t) if t.is_file() => drop(close(&e.path(), FILE)),
            _ => {}
        }
    }
}

/// A file that was there keeps its own mode when it is opened: it is closed then.
fn open(path: &Path, how: &mut OpenOptions) -> Result<File> {
    let f = how.create(true).mode(FILE).open(path)?;
    if f.metadata()?.permissions().mode() & 0o777 != FILE {
        f.set_permissions(Permissions::from_mode(FILE))?;
    }
    Ok(f)
}

fn close(path: &Path, mode: u32) -> Result<()> {
    if std::fs::symlink_metadata(path)?.permissions().mode() & 0o777 != mode {
        std::fs::set_permissions(path, Permissions::from_mode(mode))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn what_is_written_is_private_and_what_was_there_becomes_so() {
        let d = std::env::temp_dir().join(format!("miso-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        dir(&d.join("a/b")).unwrap();
        append(&d.join("a/log")).unwrap().write_all(b"1").unwrap();
        write_via(&d.join("a/t"), &d.join("a/f"), b"x").unwrap();
        assert_eq!([mode(&d.join("a")), mode(&d.join("a/b")), mode(&d.join("a/log")), mode(&d.join("a/f"))], [0o700, 0o700, 0o600, 0o600]);
        assert!(!d.join("a/t").exists());
        // left open by an earlier version
        let open = |p: &Path, m| std::fs::set_permissions(p, Permissions::from_mode(m)).unwrap();
        open(&d.join("a/log"), 0o644);
        append(&d.join("a/log")).unwrap().write_all(b"2").unwrap();
        assert_eq!((mode(&d.join("a/log")), std::fs::read(d.join("a/log")).unwrap()), (0o600, b"12".to_vec()));
        let outside = std::env::temp_dir().join(format!("miso-private-out-{}", std::process::id()));
        std::fs::write(&outside, "x").unwrap();
        open(&outside, 0o644);
        std::os::unix::fs::symlink(&outside, d.join("a/link")).unwrap();
        open(&d.join("a/f"), 0o644);
        open(&d.join("a/b"), 0o755);
        tighten(&d);
        assert_eq!([mode(&d.join("a/f")), mode(&d.join("a/b")), mode(&outside)], [0o600, 0o700, 0o644]);
        let _ = std::fs::remove_dir_all(&d);
        let _ = std::fs::remove_file(&outside);
    }
}
