//! PDF pages and image conversion through `pdftoppm` / `pdfinfo` / `magick`, cached by file.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::UNIX_EPOCH;

/// External programs, replaceable in tests.
#[derive(Clone)]
pub struct Tools {
    pub pdftoppm: OsString,
    pub pdfinfo: OsString,
    pub magick: OsString,
    pub pdftotext: OsString,
}

impl Default for Tools {
    fn default() -> Self {
        Tools { pdftoppm: "pdftoppm".into(), pdfinfo: "pdfinfo".into(), magick: "magick".into(), pdftotext: "pdftotext".into() }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scale {
    Dpi(u32),
    /// Output width in pixels, height keeps the ratio.
    Width(u32),
}

impl Scale {
    fn tag(self) -> String {
        match self {
            Scale::Dpi(d) => format!("r{d}"),
            Scale::Width(w) => format!("w{w}"),
        }
    }
}

fn fnv1a(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf29ce484222325, |h, b| (h ^ *b as u64).wrapping_mul(0x100000001b3))
}

/// Stable key of a file: its absolute path, modification time and size.
pub fn cache_key(path: &Path) -> Result<String, String> {
    let abs = std::fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let md = std::fs::metadata(&abs).map_err(|e| format!("{}: {e}", abs.display()))?;
    let mtime = md.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_nanos()).unwrap_or(0);
    Ok(key_of(&abs, mtime, md.len()))
}

pub fn key_of(abs: &Path, mtime_nanos: u128, size: u64) -> String {
    let s = format!("{}\0{mtime_nanos}\0{size}", abs.display());
    format!("{:016x}", fnv1a(s.as_bytes()))
}

/// Arguments of one `pdftoppm` call rendering one page to `<prefix>.png`.
pub fn pdftoppm_args(pdf: &Path, page: u32, scale: Scale, prefix: &Path) -> Vec<OsString> {
    let mut a: Vec<OsString> =
        vec!["-png".into(), "-singlefile".into(), "-f".into(), page.to_string().into(), "-l".into(), page.to_string().into()];
    match scale {
        Scale::Dpi(d) => a.extend(["-r".into(), d.to_string().into()]),
        Scale::Width(w) => a.extend(["-scale-to-x".into(), w.to_string().into(), "-scale-to-y".into(), "-1".into()]),
    }
    a.push(pdf.into());
    a.push(prefix.into());
    a
}

/// `<dir>/<stem>-<key>-p<page>-<scale>.png`
pub fn page_png(dir: &Path, stem: &str, key: &str, page: u32, scale: Scale) -> PathBuf {
    dir.join(format!("{stem}-{}-p{page}-{}.png", &key[..8], scale.tag()))
}

pub fn page_count(tools: &Tools, pdf: &Path) -> Result<u32, String> {
    let out = Command::new(&tools.pdfinfo).arg(pdf).output().map_err(|e| format!("pdfinfo: {e} (install poppler)"))?;
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .find_map(|l| l.strip_prefix("Pages:").and_then(|n| n.trim().parse().ok()))
        .ok_or_else(|| format!("cannot read the page count of {}", pdf.display()))
}

