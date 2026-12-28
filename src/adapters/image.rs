//! Images of a message, ready for an agent: read once when the message arrives (a pasted file in
//! `/tmp` may be gone by the time the turn runs), checked against what the agents accept, and
//! kept as a copy that only Miso owns, so that no agent needs more access than it has.

use base64::Engine;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// What the APIs accept per image (the strictest: Anthropic's 5 MB, as base64 4/3 larger).
pub const MAX_BYTES: usize = 3_700_000;
/// Read from disk or a data URL at most this much before refusing.
const MAX_READ: u64 = 40_000_000;

#[derive(Debug, Clone)]
pub struct Image {
    /// `image/png`, `image/jpeg`, `image/gif` or `image/webp`.
    pub mime: &'static str,
    pub bytes: Arc<Vec<u8>>,
    /// A copy of the file in Miso's own folder: what `codex -i` and `localImage` items name.
    pub path: PathBuf,
}

impl Image {
    /// The content block of Anthropic's messages API (and of claude's stream-json input).
    pub fn claude_block(&self) -> Value {
        json!({"type": "image", "source": {"type": "base64", "media_type": self.mime,
            "data": base64::engine::general_purpose::STANDARD.encode(self.bytes.as_slice())}})
    }

    /// The `localImage` item of `codex app-server` input.
    pub fn local_item(&self) -> Value {
        json!({"type": "localImage", "path": self.path.display().to_string()})
    }
}

/// The text of an `input` array: its text items.
pub fn text_of(input: &[Value]) -> String {
    input.iter().filter(|i| i["type"] == "text").filter_map(|i| i["text"].as_str()).collect::<Vec<_>>().join("\n")
}

/// The image format of the first bytes, if one the agents accept.
pub fn sniff(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() > 12 && &b[..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn ext(mime: &str) -> &'static str {
    match mime {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/gif" => "gif",
        _ => "webp",
    }
}

/// ImageMagick, when installed: converts what the agents do not read and shrinks what is too big.
fn magick(bytes: &[u8], args: &[&str], out: &str) -> Option<Vec<u8>> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let exe = ["magick", "convert"]
        .into_iter()
        .find(|e| Command::new(e).arg("-version").stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success()))?;
    let mut c =
        Command::new(exe).arg("-").args(args).arg(out).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().ok()?;
    let mut stdin = c.stdin.take()?;
    let data = bytes.to_vec();
    let w = std::thread::spawn(move || {
        let _ = stdin.write_all(&data);
    });
    let o = c.wait_with_output().ok()?;
    let _ = w.join();
    (o.status.success() && !o.stdout.is_empty()).then_some(o.stdout)
}

/// One image made ready: format checked (converted when it can be), size brought under the
/// limit (shrunk when it can be). The error says what to do about it.
pub fn prepare(raw: Vec<u8>, name: &str, dir: &Path) -> Result<Image, String> {
    let mut bytes = raw;
    let mut mime = sniff(&bytes);
    if mime.is_none() {
        bytes = magick(&bytes, &[], "png:-").ok_or_else(|| {
            format!("{name}: not a PNG, JPEG, GIF or WebP image, and it could not be converted (install ImageMagick or save it as PNG)")
        })?;
        mime = sniff(&bytes);
    }
    let mut mime = mime.ok_or_else(|| format!("{name}: unreadable image"))?;
    if bytes.len() > MAX_BYTES {
        let small = magick(&bytes, &["-resize", "3000x3000>", "-quality", "85"], "jpeg:-").filter(|b| b.len() <= MAX_BYTES);
        match small {
            Some(b) => {
                bytes = b;
                mime = "image/jpeg";
            }
            None => {
                return Err(format!(
                    "{name}: {:.1} MB is over the {:.1} MB an image may be and could not be shrunk (resize it and send it again)",
                    bytes.len() as f64 / 1e6,
                    MAX_BYTES as f64 / 1e6
                ))
            }
        }
    }
    crate::private::dir(dir).map_err(|e| format!("{name}: {e}"))?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let path = dir.join(format!("{stamp:x}-{}.{}", bytes.len(), ext(mime)));
    crate::private::create(&path).and_then(|mut f| std::io::Write::write_all(&mut f, &bytes)).map_err(|e| format!("{name}: {e}"))?;
    Ok(Image { mime, bytes: Arc::new(bytes), path })
}

/// Decodes `data:image/png;base64,...`.
fn data_url(url: &str) -> Result<Vec<u8>, String> {
    let (head, body) = url.split_once(',').ok_or("a malformed data URL")?;
    if !head.contains(";base64") {
        return Err("only base64 data URLs are read".into());
    }
    base64::engine::general_purpose::STANDARD.decode(body.trim()).map_err(|e| format!("a malformed data URL ({e})"))
}

/// Writes the image of a data URL into `dir`, named after its content (the same picture is kept
/// once), readable by the user only. None when it is no data URL, no image, or cannot be written.
pub fn store_data_url(url: &str, dir: &Path) -> Option<PathBuf> {
    let bytes = url.starts_with("data:").then(|| data_url(url).ok()).flatten()?;
    let mime = sniff(&bytes)?;
    // FNV-1a and the size: a name, not a checksum
    let key = bytes.iter().fold(0xcbf29ce484222325u64, |h, b| (h ^ u64::from(*b)).wrapping_mul(0x100000001b3));
    let path = dir.join(format!("{key:016x}-{}.{}", bytes.len(), ext(mime)));
    if path.exists() {
        return Some(path);
    }
    crate::private::dir(dir).ok()?;
    crate::private::write_via(&path.with_extension("tmp"), &path, &bytes).ok()?;
    Some(path)
}

