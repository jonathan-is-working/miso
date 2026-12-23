//! What a path is, and how `path:N` / `path#L12` targets are split.

use std::path::Path;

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
}
