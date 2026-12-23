//! The kitty graphics protocol, written by hand: place a PNG in a rectangle of cells.

use base64::Engine;

pub const IMAGE_ID: u32 = 4242;

pub fn is_kitty() -> bool {
    std::env::var("TERM").is_ok_and(|t| t.contains("kitty")) || std::env::var_os("KITTY_WINDOW_ID").is_some()
}

/// Over ssh the terminal cannot read our files: the pixels must travel in the escape sequence.
pub fn is_remote() -> bool {
    std::env::var_os("SSH_CONNECTION").is_some() || std::env::var_os("SSH_TTY").is_some()
}

/// Pixel size of a PNG from its IHDR chunk.
pub fn png_size(path: &std::path::Path) -> Option<(u32, u32)> {
    use std::io::Read;
    let mut b = [0u8; 24];
    std::fs::File::open(path).ok()?.read_exact(&mut b).ok()?;
    if &b[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let be = |i: usize| u32::from_be_bytes([b[i], b[i + 1], b[i + 2], b[i + 3]]);
    Some((be(16), be(20))).filter(|(w, h)| *w > 0 && *h > 0)
}

/// Size of one cell in pixels, from the terminal; a typical 10x20 when it does not say.
pub fn cell_px() -> (u32, u32) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    let ok = unsafe { libc::ioctl(1, libc::TIOCGWINSZ, &mut ws) } == 0;
    if ok && ws.ws_xpixel > 0 && ws.ws_ypixel > 0 && ws.ws_col > 0 && ws.ws_row > 0 {
        (ws.ws_xpixel as u32 / ws.ws_col as u32, ws.ws_ypixel as u32 / ws.ws_row as u32)
    } else {
        (10, 20)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fit {
    Page,
    Width,
}

/// Where and how an image is drawn inside an area of cells.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Placement {
    pub col_off: u16,
    pub cols: u16,
    pub rows: u16,
    /// Source rectangle in image pixels (x, y, w, h) when only part of the image shows.
    pub crop: Option<(u32, u32, u32, u32)>,
    /// How far the image can scroll, in image pixels.
    pub max_scroll: u32,
}

pub fn fit(img: (u32, u32), area: (u16, u16), cell: (u32, u32), mode: Fit, scroll: u32) -> Placement {
    let (iw, ih) = (img.0.max(1) as f64, img.1.max(1) as f64);
    let (aw, ah) = (area.0 as f64 * cell.0 as f64, area.1 as f64 * cell.1 as f64);
    let page = (aw / iw).min(ah / ih);
    let width = aw / iw;
    if mode == Fit::Width && ih * width > ah + 0.5 {
        let vis = (ah / width).floor().max(1.0) as u32;
        let max_scroll = img.1.saturating_sub(vis);
        let y = scroll.min(max_scroll);
        let h = vis.min(img.1 - y);
        let rows = ((h as f64 * width) / cell.1 as f64).round().clamp(1.0, area.1 as f64) as u16;
        return Placement { col_off: 0, cols: area.0, rows, crop: Some((0, y, img.0, h)), max_scroll };
    }
    let s = if mode == Fit::Width { width } else { page };
    let cols = ((iw * s) / cell.0 as f64).round().clamp(1.0, area.0 as f64) as u16;
    let rows = ((ih * s) / cell.1 as f64).round().clamp(1.0, area.1 as f64) as u16;
    Placement { col_off: (area.0 - cols) / 2, cols, rows, crop: None, max_scroll: 0 }
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

/// Escape sequences placing `png` at the cursor, `p.cols` x `p.rows` cells large, without moving it.
pub fn place(png: &std::path::Path, p: &Placement, remote: bool) -> std::io::Result<String> {
    let mut ctl = format!("a=T,f=100,i={IMAGE_ID},q=2,c={},r={},C=1", p.cols, p.rows);
    if let Some((x, y, w, h)) = p.crop {
        ctl += &format!(",x={x},y={y},w={w},h={h}");
    }
    payload(&ctl, png, remote)
}

/// One graphics command with the file of a PNG: its path, or (remote) its pixels in chunks.
fn payload(ctl: &str, png: &std::path::Path, remote: bool) -> std::io::Result<String> {
    if !remote {
        let abs = std::fs::canonicalize(png)?;
        return Ok(format!("\x1b_G{ctl},t=f;{}\x1b\\", b64(abs.as_os_str().as_encoded_bytes())));
    }
    let data = b64(&std::fs::read(png)?);
    let chunks: Vec<&[u8]> = data.as_bytes().chunks(4096).collect();
    let mut out = String::new();
    for (i, c) in chunks.iter().enumerate() {
        let more = u8::from(i + 1 < chunks.len());
        let head = if i == 0 { format!("{ctl},t=d,m={more}") } else { format!("q=2,m={more}") };
        out += &format!("\x1b_G{head};{}\x1b\\", std::str::from_utf8(c).unwrap_or(""));
    }
    Ok(out)
}

/// After `place` of the first frame: the other frames of an animation, then the loop (forever).
/// `frames` are the PNG files with their delay in milliseconds, the first one being the placed one.
pub fn animate(frames: &[(std::path::PathBuf, u32)], remote: bool) -> std::io::Result<String> {
    let Some((first, rest)) = frames.split_first() else { return Ok(String::new()) };
    let mut out = String::new();
    for (png, ms) in rest {
        out += &payload(&format!("a=f,i={IMAGE_ID},f=100,z={ms},q=2"), png, remote)?;
    }
    // the root frame gets its own delay, then the animation runs in a loop
    out += &format!("\x1b_Ga=a,i={IMAGE_ID},r=1,z={},q=2\x1b\\", first.1);
    out += &format!("\x1b_Ga=a,i={IMAGE_ID},s=3,v=1,q=2\x1b\\");
    Ok(out)
}

pub fn delete() -> String {
    format!("\x1b_Ga=d,d=I,i={IMAGE_ID},q=2\x1b\\")
}

/// OSC 52: put text on the system clipboard.
pub fn clipboard(text: &str) -> String {
    format!("\x1b]52;c;{}\x07", b64(text.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fit_page_keeps_the_ratio_and_centres() {
        // 1000x2000 image in 80x24 cells of 10x20: height bound, scale .24 -> 24x24 cells
        let p = fit((1000, 2000), (80, 24), (10, 20), Fit::Page, 0);
        assert_eq!((p.rows, p.cols), (24, 24));
        assert_eq!(p.col_off, 28);
        assert_eq!(p.crop, None);
    }

    #[test]
    fn fit_width_crops_and_scrolls() {
        // area 800x480 px, image 1000x2000 -> scale .8, 600 source px visible
        let p = fit((1000, 2000), (80, 24), (10, 20), Fit::Width, 0);
        assert_eq!((p.cols, p.rows, p.col_off), (80, 24, 0));
        assert_eq!(p.crop, Some((0, 0, 1000, 600)));
        assert_eq!(p.max_scroll, 1400);
        let p = fit((1000, 2000), (80, 24), (10, 20), Fit::Width, 99_999);
        assert_eq!(p.crop, Some((0, 1400, 1000, 600)));
        // a short image needs no scrolling
        let p = fit((1000, 200), (80, 24), (10, 20), Fit::Width, 5);
        assert_eq!((p.crop, p.max_scroll), (None, 0));
    }

    #[test]
    fn local_placement_sends_the_path_and_remote_sends_chunks() {
        let d = crate::view::kind::tmp("kitty");
        let f = d.join("a.png");
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend((0..9000u32).map(|i| i as u8));
        std::fs::write(&f, &bytes).unwrap();
        let p = Placement { col_off: 0, cols: 10, rows: 5, crop: Some((0, 10, 20, 30)), max_scroll: 0 };
        let s = place(&f, &p, false).unwrap();
        assert!(s.starts_with("\x1b_Ga=T,f=100,i=4242,q=2,c=10,r=5,C=1,x=0,y=10,w=20,h=30,t=f;"));
        assert!(s.ends_with("\x1b\\"));
        let r = place(&f, &p, true).unwrap();
        assert!(r.contains("t=d,m=1;") && r.contains("q=2,m=0;"));
        assert!(r.matches("\x1b_G").count() >= 3);
    }

    #[test]
    fn an_animation_sends_the_other_frames_then_loops() {
        let d = crate::view::kind::tmp("anim");
        let frames: Vec<_> = (0..3).map(|i| (d.join(format!("{i}.png")), 40 + i)).collect();
        frames.iter().for_each(|(p, _)| std::fs::write(p, b"x").unwrap());
        let s = animate(&frames, false).unwrap();
        assert_eq!(s.matches("a=f,i=4242,f=100,").count(), 2);
        assert!(s.contains("z=41,q=2,t=f;") && s.contains("z=42,q=2,t=f;") && !s.contains("z=40,q=2,t=f"));
        assert!(s.contains("a=a,i=4242,r=1,z=40") && s.ends_with("a=a,i=4242,s=3,v=1,q=2\x1b\\"));
        assert_eq!(animate(&[], false).unwrap(), "");
    }

    #[test]
    fn reads_png_dimensions() {
        let d = crate::view::kind::tmp("pngsize");
        let f = d.join("a.png");
        let mut b = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        b.extend(300u32.to_be_bytes());
        b.extend(200u32.to_be_bytes());
        std::fs::write(&f, b).unwrap();
        assert_eq!(png_size(&f), Some((300, 200)));
    }

    #[test]
    fn clipboard_is_osc52() {
        assert_eq!(clipboard("hi"), "\x1b]52;c;aGk=\x07");
    }
}
