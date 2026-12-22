//! Pixel art of the companion (spec: `companion.md`, reference: `Sproutbot Pixel Art Frames.png`):
//! Miso, a little screen robot with a sprout on its head. The earlier pets (Wisp, Penguin,
//! Slime) are archived in `archive/companions/`.
//!
//! Every frame takes 16 columns × 6 rows, drawn at the best resolution the terminal offers:
//! - **octants** (Unicode 16 `BLOCK OCTANT-…`, 2 × 4 pixels per cell): 32 × 24 pixels, square
//!   (a cell is about twice as tall as wide). Kitty draws these characters itself; chosen
//!   automatically in kitty;
//! - **half blocks** (`▀ ▄ █`, 1 × 2 pixels per cell): 16 × 12 pixels, everywhere else.
//!
//! `MISO_COMPANION_PIXELS=octant|half` (or the older `MISO_COMPANION_PIXELS`) forces one. Each resolution has its own base art (below),
//! and each state's frames come from it by a few
//! deterministic transforms (shift, squash, face, satellites): every frame has the same size.
//!
//! Each pixel has a class (body, sprout, face, blush, satellite) coloured from the theme
//! palette, so the companion follows `/theme`. In octant mode a cell can show two colours
//! (glyph and background), which keeps the face sharp next to the body.

use crate::theme as th;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

/// Footprint of a frame, in terminal cells.
pub const COLS: usize = 16;
pub const ROWS: usize = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pet {
    Sprout,
}

