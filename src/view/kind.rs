//! What a path is, and how `path:N` / `path#L12` targets are split.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Pdf,
    /// Already a PNG: the terminal can show it as is.
    Png,
    /// Any other picture (JPEG, GIF, WebP, SVG, HEIC...): converted to PNG first.
    Image,
    Markdown,
    /// Delimited text; the byte is the separator.
    Csv(u8),
    Text,
    Dir,
    Binary,
}

const IMAGE_EXT: &[&str] =
    &["jpg", "jpeg", "gif", "webp", "svg", "bmp", "tif", "tiff", "heic", "heif", "avif", "ico", "jxl", "svgz", "qoi"];

pub fn detect(path: &Path) -> Kind {
    if path.is_dir() {
        return Kind::Dir;
    }
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase).unwrap_or_default();
    match ext.as_str() {
        "pdf" => return Kind::Pdf,
        "png" => return Kind::Png,
        "md" | "markdown" | "mdx" => return Kind::Markdown,
        "csv" => return Kind::Csv(b','),
        "tsv" | "tab" => return Kind::Csv(b'\t'),
        e if IMAGE_EXT.contains(&e) => return Kind::Image,
        _ => {}
    }
    sniff(path)
}

fn sniff(path: &Path) -> Kind {
    use std::io::Read;
    let mut buf = [0u8; 8192];
    let n = std::fs::File::open(path).and_then(|mut f| f.read(&mut buf)).unwrap_or(0);
    let head = &buf[..n];
    if head.starts_with(b"%PDF") {
        Kind::Pdf
    } else if head.starts_with(b"\x89PNG\r\n\x1a\n") {
        Kind::Png
    } else if head.starts_with(b"\xff\xd8\xff")
        || head.starts_with(b"GIF8")
        || (head.starts_with(b"RIFF") && head.get(8..12) == Some(b"WEBP"))
    {
        Kind::Image
    } else if head.contains(&0) {
        Kind::Binary
    } else {
        Kind::Text
    }
}

/// `path`, `path:12`, `path#12`, `path#L12` and `file:///path#L12`. A path that exists as written
/// wins over a suffix reading, so a file really named `a:1` still opens.
pub fn split_target(s: &str) -> (PathBuf, Option<usize>) {
    let s = s.strip_prefix("file://").unwrap_or(s);
    if Path::new(s).exists() {
        return (PathBuf::from(s), None);
    }
    if let Some((p, frag)) = s.rsplit_once('#') {
        if let Ok(n) = frag.trim_start_matches(['L', 'l']).parse::<usize>() {
            return (PathBuf::from(p), Some(n));
        }
    }
    if let Some((p, n)) = s.rsplit_once(':') {
        if let Ok(n) = n.parse::<usize>() {
            return (PathBuf::from(p), Some(n));
        }
    }
    (PathBuf::from(s), None)
}

/// A test double for an external program. A script that was just written can fail to start with
/// "text file busy" while another test thread forks, so wait until it runs.
#[cfg(test)]
pub fn fake_tool(dir: &Path, name: &str, body: &str) -> std::ffi::OsString {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n[ \"$1\" = --probe ] && exit 0\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..200 {
        if std::process::Command::new(&p).arg("--probe").status().is_ok() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(5));
    }
    p.into()
}

#[cfg(test)]
pub fn tmp(name: &str) -> std::path::PathBuf {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let d = std::env::temp_dir().join(format!("miso-view-{}-{}-{name}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_by_extension_and_content() {
        let d = tmp("kind");
        let w = |n: &str, c: &[u8]| {
            std::fs::write(d.join(n), c).unwrap();
            detect(&d.join(n))
        };
        assert_eq!(w("a.PDF", b"x"), Kind::Pdf);
        assert_eq!(w("a.png", b"x"), Kind::Png);
        assert_eq!(w("a.svg", b"<svg/>"), Kind::Image);
        assert_eq!(w("a.md", b"# t"), Kind::Markdown);
        assert_eq!(w("a.csv", b"a,b"), Kind::Csv(b','));
        assert_eq!(w("a.tsv", b"a\tb"), Kind::Csv(b'\t'));
        assert_eq!(w("noext", b"%PDF-1.4"), Kind::Pdf);
        assert_eq!(w("pic", b"\x89PNG\r\n\x1a\nrest"), Kind::Png);
        assert_eq!(w("pic2", b"GIF89a.."), Kind::Image);
        assert_eq!(w("bin", b"ab\0cd"), Kind::Binary);
        assert_eq!(w("main.rs", b"fn main() {}"), Kind::Text);
        assert_eq!(detect(&d), Kind::Dir);
    }

    #[test]
    fn splits_line_suffixes() {
        assert_eq!(split_target("/no/such/a.rs:42"), (PathBuf::from("/no/such/a.rs"), Some(42)));
        assert_eq!(split_target("file:///no/such/a.rs#L7"), (PathBuf::from("/no/such/a.rs"), Some(7)));
        assert_eq!(split_target("/no/such/a.rs#9"), (PathBuf::from("/no/such/a.rs"), Some(9)));
        assert_eq!(split_target("/no/such/a.rs"), (PathBuf::from("/no/such/a.rs"), None));
        let d = tmp("split");
        let odd = d.join("a:1");
        std::fs::write(&odd, "x").unwrap();
        assert_eq!(split_target(odd.to_str().unwrap()), (odd, None));
    }
}