/// The text of one page, layout kept (`pdftotext -f N -l N -layout`).
pub fn page_text(tools: &Tools, pdf: &Path, page: u32) -> Result<String, String> {
    let out = Command::new(&tools.pdftotext)
        .args(["-f", &page.to_string(), "-l", &page.to_string(), "-layout"])
        .arg(pdf)
        .arg("-")
        .output()
        .map_err(|e| format!("pdftotext: {e} (install poppler)"))?;
    if !out.status.success() {
        return Err(format!("pdftotext failed on page {page}: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Render one page into `out` unless a file newer than the PDF is already there.
pub fn render_page(tools: &Tools, pdf: &Path, page: u32, scale: Scale, out: &Path) -> Result<(), String> {
    if fresh(out, pdf) {
        return Ok(());
    }
    if let Some(d) = out.parent() {
        std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
    }
    let prefix = out.with_extension("");
    let st = Command::new(&tools.pdftoppm)
        .args(pdftoppm_args(pdf, page, scale, &prefix))
        .stdout(std::process::Stdio::null())
        .output()
        .map_err(|e| format!("pdftoppm: {e} (install poppler)"))?;
    if !st.status.success() || !out.is_file() {
        return Err(format!("pdftoppm failed on page {page}: {}", String::from_utf8_lossy(&st.stderr).trim()));
    }
    Ok(())
}

fn fresh(out: &Path, src: &Path) -> bool {
    let m = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    matches!((m(out), m(src)), (Some(o), Some(s)) if o >= s)
}

/// `miso view --export-pages`: one absolute PNG path per page.
pub fn export_pages(
    tools: &Tools,
    pdf: &Path,
    dir: &Path,
    first: Option<u32>,
    last: Option<u32>,
    width: Option<u32>,
) -> Result<Vec<PathBuf>, String> {
    let total = page_count(tools, pdf)?;
    let first = first.unwrap_or(1).max(1);
    let last = last.unwrap_or(total).min(total);
    if first > last {
        return Err(format!("no page {first} in {} ({total} pages)", pdf.display()));
    }
    let scale = width.map(Scale::Width).unwrap_or(Scale::Dpi(110));
    let key = cache_key(pdf)?;
    let stem = pdf.file_stem().and_then(|s| s.to_str()).unwrap_or("page");
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let dir = std::fs::canonicalize(dir).map_err(|e| e.to_string())?;
    (first..=last)
        .map(|p| {
            let out = page_png(&dir, stem, &key, p, scale);
            render_page(tools, pdf, p, scale, &out).map(|_| out)
        })
        .collect()
}

/// The first pages of `first..=last` (at most `max`) of a PDF an agent read, for the transcript.
/// Each PNG is named after the document and has a `<png>.source` beside it (the page, then the
/// path of the PDF), so that its caption can point at the document.
pub fn preview_pages(tools: &Tools, pdf: &Path, dir: &Path, first: u32, last: Option<u32>, max: u32) -> Result<Vec<PathBuf>, String> {
    let total = page_count(tools, pdf)?;
    let first = first.max(1);
    let last = last.unwrap_or(total).min(total).min(first.saturating_add(max.saturating_sub(1)));
    if first > last {
        return Err(format!("no page {first} in {} ({total} pages)", pdf.display()));
    }
    let abs = std::fs::canonicalize(pdf).map_err(|e| format!("{}: {e}", pdf.display()))?;
    let dir = dir.join(cache_key(pdf)?);
    let name = abs.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| "document.pdf".into());
    (first..=last)
        .map(|p| {
            let out = dir.join(format!("{name}-page-{p}.png"));
            render_page(tools, &abs, p, Scale::Dpi(110), &out)?;
            let source = dir.join(format!("{name}-page-{p}.png.source"));
            std::fs::write(&source, format!("{p}\n{}", abs.display())).map_err(|e| format!("{}: {e}", source.display()))?;
            Ok(out)
        })
        .collect()
}

/// Convert any picture `magick` reads to a PNG (first frame) in `dir`; returns the PNG path.
pub fn convert_image(tools: &Tools, src: &Path, dir: &Path) -> Result<PathBuf, String> {
    let key = cache_key(src)?;
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("image");
    std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let out = std::fs::canonicalize(dir).map_err(|e| e.to_string())?.join(format!("{stem}-{}.png", &key[..8]));
    if fresh(&out, src) {
        return Ok(out);
    }
    let mut input = src.as_os_str().to_owned();
    input.push("[0]");
    let r = Command::new(&tools.magick)
        .arg("-background")
        .arg("none")
        .arg(&input)
        .arg("-auto-orient")
        .arg(&out)
        .output()
        .map_err(|e| format!("magick: {e} (install ImageMagick)"))?;
    if !r.status.success() || !out.is_file() {
        return Err(format!("cannot convert {}: {}", src.display(), String::from_utf8_lossy(&r.stderr).trim()));
    }
    Ok(out)
}

/// The most frames of a GIF played (a longer one shows its first frame only).
const MAX_FRAMES: usize = 300;

/// The frames of an animated GIF as PNG files with their delay in milliseconds: `magick -coalesce`
/// and `magick identify -format %T`. None when the picture has a single frame, too many, or
/// anything fails (the caller keeps the first frame).
pub fn gif_frames(tools: &Tools, src: &Path, dir: &Path) -> Option<Vec<(PathBuf, u32)>> {
    let key = cache_key(src).ok()?;
    let dir = dir.join(format!("gif-{}", &key[..8]));
    std::fs::create_dir_all(&dir).ok()?;
    let dir = std::fs::canonicalize(&dir).ok()?;
    let ident = Command::new(&tools.magick).arg("identify").arg("-format").arg("%T\\n").arg(src).output().ok()?;
    let delays: Vec<u32> = String::from_utf8_lossy(&ident.stdout)
        .lines()
        .filter_map(|l| l.trim().parse::<u32>().ok())
        .map(|cs| if cs == 0 { 100 } else { cs * 10 })
        .collect();
    if !ident.status.success() || delays.len() < 2 || delays.len() > MAX_FRAMES {
        return None;
    }
    let frame = |i: usize| dir.join(format!("f-{i:04}.png"));
    if !(0..delays.len()).all(|i| fresh(&frame(i), src)) {
        let r = Command::new(&tools.magick)
            .arg("-background")
            .arg("none")
            .arg(src)
            .arg("-coalesce")
            .arg(dir.join("f-%04d.png"))
            .output()
            .ok()?;
        if !r.status.success() || !(0..delays.len()).all(|i| frame(i).is_file()) {
            return None;
        }
    }
    Some(delays.iter().enumerate().map(|(i, d)| (frame(i), *d)).collect())
}

/// Oldest entries a cache may keep, and the total size it may grow to.
pub const CACHE_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(14 * 24 * 3600);
pub const CACHE_MAX_BYTES: u64 = 500 * 1024 * 1024;

fn collect_files(dir: &Path, out: &mut Vec<(PathBuf, std::time::SystemTime, u64)>) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        let Ok(m) = std::fs::symlink_metadata(e.path()) else { continue };
        if m.is_dir() {
            collect_files(&e.path(), out);
        } else if m.is_file() {
            out.push((e.path(), m.modified().unwrap_or(UNIX_EPOCH), m.len()));
        }
    }
}

fn remove_empty_dirs(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for e in rd.flatten() {
        if std::fs::symlink_metadata(e.path()).is_ok_and(|m| m.is_dir()) {
            remove_empty_dirs(&e.path());
            let _ = std::fs::remove_dir(e.path());
        }
    }
}

/// Prune the page/GIF cache: drop files older than `max_age`, then the oldest ones until the
/// total is at most `max_bytes`. Only ever touches files under `root`.
pub fn prune_cache(root: &Path, max_age: std::time::Duration, max_bytes: u64) {
    let mut files = Vec::new();
    collect_files(root, &mut files);
    let now = std::time::SystemTime::now();
    files.retain(|(p, t, _)| {
        let old = now.duration_since(*t).is_ok_and(|a| a > max_age);
        !(old && std::fs::remove_file(p).is_ok())
    });
    files.sort_by_key(|(_, t, _)| *t);
    let mut total: u64 = files.iter().map(|f| f.2).sum();
    for (p, _, n) in &files {
        if total <= max_bytes {
            break;
        }
        if std::fs::remove_file(p).is_ok() {
            total -= n;
        }
    }
    remove_empty_dirs(root);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::kind::tmp;

    use crate::view::kind::fake_tool as fake;

    #[test]
    fn prune_drops_old_files_then_the_oldest_over_budget() {
        let d = tmp("prune");
        let age = |days: u64| std::time::SystemTime::now() - std::time::Duration::from_secs(days * 24 * 3600);
        let put = |name: &str, bytes: usize, days: u64| {
            let p = d.join(name);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, vec![0u8; bytes]).unwrap();
            std::fs::File::options().write(true).open(&p).unwrap().set_modified(age(days)).unwrap();
            p
        };
        let stale = put("images/stale.png", 10, 20);
        let old = put("gif-a/f-0000.png", 100, 5);
        let mid = put("b.png", 100, 3);
        let new = put("c.png", 100, 1);
        prune_cache(&d, CACHE_MAX_AGE, 250);
        assert!(!stale.exists() && !old.exists(), "stale by age, then oldest over budget");
        assert!(mid.exists() && new.exists());
        assert!(!d.join("images").exists() && !d.join("gif-a").exists(), "empty folders go too");
        prune_cache(&d, CACHE_MAX_AGE, CACHE_MAX_BYTES);
        assert!(mid.exists() && new.exists());
    }

    #[test]
    fn builds_pdftoppm_commands() {
        let a = pdftoppm_args(Path::new("/x/a.pdf"), 3, Scale::Dpi(150), Path::new("/o/p"));
        let a: Vec<_> = a.iter().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(a, ["-png", "-singlefile", "-f", "3", "-l", "3", "-r", "150", "/x/a.pdf", "/o/p"]);
        let a = pdftoppm_args(Path::new("a.pdf"), 1, Scale::Width(800), Path::new("p"));
        let a: Vec<_> = a.iter().map(|s| s.to_str().unwrap()).collect();
        assert_eq!(&a[6..10], ["-scale-to-x", "800", "-scale-to-y", "-1"]);
    }

    #[test]
    fn cache_key_follows_path_mtime_and_size() {
        let p = Path::new("/a/b.pdf");
        let k = key_of(p, 1, 10);
        assert_eq!(k, key_of(p, 1, 10));
        assert_ne!(k, key_of(p, 2, 10));
        assert_ne!(k, key_of(p, 1, 11));
        assert_ne!(k, key_of(Path::new("/a/c.pdf"), 1, 10));
        assert_eq!(k.len(), 16);
    }

    #[test]
    fn exports_pages_with_fake_tools_and_reuses_the_cache() {
        let d = tmp("export");
        let log = d.join("calls.log");
        let tools = Tools {
            pdfinfo: fake(&d, "pdfinfo", "echo 'Pages:          3'"),
            pdftoppm: fake(&d, "pdftoppm", &format!("echo \"$@\" >> {}\nfor last; do :; done\nprintf png > \"$last.png\"", log.display())),
            magick: "magick".into(),
            ..Tools::default()
        };
        let pdf = d.join("doc.pdf");
        std::fs::write(&pdf, "%PDF").unwrap();
        let out = d.join("out");
        let r = export_pages(&tools, &pdf, &out, Some(2), None, Some(640)).unwrap();
        assert_eq!(r.len(), 2);
        assert!(r.iter().all(|p| p.is_absolute() && p.is_file()));
        assert!(r[0].to_str().unwrap().contains("-p2-w640.png"));
        let calls = std::fs::read_to_string(&log).unwrap();
        assert_eq!(calls.lines().count(), 2);
        assert!(calls.contains("-scale-to-x 640"));
        export_pages(&tools, &pdf, &out, Some(2), None, Some(640)).unwrap();
        assert_eq!(std::fs::read_to_string(&log).unwrap().lines().count(), 2, "second export hits the cache");
        assert!(export_pages(&tools, &pdf, &out, Some(5), None, None).is_err());
    }

    #[test]
    fn page_text_asks_pdftotext_for_that_page_only() {
        let d = tmp("pagetext");
        let tools = Tools { pdftotext: fake(&d, "pdftotext", "echo \"$@\""), ..Tools::default() };
        let t = page_text(&tools, Path::new("/x/a.pdf"), 7).unwrap();
        assert_eq!(t.trim(), "-f 7 -l 7 -layout /x/a.pdf -");
    }

    #[test]
    fn gif_frames_come_from_coalesce_with_their_delays() {
        let d = tmp("gif");
        // identify: delays 0 and 5 and 20 hundredths; convert: three frames named by the pattern
        let body = "if [ \"$1\" = identify ]; then printf '0\\n5\\n20\\n'; exit 0; fi\nfor last; do :; done\nfor i in 0000 0001 0002; do printf png > \"$(dirname \"$last\")/f-$i.png\"; done";
        let tools = Tools { magick: fake(&d, "magick", body), ..Tools::default() };
        let src = d.join("a.gif");
        std::fs::write(&src, "GIF89a").unwrap();
        let f = gif_frames(&tools, &src, &d.join("o")).unwrap();
        assert_eq!(f.iter().map(|x| x.1).collect::<Vec<_>>(), [100, 50, 200]);
        assert!(f.iter().all(|(p, _)| p.is_absolute() && p.is_file()));
        // a single frame is not an animation
        let one = Tools { magick: fake(&d, "magick1", "printf '7\\n'"), ..Tools::default() };
        assert!(gif_frames(&one, &src, &d.join("o1")).is_none());
    }

    #[test]
    fn converts_images_with_magick() {
        let d = tmp("convert");
        let tools = Tools { magick: fake(&d, "magick", "for last; do :; done\nprintf png > \"$last\""), ..Tools::default() };
        let src = d.join("pic.svg");
        std::fs::write(&src, "<svg/>").unwrap();
        let p = convert_image(&tools, &src, &d.join("o")).unwrap();
        assert!(p.is_file() && p.extension().unwrap() == "png");
    }
}