impl Pet {
    pub fn name(self) -> &'static str {
        "miso"
    }
    pub fn label(self) -> &'static str {
        "Miso"
    }
    /// The archived pets (wisp, penguin, slime) and `hop` fall back to Miso.
    pub fn parse(s: &str) -> Option<Pet> {
        matches!(s, "miso" | "sprout" | "sproutbot").then_some(Pet::Sprout)
    }
    pub fn blurb(self) -> &'static str {
        "a little screen robot with a sprout on its head"
    }
    /// Colour of each pixel class (from the theme palette). The face and the motion strokes
    /// take the working agent's colour: the screen shows who is at work.
    fn colour(self, class: u8, spark: Option<Color>) -> Color {
        match class {
            SAT => spark.unwrap_or(th::muted()),
            HI => spark.unwrap_or(th::text()),
            ACC => th::ok(),
            BLUSH => th::due(),
            _ => th::text(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Idle,
    Thinking,
    Working,
    Success,
    Error,
    Sleeping,
}

/// Pixels per cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Res {
    /// 1 × 2 (`▀ ▄ █`)
    Half,
    /// 2 × 4 (Unicode 16 octants)
    Octant,
}

impl Res {
    /// Octants in kitty (it draws them itself), half blocks elsewhere; `SR_COMPANION_PIXELS`
    /// forces one.
    pub fn detect() -> Res {
        static RES: std::sync::OnceLock<Res> = std::sync::OnceLock::new();
        *RES.get_or_init(Res::probe)
    }
    fn probe() -> Res {
        match crate::sessions::env_pref("COMPANION_PIXELS").and_then(|v| v.into_string().ok()).as_deref() {
            Some("octant") => return Res::Octant,
            Some("half") => return Res::Half,
            _ => {}
        }
        let kitty = std::env::var_os("KITTY_WINDOW_ID").is_some() || std::env::var("TERM").is_ok_and(|t| t == "xterm-kitty");
        if kitty {
            Res::Octant
        } else {
            Res::Half
        }
    }
    fn cell(self) -> (usize, usize) {
        match self {
            Res::Half => (1, 2),
            Res::Octant => (2, 4),
        }
    }
}

// pixel classes
const EMPTY: u8 = 0;
/// body or outline
const BODY: u8 = 1;
/// satellite: motion strokes, sleep marks
const SAT: u8 = 2;
/// accent: the sprout (leaves and stem)
const ACC: u8 = 3;
/// the face on the screen
const HI: u8 = 5;
const BLUSH: u8 = 6;

/// When a cell holds more colours than it can show, the most telling one wins.
fn priority(v: u8) -> u8 {
    match v {
        BODY => 6,
        HI => 5,
        ACC => 4,
        BLUSH => 3,
        SAT => 2,
        _ => 0,
    }
}

#[derive(Clone)]
struct Canvas {
    w: usize,
    h: usize,
    px: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Pen {
    Set(u8),
    /// a satellite, only on empty pixels
    Sat,
}

impl Canvas {
    fn art(rows: &[&str]) -> Canvas {
        let (w, h) = (rows[0].len(), rows.len());
        let mut c = Canvas { w, h, px: vec![EMPTY; w * h] };
        for (y, r) in rows.iter().enumerate() {
            for (x, ch) in r.chars().enumerate() {
                c.px[y * w + x] = match ch {
                    '#' => BODY,
                    '+' => ACC,
                    '@' => HI,
                    _ => EMPTY,
                };
            }
        }
        c
    }
    fn get(&self, x: i32, y: i32) -> u8 {
        if (0..self.w as i32).contains(&x) && (0..self.h as i32).contains(&y) {
            self.px[y as usize * self.w + x as usize]
        } else {
            EMPTY
        }
    }
    fn set(&mut self, x: i32, y: i32, v: u8) {
        if (0..self.w as i32).contains(&x) && (0..self.h as i32).contains(&y) {
            self.px[y as usize * self.w + x as usize] = v;
        }
    }
    fn stamp(&mut self, x: i32, y: i32, pat: &[&str], pen: Pen) {
        for (dy, row) in pat.iter().enumerate() {
            for (dx, ch) in row.chars().enumerate() {
                if ch != '#' {
                    continue;
                }
                let (xx, yy) = (x + dx as i32, y + dy as i32);
                match pen {
                    Pen::Set(v) => self.set(xx, yy, v),
                    Pen::Sat => {
                        if self.get(xx, yy) == EMPTY {
                            self.set(xx, yy, SAT)
                        }
                    }
                }
            }
        }
    }
    /// Stamp `pat` at `x` and its mirror image on the other side of the vertical axis.
    fn stamp_pair(&mut self, x: i32, y: i32, pat: &[&str], pen: Pen) {
        self.stamp(x, y, pat, pen);
        let w = pat[0].len() as i32;
        let mirrored: Vec<String> = pat.iter().map(|r| r.chars().rev().collect()).collect();
        let m: Vec<&str> = mirrored.iter().map(|s| s.as_str()).collect();
        self.stamp(self.w as i32 - x - w, y, &m, pen);
    }
    fn shift(&self, dx: i32, dy: i32) -> Canvas {
        let mut o = Canvas { w: self.w, h: self.h, px: vec![EMPTY; self.px.len()] };
        for y in 0..self.h as i32 {
            for x in 0..self.w as i32 {
                o.set(x, y, self.get(x - dx, y - dy));
            }
        }
        o
    }
    /// Shift only rows `[from, to)` horizontally (flame tips, head tilt).
    fn shift_rows(&mut self, from: usize, to: usize, dx: i32) {
        let src = self.clone();
        for y in from..to.min(self.h) {
            for x in 0..self.w as i32 {
                self.set(x, y as i32, src.get(x - dx, y as i32));
            }
        }
    }
    /// Squash: the rows above `floor` move down by `n` pixels; where they land, the pixels
    /// already there stay.
    fn squash(&self, floor: usize, n: usize) -> Canvas {
        let mut o = self.clone();
        for y in (0..floor).rev() {
            for x in 0..self.w as i32 {
                let v = if y >= n { self.get(x, (y - n) as i32) } else { EMPTY };
                o.set(x, y as i32, v);
            }
        }
        for y in floor.saturating_sub(n)..floor {
            for x in 0..self.w as i32 {
                let keep = self.get(x, y as i32);
                if keep != EMPTY && o.get(x, y as i32) == EMPTY {
                    o.set(x, y as i32, keep);
                }
            }
        }
        o
    }
}
#[derive(Clone, Copy, PartialEq)]
enum Face {
    Open,
    Blink,
    Happy,
    Sad,
    /// looking up at its sprout, left then right
    Look(i32),
    /// working: a straight mouth
    Focus,
}

fn face_for(state: State, f: usize) -> Face {
    match state {
        State::Idle if f % 4 == 3 => Face::Blink,
        State::Idle => Face::Open,
        State::Thinking => Face::Look([0, 1, 1, 0][f % 4]),
        State::Working => Face::Focus,
        State::Success => Face::Happy,
        State::Error => Face::Sad,
        State::Sleeping => Face::Blink,
    }
}

/// Number of frames of each state's loop (3 to 5, spec; 2 while asleep).
pub fn frames(_pet: Pet, state: State) -> usize {
    match state {
        State::Sleeping => 2,
        State::Error => 3,
        _ => 4,
    }
}

// ── art, after `Sproutbot Pixel Art Frames.png` ('#' body, '+' sprout), no face ──
//
// A little TV-like robot seen slightly from its left: a side panel with a slot, a big dark
// screen, two feet, and a sprout on its head. The screen is left empty (transparent): the
// face is drawn on it in each frame.

const SPROUT: [&str; 12] = [
    "....++...++.....",
    ".....+++++......",
    "..#####+####....",
    ".####.......#...",
    ".#.##.......#...",
    ".#.##.......#...",
    ".#.##.......#...",
    ".#.##.......#...",
    ".#.##.......#...",
    ".####.......#...",
    "..##########....",
    "...##....##.....",
];

const SPROUT_HI: [&str; 24] = [
    ".........++++...++++............",
    ".........+++++.+++++............",
    "..........++++.++++.............",
    "...........+++++++..............",
    "..............+.................",
    "..............+.................",
    "..............+.................",
    ".......######.+..#####..........",
    ".....##..##############.........",
    "....####.##############.........",
    "....######............##........",
    "....#####..............#........",
    "....#.###..............#........",
    "....#..##..............#........",
    "....#..##..............#........",
    "....#..##..............#........",
    "....#####..............#........",
    "....#####..............#........",
    "....#####.............##........",
    ".....#####............##........",
    "......#################.........",
    "................................",
    ".........###......###...........",
    ".........###......###...........",
];

/// Rows of the sprout's leaves (above the stem), and the row between the body and its feet.
fn leaves(hi: bool) -> usize {
    if hi {
        4
    } else {
        2
    }
}
fn waist(hi: bool) -> usize {
    if hi {
        21
    } else {
        10
    }
}

/// The face on the screen (eyes, mouth, blush).
fn face(c: &mut Canvas, face: Face, hi: bool) {
    let pen = Pen::Set(HI);
    if hi {
        // eyes at x 12 and 18 (2 × 3), mouth centred on x 15.5
        let (eye, ey, mouth, mx, my): (&[&str], i32, &[&str], i32, i32) = match face {
            Face::Open => (&["##", "##", "##"], 12, &["#..#", ".##."], 14, 16),
            Face::Blink => (&["##"], 14, &["#..#", ".##."], 14, 16),
            Face::Happy => (&[".##.", "#..#"], 12, &["#....#", ".####."], 13, 16),
            Face::Sad => (&["##", "##"], 13, &[".##.", "#..#"], 14, 16),
            Face::Look(_) => (&["##", "##"], 12, &["##"], 15, 17),
            Face::Focus => (&["##", "##", "##"], 12, &["####"], 14, 17),
        };
        let dx = match face {
            Face::Happy => -1,
            Face::Look(d) => d,
            _ => 0,
        };
        c.stamp(12 + dx, ey, eye, pen);
        c.stamp(18 + dx, ey, eye, pen);
        c.stamp(mx, my, mouth, pen);
        if face == Face::Happy {
            c.stamp(10, 15, &["##"], Pen::Set(BLUSH));
            c.stamp(20, 15, &["##"], Pen::Set(BLUSH));
        }
    } else {
        // the screen is rows 3–9: eyes on rows 4–5 and mouth on rows 7–8 keep an empty pixel
        // from the body all around (the face has the body's colour)
        let (ey, eye, mouth, my): (i32, &[&str], &[&str], i32) = match face {
            Face::Open => (4, &["#", "#"], &["#.#", ".#."], 7),
            Face::Focus => (4, &["#", "#"], &["###"], 8),
            Face::Blink => (5, &["#"], &["#.#", ".#."], 7),
            Face::Happy => (4, &["#"], &["###", ".#."], 7),
            Face::Sad => (5, &["#"], &[".#.", "#.#"], 7),
            // pondering, eyes up: no mouth
            Face::Look(_) => (4, &["#"], &[], 7),
        };
        c.stamp(6, ey, eye, pen);
        c.stamp(10, ey, eye, pen);
        c.stamp(7, my, mouth, pen);
    }
}

/// Motion strokes fanning out from the top right of its head (as in the reference).
fn strokes(c: &mut Canvas, which: &[usize], both_sides: bool, hi: bool) {
    let all: [(i32, i32, &[&str]); 3] = if hi {
        [(25, 0, &["#.", "#.", ".#"]), (27, 4, &["##..", "..##"]), (27, 8, &["####"])]
    } else {
        [(13, 0, &["#"]), (14, 2, &["#"]), (14, 4, &["#"])]
    };
    for &i in which {
        let (x, y, pat) = all[i];
        if both_sides && hi {
            c.stamp_pair(x, y, pat, Pen::Sat);
        } else {
            c.stamp(x, y, pat, Pen::Sat);
        }
    }
}

// ── frames ──

fn sprout(state: State, f: usize, hi: bool) -> Canvas {
    let mut c = Canvas::art(if hi { &SPROUT_HI } else { &SPROUT });
    let (leaf, waist) = (leaves(hi), waist(hi));
    // the sprout sways, or droops when sad or asleep
    match state {
        State::Idle => c.shift_rows(0, leaf, [0, 0, 1, 0][f % 4]),
        State::Thinking => c.shift_rows(0, leaf, [0, 1, 0, -1][f % 4]),
        State::Success => c.shift_rows(0, leaf, [1, -1][f % 2]),
        State::Error | State::Sleeping => c = c.squash(leaf + 1, 1),
        State::Working => {}
    }
    face(&mut c, face_for(state, f), hi);
    // the body breathes, bounces, leans or shakes
    // (the half-block art has no room to squash, and moving it by half a cell would put the
    // face and the body in the same cells: only its sprout nods)
    let breathe = |c: Canvas| if hi { c.squash(waist, 1) } else { c.squash(leaf + 1, 1) };
    match state {
        State::Idle if f % 4 == 2 => c = breathe(c),
        State::Sleeping if hi && f % 2 == 1 => c = breathe(c),
        State::Success if f % 2 == 1 => c = breathe(c),
        State::Error if hi => c = breathe(c).shift([0, 1, -1][f % 3], 0),
        State::Error => c = c.shift([0, 1, -1][f % 3], 0),
        State::Working if f.is_multiple_of(2) => {
            // leaning right, as in the reference's third frame: a shear of the upper half
            if hi {
                c.shift_rows(0, 7, 2);
                c.shift_rows(7, 12, 1);
            } else {
                c.shift_rows(0, 3, 1);
            }
        }
        _ => {}
    }
    match state {
        State::Working => strokes(&mut c, [&[0, 1][..], &[1, 2][..], &[0, 2][..], &[1][..]][f % 4], false, hi),
        State::Success => strokes(&mut c, [&[0, 1, 2][..], &[1][..]][f % 2], true, hi),
        State::Sleeping => {
            let (x, y) = if hi { (26 + f as i32 % 2, 3 - f as i32 % 2 * 2) } else { (14, 1 - f as i32 % 2) };
            let z: &[&str] = if hi { &["####", "..#.", ".#..", "####"] } else { &["#"] };
            c.stamp(x, y, z, Pen::Sat);
        }
        _ => {}
    }
    c
}

fn canvas(pet: Pet, state: State, f: usize, res: Res) -> Canvas {
    match pet {
        Pet::Sprout => sprout(state, f, res == Res::Octant),
    }
}

/// Octant character of an 8-bit mask (bit k = pixel k+1: 1 2 / 3 4 / 5 6 / 7 8). The
/// patterns that Unicode already had (blank, halves, quadrants, quarters…) are not octants.
const OCTANTS: [char; 256] = [
    '\u{20}',
    '\u{1CEA8}',
    '\u{1CEAB}',
    '\u{1FB82}',
    '\u{1CD00}',
    '\u{2598}',
    '\u{1CD01}',
    '\u{1CD02}',
    '\u{1CD03}',
    '\u{1CD04}',
    '\u{259D}',
    '\u{1CD05}',
    '\u{1CD06}',
    '\u{1CD07}',
    '\u{1CD08}',
    '\u{2580}',
    '\u{1CD09}',
    '\u{1CD0A}',
    '\u{1CD0B}',
    '\u{1CD0C}',
    '\u{1FBE6}',
    '\u{1CD0D}',
    '\u{1CD0E}',
    '\u{1CD0F}',
    '\u{1CD10}',
    '\u{1CD11}',
    '\u{1CD12}',
    '\u{1CD13}',
    '\u{1CD14}',
    '\u{1CD15}',
    '\u{1CD16}',
    '\u{1CD17}',
    '\u{1CD18}',
    '\u{1CD19}',
    '\u{1CD1A}',
    '\u{1CD1B}',
    '\u{1CD1C}',
    '\u{1CD1D}',
    '\u{1CD1E}',
    '\u{1CD1F}',
    '\u{1FBE7}',
    '\u{1CD20}',
    '\u{1CD21}',
    '\u{1CD22}',
    '\u{1CD23}',
    '\u{1CD24}',
    '\u{1CD25}',
    '\u{1CD26}',
    '\u{1CD27}',
    '\u{1CD28}',
    '\u{1CD29}',
    '\u{1CD2A}',
    '\u{1CD2B}',
    '\u{1CD2C}',
    '\u{1CD2D}',
    '\u{1CD2E}',
    '\u{1CD2F}',
    '\u{1CD30}',
    '\u{1CD31}',
    '\u{1CD32}',
    '\u{1CD33}',
    '\u{1CD34}',
    '\u{1CD35}',
    '\u{1FB85}',
    '\u{1CEA3}',
    '\u{1CD36}',
    '\u{1CD37}',
    '\u{1CD38}',
    '\u{1CD39}',
    '\u{1CD3A}',
    '\u{1CD3B}',
    '\u{1CD3C}',
    '\u{1CD3D}',
    '\u{1CD3E}',
    '\u{1CD3F}',
    '\u{1CD40}',
    '\u{1CD41}',
    '\u{1CD42}',
    '\u{1CD43}',
    '\u{1CD44}',
    '\u{2596}',
    '\u{1CD45}',
    '\u{1CD46}',
    '\u{1CD47}',
    '\u{1CD48}',
    '\u{258C}',
    '\u{1CD49}',
    '\u{1CD4A}',
    '\u{1CD4B}',
    '\u{1CD4C}',
    '\u{259E}',
    '\u{1CD4D}',
    '\u{1CD4E}',
    '\u{1CD4F}',
    '\u{1CD50}',
    '\u{259B}',
    '\u{1CD51}',
    '\u{1CD52}',
    '\u{1CD53}',
    '\u{1CD54}',
    '\u{1CD55}',
    '\u{1CD56}',
    '\u{1CD57}',
    '\u{1CD58}',
    '\u{1CD59}',
    '\u{1CD5A}',
    '\u{1CD5B}',
    '\u{1CD5C}',
    '\u{1CD5D}',
    '\u{1CD5E}',
    '\u{1CD5F}',
    '\u{1CD60}',
    '\u{1CD61}',
    '\u{1CD62}',
    '\u{1CD63}',
    '\u{1CD64}',
    '\u{1CD65}',
    '\u{1CD66}',
    '\u{1CD67}',
    '\u{1CD68}',
    '\u{1CD69}',
    '\u{1CD6A}',
    '\u{1CD6B}',
    '\u{1CD6C}',
    '\u{1CD6D}',
    '\u{1CD6E}',
    '\u{1CD6F}',
    '\u{1CD70}',
    '\u{1CEA0}',
    '\u{1CD71}',
    '\u{1CD72}',
    '\u{1CD73}',
    '\u{1CD74}',
    '\u{1CD75}',
    '\u{1CD76}',
    '\u{1CD77}',
    '\u{1CD78}',
    '\u{1CD79}',
    '\u{1CD7A}',
    '\u{1CD7B}',
    '\u{1CD7C}',
    '\u{1CD7D}',
    '\u{1CD7E}',
    '\u{1CD7F}',
    '\u{1CD80}',
    '\u{1CD81}',
    '\u{1CD82}',
    '\u{1CD83}',
    '\u{1CD84}',
    '\u{1CD85}',
    '\u{1CD86}',
    '\u{1CD87}',
    '\u{1CD88}',
    '\u{1CD89}',
    '\u{1CD8A}',
    '\u{1CD8B}',
    '\u{1CD8C}',
    '\u{1CD8D}',
    '\u{1CD8E}',
    '\u{1CD8F}',
    '\u{2597}',
    '\u{1CD90}',
    '\u{1CD91}',
    '\u{1CD92}',
    '\u{1CD93}',
    '\u{259A}',
    '\u{1CD94}',
    '\u{1CD95}',
    '\u{1CD96}',
    '\u{1CD97}',
    '\u{2590}',
    '\u{1CD98}',
    '\u{1CD99}',
    '\u{1CD9A}',
    '\u{1CD9B}',
    '\u{259C}',
    '\u{1CD9C}',
    '\u{1CD9D}',
    '\u{1CD9E}',
    '\u{1CD9F}',
    '\u{1CDA0}',
    '\u{1CDA1}',
    '\u{1CDA2}',
    '\u{1CDA3}',
    '\u{1CDA4}',
    '\u{1CDA5}',
    '\u{1CDA6}',
    '\u{1CDA7}',
    '\u{1CDA8}',
    '\u{1CDA9}',
    '\u{1CDAA}',
    '\u{1CDAB}',
    '\u{2582}',
    '\u{1CDAC}',
    '\u{1CDAD}',
    '\u{1CDAE}',
    '\u{1CDAF}',
    '\u{1CDB0}',
    '\u{1CDB1}',
    '\u{1CDB2}',
    '\u{1CDB3}',
    '\u{1CDB4}',
    '\u{1CDB5}',
    '\u{1CDB6}',
    '\u{1CDB7}',
    '\u{1CDB8}',
    '\u{1CDB9}',
    '\u{1CDBA}',
    '\u{1CDBB}',
    '\u{1CDBC}',
    '\u{1CDBD}',
    '\u{1CDBE}',
    '\u{1CDBF}',
    '\u{1CDC0}',
    '\u{1CDC1}',
    '\u{1CDC2}',
    '\u{1CDC3}',
    '\u{1CDC4}',
    '\u{1CDC5}',
    '\u{1CDC6}',
    '\u{1CDC7}',
    '\u{1CDC8}',
    '\u{1CDC9}',
    '\u{1CDCA}',
    '\u{1CDCB}',
    '\u{1CDCC}',
    '\u{1CDCD}',
    '\u{1CDCE}',
    '\u{1CDCF}',
    '\u{1CDD0}',
    '\u{1CDD1}',
    '\u{1CDD2}',
    '\u{1CDD3}',
    '\u{1CDD4}',
    '\u{1CDD5}',
    '\u{1CDD6}',
    '\u{1CDD7}',
    '\u{1CDD8}',
    '\u{1CDD9}',
    '\u{1CDDA}',
    '\u{2584}',
    '\u{1CDDB}',
    '\u{1CDDC}',
    '\u{1CDDD}',
    '\u{1CDDE}',
    '\u{2599}',
    '\u{1CDDF}',
    '\u{1CDE0}',
    '\u{1CDE1}',
    '\u{1CDE2}',
    '\u{259F}',
    '\u{1CDE3}',
    '\u{2586}',
    '\u{1CDE4}',
    '\u{1CDE5}',
    '\u{2588}',
];

/// Glyph and style of one cell from its pixels (row by row, left to right).
///
/// One colour: that colour's shape. Two colours filling the cell: the glyph draws the smaller
/// part over the larger one as background. Otherwise (empty pixels and several colours) the
/// shape of all lit pixels takes the most telling colour.
fn cell(px: &[u8], res: Res, colour: &dyn Fn(u8) -> Color) -> (String, Style) {
    let glyph = |mask: usize| -> String {
        match res {
            Res::Octant => OCTANTS[mask].to_string(),
            Res::Half => [" ", "▀", "▄", "█"][mask].to_string(),
        }
    };
    let mut classes: Vec<(u8, usize)> = vec![];
    for &v in px.iter().filter(|v| **v != EMPTY) {
        match classes.iter_mut().find(|(c, _)| *c == v) {
            Some((_, n)) => *n += 1,
            None => classes.push((v, 1)),
        }
    }
    let mask_of = |pred: &dyn Fn(u8) -> bool| px.iter().enumerate().fold(0usize, |m, (i, v)| if pred(*v) { m | 1 << i } else { m });
    match classes.len() {
        0 => (" ".into(), Style::default()),
        1 => (glyph(mask_of(&|v| v != EMPTY)), Style::default().fg(colour(classes[0].0))),
        2 if classes.iter().map(|c| c.1).sum::<usize>() == px.len() => {
            classes.sort_by_key(|c| c.1);
            let (small, big) = (classes[0].0, classes[1].0);
            (glyph(mask_of(&|v| v == small)), Style::default().fg(colour(small)).bg(colour(big)))
        }
        _ => {
            let top = classes.iter().max_by_key(|c| priority(c.0)).map(|c| c.0).unwrap_or(BODY);
            (glyph(mask_of(&|v| v != EMPTY)), Style::default().fg(colour(top)))
        }
    }
}

/// A frame as true pixels (32 × 24, octant art) for the kitty graphics protocol: the colour of
/// each pixel, None where transparent.
pub fn pixels(pet: Pet, state: State, f: usize, spark: Option<Color>) -> (usize, usize, Vec<Option<Color>>) {
    let c = canvas(pet, state, f % frames(pet, state), Res::Octant);
    let px = c.px.iter().map(|&v| (v != EMPTY).then(|| pet.colour(v, spark))).collect();
    (c.w, c.h, px)
}

/// One frame: 6 rows × 16 columns. `spark` colours the satellites (the pet's own colour when
/// None).
pub fn frame(pet: Pet, state: State, f: usize, spark: Option<Color>, res: Res) -> Vec<Line<'static>> {
    let c = canvas(pet, state, f % frames(pet, state), res);
    let colour = |v: u8| pet.colour(v, spark);
    let (cw, ch) = res.cell();
    let mut out = vec![];
    for row in 0..ROWS {
        let mut spans: Vec<Span<'static>> = vec![];
        for col in 0..COLS {
            let mut px = Vec::with_capacity(cw * ch);
            for dy in 0..ch {
                for dx in 0..cw {
                    px.push(c.get((col * cw + dx) as i32, (row * ch + dy) as i32));
                }
            }
            let (sym, st) = cell(&px, res, &colour);
            match spans.last_mut() {
                Some(s) if s.style == st => s.content.to_mut().push_str(&sym),
                _ => spans.push(Span::styled(sym, st)),
            }
        }
        out.push(Line::from(spans));
    }
    out
}

#[cfg(test)]
pub fn text(pet: Pet, state: State, f: usize, res: Res) -> Vec<String> {
    frame(pet, state, f, None, res).iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATES: [State; 6] = [State::Idle, State::Thinking, State::Working, State::Success, State::Error, State::Sleeping];

    #[test]
    fn every_frame_has_the_same_size_at_both_resolutions() {
        for res in [Res::Half, Res::Octant] {
            for pet in [Pet::Sprout] {
                for st in STATES {
                    let n = frames(pet, st);
                    assert!((2..=5).contains(&n));
                    for f in 0..n {
                        let rows = text(pet, st, f, res);
                        assert_eq!(rows.len(), ROWS, "{res:?} {pet:?} {st:?} {f}");
                        for r in &rows {
                            assert_eq!(r.chars().count(), COLS, "{res:?} {pet:?} {st:?} {f}: {r:?}");
                        }
                        let c = canvas(pet, st, f, res);
                        assert_eq!((c.w, c.h), (COLS * res.cell().0, ROWS * res.cell().1));
                        let lit = c.px.iter().filter(|v| **v != EMPTY && **v != SAT).count();
                        assert!(lit > c.px.len() / 8, "{res:?} {pet:?} {st:?} {f}: body too small ({lit})");
                    }
                }
            }
        }
    }

    /// The sprout is symmetric about its stem, and the face sits inside the screen in every
    /// frame.
    #[test]
    fn sprout_is_symmetric_and_the_face_stays_on_the_screen() {
        for (rows, stem) in [(&SPROUT[..], 7usize), (&SPROUT_HI[..], 14)] {
            for r in &rows[..leaves(rows.len() == 24)] {
                let b = r.as_bytes();
                for d in 1..=stem {
                    let (l, rr) = (b[stem - d], b.get(stem + d).copied().unwrap_or(b'.'));
                    assert_eq!(l, rr, "{r:?} not symmetric about x {stem}");
                }
            }
        }
        for res in [Res::Half, Res::Octant] {
            for st in STATES {
                for f in 0..frames(Pet::Sprout, st) {
                    let c = canvas(Pet::Sprout, st, f, res);
                    for y in 0..c.h as i32 {
                        for x in 0..c.w as i32 {
                            if c.get(x, y) == HI {
                                // a face pixel never shares a cell with the body (same colour: it would vanish)
                                let (cw, ch) = res.cell();
                                let (cx, cy) = (x - x % cw as i32, y - y % ch as i32);
                                for yy in cy..cy + ch as i32 {
                                    for xx in cx..cx + cw as i32 {
                                        assert_ne!(c.get(xx, yy), BODY, "{res:?} {st:?} {f}: face shares a cell with the body at {x},{y}");
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn states_are_distinct_and_pets_recognisable() {
        for res in [Res::Half, Res::Octant] {
            let pet = Pet::Sprout;
            assert_ne!(text(pet, State::Idle, 0, res), text(pet, State::Error, 0, res), "{res:?}");
            assert_ne!(text(pet, State::Idle, 0, res), text(pet, State::Success, 1, res), "{res:?}");
            for (a, b) in [(State::Idle, State::Working), (State::Idle, State::Thinking), (State::Error, State::Sleeping)] {
                assert_ne!(text(Pet::Sprout, a, 0, res), text(Pet::Sprout, b, 0, res), "{res:?} {a:?} {b:?}");
            }
        }
    }

    #[test]
    fn octant_table_is_a_bijection() {
        let mut seen = std::collections::HashSet::new();
        for ch in OCTANTS {
            assert!(seen.insert(ch), "{ch:?} twice");
        }
        assert_eq!((OCTANTS[0], OCTANTS[255], OCTANTS[0b1111], OCTANTS[0b1111_0000]), (' ', '█', '▀', '▄'));
        assert_eq!((OCTANTS[0b0101_0101], OCTANTS[0b1010_1010]), ('▌', '▐'));
    }

    #[test]
    fn two_colour_cells_use_the_background() {
        // body with a face pixel: the face is the glyph, the body the background
        let px = [BODY, BODY, BODY, HI, BODY, HI, BODY, BODY];
        let (g, st) = cell(&px, Res::Octant, &|v| if v == HI { Color::White } else { Color::Blue });
        assert_eq!(g, OCTANTS[0b0010_1000].to_string());
        assert_eq!((st.fg, st.bg), (Some(Color::White), Some(Color::Blue)));
    }

    /// Dumps every frame's pixels: `cargo test print_gallery -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn print_gallery() {
        for res in [Res::Half, Res::Octant] {
            for pet in [Pet::Sprout] {
                for st in STATES {
                    for f in 0..frames(pet, st) {
                        println!("{res:?} {pet:?} {st:?} {f}");
                        let c = canvas(pet, st, f, res);
                        for y in 0..c.h {
                            let r: String = (0..c.w)
                                .map(|x| match c.get(x as i32, y as i32) {
                                    BODY => '#',
                                    SAT => 'o',
                                    ACC => '+',
                                    HI => '@',
                                    BLUSH => '*',
                                    _ => '.',
                                })
                                .collect();
                            println!("|{r}|");
                        }
                    }
                }
            }
        }
    }
}