/// Miso's copies of images, deleted when this goes: once the turn that uses them is over, or when
/// it does not start.
#[derive(Debug, Default)]
pub struct Copies(Vec<PathBuf>);

impl Copies {
    pub fn of(images: &[Image]) -> Copies {
        Copies(images.iter().map(|i| i.path.clone()).collect())
    }

    pub fn add(&mut self, mut other: Copies) {
        self.0.append(&mut other.0);
    }
}

impl Drop for Copies {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = std::fs::remove_file(p);
        }
    }
}

/// The images of an `input` array (`localImage` paths, `image` data URLs), each made ready, and the
/// reasons for the ones that cannot be: an image missing, too large, of a format nobody reads, a
/// remote URL (never fetched by Miso).
pub fn collect(input: &[Value], dir: &Path) -> (Vec<Image>, Vec<String>) {
    let (mut ok, mut bad) = (vec![], vec![]);
    for i in input {
        let made = match i["type"].as_str() {
            Some("localImage") => {
                let p = i["path"].as_str().unwrap_or("");
                let name = Path::new(p).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.to_string());
                match std::fs::metadata(p) {
                    Err(_) => Err(format!("{name}: the file is gone (it was deleted before the turn started)")),
                    Ok(m) if m.len() > MAX_READ => Err(format!("{name}: {:.0} MB is too large", m.len() as f64 / 1e6)),
                    Ok(_) => std::fs::read(p).map_err(|e| format!("{name}: {e}")).and_then(|b| prepare(b, &name, dir)),
                }
            }
            Some("image") => {
                let url = i["image_url"].as_str().or_else(|| i["url"].as_str()).unwrap_or("");
                if url.starts_with("data:") {
                    data_url(url).map_err(|e| format!("image: {e}")).and_then(|b| prepare(b, "pasted image", dir))
                } else {
                    Err(format!(
                        "image: {} is a remote address, which Miso does not fetch (attach the file itself)",
                        crate::adapters::short(url, 60)
                    ))
                }
            }
            _ => continue,
        };
        match made {
            Ok(img) => ok.push(img),
            Err(e) => bad.push(e),
        }
    }
    (ok, bad)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("miso-img-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn the_formats_the_agents_read_are_recognised_by_their_first_bytes() {
        assert_eq!(sniff(PNG), Some("image/png"));
        assert_eq!(sniff(&[0xff, 0xd8, 0xff, 0xe0]), Some("image/jpeg"));
        assert_eq!(sniff(b"GIF89a.."), Some("image/gif"));
        assert_eq!(sniff(b"RIFF\0\0\0\0WEBPVP8 "), Some("image/webp"));
        assert_eq!(sniff(b"BM......"), None);
    }

    #[test]
    fn a_local_file_and_a_data_url_become_images_and_a_missing_file_says_so() {
        let d = dir("collect");
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join("a.png");
        std::fs::write(&f, PNG).unwrap();
        let url = format!("data:image/png;base64,{}", base64::engine::general_purpose::STANDARD.encode(PNG));
        let input = vec![
            json!({"type": "text", "text": "look"}),
            json!({"type": "localImage", "path": f.display().to_string()}),
            json!({"type": "image", "image_url": url}),
            json!({"type": "localImage", "path": d.join("gone.png").display().to_string()}),
            json!({"type": "image", "image_url": "https://example.com/x.png"}),
        ];
        let (ok, bad) = collect(&input, &d.join("own"));
        assert_eq!(ok.len(), 2);
        assert!(ok.iter().all(|i| i.mime == "image/png" && i.path.starts_with(d.join("own")) && i.path.exists()));
        assert_eq!(bad.len(), 2, "{bad:?}");
        assert!(bad[0].contains("gone.png") && bad[0].contains("deleted"), "{bad:?}");
        assert!(bad[1].contains("remote address"), "{bad:?}");
        assert_eq!(text_of(&input), "look");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn a_block_for_claude_carries_the_bytes_as_base64() {
        let d = dir("block");
        let img = prepare(PNG.to_vec(), "x.png", &d).unwrap();
        let b = img.claude_block();
        assert_eq!(b["source"]["media_type"], "image/png");
        assert_eq!(b["source"]["data"], base64::engine::general_purpose::STANDARD.encode(PNG));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_image_over_the_limit_is_shrunk_or_refused_clearly() {
        let d = dir("big");
        // a PNG header followed by noise: not decodable, so it cannot be shrunk
        let mut big = PNG.to_vec();
        big.extend(std::iter::repeat_n(7u8, MAX_BYTES + 10));
        let e = prepare(big, "huge.png", &d).unwrap_err();
        assert!(e.contains("huge.png") && e.contains("MB"), "{e}");
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn an_unknown_format_is_converted_or_refused_clearly() {
        let d = dir("fmt");
        // a BMP of 1x1 pixel
        let bmp = b"BM:\0\0\0\0\0\0\0\x36\0\0\0\x28\0\0\0\x01\0\0\0\x01\0\0\0\x01\0\x18\0\0\0\0\0\x04\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\xff\0\0\0".to_vec();
        match prepare(bmp, "p.bmp", &d) {
            Ok(i) => assert_eq!(i.mime, "image/png"),
            Err(e) => assert!(e.contains("p.bmp") && e.contains("PNG"), "{e}"),
        }
        let _ = std::fs::remove_dir_all(&d);
    }
}
