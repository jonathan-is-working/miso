//! The companion as a real image in kitty (graphics protocol): drawn over the cells, it is not
//! text, so it cannot be selected or copied, and kitty scrolls it with the scrollback.
//!
//! Used only in kitty itself (`TERM=xterm-kitty` or `KITTY_WINDOW_ID`, not inside tmux or
//! screen, which do not pass the protocol through) and when the terminal reports its size in
//! pixels; otherwise the companion stays block characters.

use base64::Engine;
use ratatui::style::Color;
use std::io::Write;

/// Image id of the companion (one image, replaced at every animation step).
const ID: u32 = 7_301;

/// Pixel size of one cell, when the graphics protocol can be used.
pub fn cell_px() -> Option<(u32, u32)> {
    static OK: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    let ok = *OK.get_or_init(|| {
        if crate::sessions::env_pref("COMPANION_PIXELS").is_some_and(|v| v != "kitty") {
            return false;
        }
        let kitty = std::env::var_os("KITTY_WINDOW_ID").is_some() || std::env::var("TERM").is_ok_and(|t| t == "xterm-kitty");
        kitty
            && std::env::var_os("TMUX").is_none()
            && !std::env::var("TERM").is_ok_and(|t| t.starts_with("screen") || t.starts_with("tmux"))
    });
    if !ok {
        return None;
    }
    // SAFETY: TIOCGWINSZ fills a winsize struct; stdout is the terminal
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } != 0 || ws.ws_col == 0 || ws.ws_row == 0 || ws.ws_xpixel == 0
    {
        return None;
    }
    Some((ws.ws_xpixel as u32 / ws.ws_col as u32, ws.ws_ypixel as u32 / ws.ws_row as u32))
}

fn rgb(c: Color) -> [u8; 3] {
    match c {
        Color::Rgb(r, g, b) => [r, g, b],
        Color::White => [255, 255, 255],
        _ => [200, 200, 200],
    }
}

/// Scale `w × h` pixels (nearest neighbour, crisp) to exactly `cols × rows` cells of `cell`
/// pixels; RGBA, transparent where None.
pub fn rgba(w: usize, h: usize, px: &[Option<Color>], cols: u32, rows: u32, cell: (u32, u32)) -> (u32, u32, Vec<u8>) {
    let (tw, th) = (cols * cell.0, rows * cell.1);
    let mut out = vec![0u8; (tw * th * 4) as usize];
    for y in 0..th {
        let sy = (y as usize * h) / th as usize;
        for x in 0..tw {
            let sx = (x as usize * w) / tw as usize;
            if let Some(c) = px[sy * w + sx] {
                let i = ((y * tw + x) * 4) as usize;
                out[i..i + 3].copy_from_slice(&rgb(c));
                out[i + 3] = 255;
            }
        }
    }
    (tw, th, out)
}

/// Escape sequence placing the image at the cursor over `cols × rows` cells (replacing the
/// previous frame), without moving the cursor.
pub fn place(w: u32, h: u32, data: &[u8], cols: u32, rows: u32) -> Vec<u8> {
    let mut z = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
    let _ = z.write_all(data);
    let packed = z.finish().unwrap_or_default();
    let b64 = base64::engine::general_purpose::STANDARD.encode(packed);
    let mut out = Vec::with_capacity(b64.len() + 256);
    // drop the previous frame (image and placement), then send the new one in 4 KiB chunks
    let _ = write!(out, "\x1b_Ga=d,d=I,i={ID},q=2\x1b\\");
    let chunks: Vec<&[u8]> = b64.as_bytes().chunks(4096).collect();
    for (k, ch) in chunks.iter().enumerate() {
        let more = u8::from(k + 1 < chunks.len());
        if k == 0 {
            let _ = write!(out, "\x1b_Ga=T,f=32,o=z,s={w},v={h},i={ID},c={cols},r={rows},C=1,q=2,m={more};");
        } else {
            let _ = write!(out, "\x1b_Gm={more};");
        }
        out.extend_from_slice(ch);
        out.extend_from_slice(b"\x1b\\");
    }
    out
}

/// Remove the image (when the companion is hidden or replaced by text).
pub fn clear() -> Vec<u8> {
    format!("\x1b_Ga=d,d=I,i={ID},q=2\x1b\\").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scales_and_chunks() {
        let px = vec![Some(Color::Rgb(1, 2, 3)), None, None, Some(Color::Rgb(9, 9, 9))];
        let (w, h, data) = rgba(2, 2, &px, 1, 1, (4, 4));
        assert_eq!((w, h, data.len()), (4, 4, 64));
        assert_eq!(&data[0..4], &[1, 2, 3, 255]);
        assert_eq!(data[3 * 4 + 3], 0, "top right is transparent");
        let seq = place(w, h, &data, 16, 6);
        let s = String::from_utf8(seq).unwrap();
        assert!(s.starts_with("\x1b_Ga=d,d=I,i=7301,q=2\x1b\\\x1b_Ga=T,f=32,o=z,s=4,v=4,i=7301,c=16,r=6,C=1,q=2,m=0;"));
        assert!(s.ends_with("\x1b\\"));
    }
}
