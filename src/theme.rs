//! Colour themes for `miso dash` — the same palettes as second-brain's dashboard
//! (taken from the colorschemes themselves). By default `miso dash` follows the theme
//! chosen in second-brain (`$SB_HOME/data/theme.json`, default `~/second-brain`), so
//! both dashboards and nvim look alike; `T` picks another one for `miso` only.

use ratatui::style::Color;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};

/// Same fields as second-brain's palettes.
#[derive(Debug, Clone, Copy)]
pub struct Theme {
    pub name: &'static str,
    pub label: &'static str,
    pub bg: &'static str,
    pub panel: &'static str,
    pub sel: &'static str,
    pub text: &'static str,
    pub muted: &'static str,
    pub faint: &'static str,
    pub accent: &'static str,
    pub due: &'static str,
    pub warn: &'static str,
    pub ok: &'static str,
    pub area: &'static str,
    pub theme: &'static str,
    pub session: &'static str,
    pub concept: &'static str,
}

const fn kanso(name: &'static str, label: &'static str, bg: &'static str, panel: &'static str) -> Theme {
    Theme {
        name,
        label,
        bg,
        panel,
        sel: "#393B44",
        text: "#C5C9C7",
        muted: "#909398",
        faint: "#5C6066",
        accent: "#938AA9",
        due: "#c4746e",
        warn: "#c4b28a",
        ok: "#8a9a7b",
        area: "#c4746e",
        theme: "#a292a3",
        session: "#6A9589",
        concept: "#658594",
    }
}

pub const THEMES: &[Theme] = &[
    kanso("kanso-zen", "Kansō zen · black", "#000000", "#16191e"),
    kanso("kanso-ink", "Kansō ink", "#14171d", "#22262D"),
    kanso("kanso-mist", "Kansō mist", "#22262d", "#2a2c35"),
    Theme {
        name: "kanso-pearl",
        label: "Kansō pearl · light",
        bg: "#f2f1ef",
        panel: "#e2e1df",
        sel: "#d2d1cd",
        text: "#22262d",
        muted: "#6d6d69",
        faint: "#9f9f99",
        accent: "#624c83",
        due: "#c84053",
        warn: "#836f4a",
        ok: "#6f894e",
        area: "#b35b79",
        theme: "#766b90",
        session: "#597b75",
        concept: "#4d699b",
    },
    Theme {
        name: "tokyonight-night",
        label: "Tokyo Night",
        bg: "#1a1b26",
        panel: "#292e42",
        sel: "#283457",
        text: "#c0caf5",
        muted: "#565f89",
        faint: "#3b4261",
        accent: "#bb9af7",
        due: "#db4b4b",
        warn: "#e0af68",
        ok: "#9ece6a",
        area: "#ff9e64",
        theme: "#2ac3de",
        session: "#73daca",
        concept: "#7aa2f7",
    },
    Theme {
        name: "tokyonight-moon",
        label: "Tokyo Night moon",
        bg: "#222436",
        panel: "#2f334d",
        sel: "#2d3f76",
        text: "#c8d3f5",
        muted: "#636da6",
        faint: "#3b4261",
        accent: "#c099ff",
        due: "#c53b53",
        warn: "#ffc777",
        ok: "#c3e88d",
        area: "#ff966c",
        theme: "#65bcff",
        session: "#4fd6be",
        concept: "#82aaff",
    },
    Theme {
        name: "astrodark",
        label: "Astro dark",
        bg: "#1a1d23",
        panel: "#1e222a",
        sel: "#26343f",
        text: "#adb0bb",
        muted: "#696c76",
        faint: "#3a3e47",
        accent: "#dd97f1",
        due: "#f8747e",
        warn: "#d09214",
        ok: "#87c05f",
        area: "#dfab25",
        theme: "#5eb7ff",
        session: "#4ac2b8",
        concept: "#5eb7ff",
    },
    Theme {
        name: "eldritch",
        label: "Eldritch",
        bg: "#212337",
        panel: "#292e42",
        sel: "#3b4261",
        text: "#ebfafa",
        muted: "#7081d0",
        faint: "#4a5279",
        accent: "#a48cf2",
        due: "#f16c75",
        warn: "#f7c67f",
        ok: "#37f499",
        area: "#f16c75",
        theme: "#04d1f9",
        session: "#04d1f9",
        concept: "#f265b5",
    },
    Theme {
        name: "morta",
        label: "Morta",
        bg: "#1b1c29",
        panel: "#292b3e",
        sel: "#2f3555",
        text: "#d2dafd",
        muted: "#8086a3",
        faint: "#606980",
        accent: "#bc95f9",
        due: "#f7678c",
        warn: "#e0af68",
        ok: "#9ece6a",
        area: "#f7678c",
        theme: "#bc95f9",
        session: "#2ac3de",
        concept: "#7aa2f7",
    },
];

static CURRENT: AtomicUsize = AtomicUsize::new(0);

pub fn current() -> &'static Theme {
    &THEMES[CURRENT.load(Ordering::Relaxed).min(THEMES.len() - 1)]
}

pub fn index() -> usize {
    CURRENT.load(Ordering::Relaxed)
}

pub fn set(i: usize) {
    CURRENT.store(i.min(THEMES.len() - 1), Ordering::Relaxed);
}

pub fn by_name(name: &str) -> Option<usize> {
    THEMES.iter().position(|t| t.name == name)
}

fn second_brain_home() -> PathBuf {
    std::env::var_os("SB_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default().join("second-brain"))
}

/// Theme currently chosen in second-brain, if any.
pub fn second_brain() -> Option<usize> {
    let s = std::fs::read_to_string(second_brain_home().join("data/theme.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&s).ok()?;
    by_name(v["name"].as_str()?)
}

pub fn hex(h: &str) -> Color {
    let h = h.trim_start_matches('#');
    let p = |i: usize| u8::from_str_radix(h.get(i..i + 2).unwrap_or("00"), 16).unwrap_or(0);
    Color::Rgb(p(0), p(2), p(4))
}

pub fn bg() -> Color {
    hex(current().bg)
}
pub fn panel() -> Color {
    hex(current().panel)
}
/// Secondary hue of the palette (the "theme" colour of second-brain).
pub fn tone() -> Color {
    hex(current().theme)
}
pub fn concept() -> Color {
    hex(current().concept)
}
pub fn session() -> Color {
    hex(current().session)
}
pub fn sel() -> Color {
    hex(current().sel)
}
pub fn text() -> Color {
    hex(current().text)
}
pub fn muted() -> Color {
    hex(current().muted)
}
pub fn faint() -> Color {
    hex(current().faint)
}
pub fn accent() -> Color {
    hex(current().accent)
}
pub fn due() -> Color {
    hex(current().due)
}
pub fn warn() -> Color {
    hex(current().warn)
}
pub fn ok() -> Color {
    hex(current().ok)
}

/// One colour per agent, taken from the palette.
pub fn agent(name: &str) -> Color {
    let t = current();
    hex(match name {
        "claude" => t.area,
        "codex" => t.session,
        _ => t.concept,
    })
}
