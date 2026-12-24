//! Colour themes for `miso dash` and `miso` — loaded from the shared catalog
//! (`$TUI_THEMES_FILE`, `$XDG_CONFIG_HOME/tui-themes/themes.json`, or
//! `~/.config/tui-themes/themes.json`) with a compiled-in fallback. By default
//! `miso dash` follows the theme chosen in second-brain (`$SB_HOME/data/theme.json`,
//! default `~/second-brain`), so both dashboards and nvim look alike; `T` picks
//! another one for `miso` only.

use ratatui::style::Color;
use serde::{Deserialize, Serialize};
use std::borrow::Cow;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::OnceLock;

/// Same fields as second-brain's palettes (extra catalog fields like `colorscheme`
/// and `resource` are ignored on deserialization).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Theme {
    pub name: Cow<'static, str>,
    pub label: Cow<'static, str>,
    #[serde(default)]
    pub light: bool,
    pub bg: Cow<'static, str>,
    pub panel: Cow<'static, str>,
    pub sel: Cow<'static, str>,
    pub text: Cow<'static, str>,
    pub muted: Cow<'static, str>,
    pub faint: Cow<'static, str>,
    pub accent: Cow<'static, str>,
    pub due: Cow<'static, str>,
    pub warn: Cow<'static, str>,
    pub ok: Cow<'static, str>,
    pub area: Cow<'static, str>,
    #[serde(default)]
    pub theme: Cow<'static, str>,
    pub session: Cow<'static, str>,
    pub concept: Cow<'static, str>,
}

pub const BUILTIN_THEMES: &[Theme] = &[
    Theme {
        name: Cow::Borrowed("github-dark"),
        label: Cow::Borrowed("GitHub Dark"),
        light: false,
        bg: Cow::Borrowed("#0d1117"),
        panel: Cow::Borrowed("#161b22"),
        sel: Cow::Borrowed("#262c36"),
        text: Cow::Borrowed("#f0f6fc"),
        muted: Cow::Borrowed("#9198a1"),
        faint: Cow::Borrowed("#484f58"),
        accent: Cow::Borrowed("#4493f8"),
        due: Cow::Borrowed("#f85149"),
        warn: Cow::Borrowed("#d29922"),
        ok: Cow::Borrowed("#3fb950"),
        area: Cow::Borrowed("#f85149"),
        theme: Cow::Borrowed("#be8fff"),
        session: Cow::Borrowed("#39c5cf"),
        concept: Cow::Borrowed("#58a6ff"),
    },
    Theme {
        name: Cow::Borrowed("github-dark-colorblind"),
        label: Cow::Borrowed("GitHub Dark colorblind"),
        light: false,
        bg: Cow::Borrowed("#0d1117"),
        panel: Cow::Borrowed("#161b22"),
        sel: Cow::Borrowed("#262c36"),
        text: Cow::Borrowed("#f0f6fc"),
        muted: Cow::Borrowed("#9198a1"),
        faint: Cow::Borrowed("#484f58"),
        accent: Cow::Borrowed("#4493f8"),
        due: Cow::Borrowed("#f0883e"),
        warn: Cow::Borrowed("#d29922"),
        ok: Cow::Borrowed("#58a6ff"),
        area: Cow::Borrowed("#f0883e"),
        theme: Cow::Borrowed("#be8fff"),
        session: Cow::Borrowed("#39c5cf"),
        concept: Cow::Borrowed("#58a6ff"),
    },
    Theme {
        name: Cow::Borrowed("github-dark-high-contrast"),
        label: Cow::Borrowed("GitHub Dark · contrast"),
        light: false,
        bg: Cow::Borrowed("#010409"),
        panel: Cow::Borrowed("#0d1117"),
        sel: Cow::Borrowed("#2a313c"),
        text: Cow::Borrowed("#ffffff"),
        muted: Cow::Borrowed("#b7bdc8"),
        faint: Cow::Borrowed("#6e7681"),
        accent: Cow::Borrowed("#74b9ff"),
        due: Cow::Borrowed("#ff9492"),
        warn: Cow::Borrowed("#f0b72f"),
        ok: Cow::Borrowed("#2bd853"),
        area: Cow::Borrowed("#ff9492"),
        theme: Cow::Borrowed("#cb9eff"),
        session: Cow::Borrowed("#39c5cf"),
        concept: Cow::Borrowed("#71b7ff"),
    },
    Theme {
        name: Cow::Borrowed("github-light"),
        label: Cow::Borrowed("GitHub Light"),
        light: true,
        bg: Cow::Borrowed("#ffffff"),
        panel: Cow::Borrowed("#f6f8fa"),
        sel: Cow::Borrowed("#dde5f0"),
        text: Cow::Borrowed("#1f2328"),
        muted: Cow::Borrowed("#59636e"),
        faint: Cow::Borrowed("#8c959f"),
        accent: Cow::Borrowed("#0969da"),
        due: Cow::Borrowed("#d1242f"),
        warn: Cow::Borrowed("#9a6700"),
        ok: Cow::Borrowed("#1a7f37"),
        area: Cow::Borrowed("#d1242f"),
        theme: Cow::Borrowed("#8250df"),
        session: Cow::Borrowed("#1b7c83"),
        concept: Cow::Borrowed("#0969da"),
    },
    Theme {
        name: Cow::Borrowed("gruvbox-dark"),
        label: Cow::Borrowed("Gruvbox Dark"),
        light: false,
        bg: Cow::Borrowed("#282828"),
        panel: Cow::Borrowed("#32302f"),
        sel: Cow::Borrowed("#504945"),
        text: Cow::Borrowed("#ebdbb2"),
        muted: Cow::Borrowed("#a89984"),
        faint: Cow::Borrowed("#665c54"),
        accent: Cow::Borrowed("#fe8019"),
        due: Cow::Borrowed("#fb4934"),
        warn: Cow::Borrowed("#fabd2f"),
        ok: Cow::Borrowed("#b8bb26"),
        area: Cow::Borrowed("#fb4934"),
        theme: Cow::Borrowed("#d3869b"),
        session: Cow::Borrowed("#8ec07c"),
        concept: Cow::Borrowed("#83a598"),
    },
    Theme {
        name: Cow::Borrowed("gruvbox-light"),
        label: Cow::Borrowed("Gruvbox Light"),
        light: true,
        bg: Cow::Borrowed("#fbf1c7"),
        panel: Cow::Borrowed("#ebdbb2"),
        sel: Cow::Borrowed("#d5c4a1"),
        text: Cow::Borrowed("#3c3836"),
        muted: Cow::Borrowed("#665c54"),
        faint: Cow::Borrowed("#928374"),
        accent: Cow::Borrowed("#af3a03"),
        due: Cow::Borrowed("#9d0006"),
        warn: Cow::Borrowed("#b57614"),
        ok: Cow::Borrowed("#79740e"),
        area: Cow::Borrowed("#9d0006"),
        theme: Cow::Borrowed("#8f3f71"),
        session: Cow::Borrowed("#427b58"),
        concept: Cow::Borrowed("#076678"),
    },
    Theme {
        name: Cow::Borrowed("tokyonight-night"),
        label: Cow::Borrowed("Tokyo Night"),
        light: false,
        bg: Cow::Borrowed("#1a1b26"),
        panel: Cow::Borrowed("#292e42"),
        sel: Cow::Borrowed("#283457"),
        text: Cow::Borrowed("#c0caf5"),
        muted: Cow::Borrowed("#565f89"),
        faint: Cow::Borrowed("#3b4261"),
        accent: Cow::Borrowed("#bb9af7"),
        due: Cow::Borrowed("#db4b4b"),
        warn: Cow::Borrowed("#e0af68"),
        ok: Cow::Borrowed("#9ece6a"),
        area: Cow::Borrowed("#ff9e64"),
        theme: Cow::Borrowed("#2ac3de"),
        session: Cow::Borrowed("#73daca"),
        concept: Cow::Borrowed("#7aa2f7"),
    },
    Theme {
        name: Cow::Borrowed("tokyonight-storm"),
        label: Cow::Borrowed("Tokyo Night Storm"),
        light: false,
        bg: Cow::Borrowed("#24283b"),
        panel: Cow::Borrowed("#2f3549"),
        sel: Cow::Borrowed("#2e3c64"),
        text: Cow::Borrowed("#c0caf5"),
        muted: Cow::Borrowed("#737aa2"),
        faint: Cow::Borrowed("#3b4261"),
        accent: Cow::Borrowed("#7aa2f7"),
        due: Cow::Borrowed("#f7768e"),
        warn: Cow::Borrowed("#e0af68"),
        ok: Cow::Borrowed("#9ece6a"),
        area: Cow::Borrowed("#ff9e64"),
        theme: Cow::Borrowed("#bb9af7"),
        session: Cow::Borrowed("#73daca"),
        concept: Cow::Borrowed("#7dcfff"),
    },
    Theme {
        name: Cow::Borrowed("tokyonight-moon"),
        label: Cow::Borrowed("Tokyo Night Moon"),
        light: false,
        bg: Cow::Borrowed("#222436"),
        panel: Cow::Borrowed("#2f334d"),
        sel: Cow::Borrowed("#2d3f76"),
        text: Cow::Borrowed("#c8d3f5"),
        muted: Cow::Borrowed("#636da6"),
        faint: Cow::Borrowed("#3b4261"),
        accent: Cow::Borrowed("#c099ff"),
        due: Cow::Borrowed("#c53b53"),
        warn: Cow::Borrowed("#ffc777"),
        ok: Cow::Borrowed("#c3e88d"),
        area: Cow::Borrowed("#ff966c"),
        theme: Cow::Borrowed("#65bcff"),
        session: Cow::Borrowed("#4fd6be"),
        concept: Cow::Borrowed("#82aaff"),
    },
    Theme {
        name: Cow::Borrowed("tokyonight-day"),
        label: Cow::Borrowed("Tokyo Night Day"),
        light: true,
        bg: Cow::Borrowed("#e1e2e7"),
        panel: Cow::Borrowed("#d0d5e3"),
        sel: Cow::Borrowed("#b7c1e3"),
        text: Cow::Borrowed("#3760bf"),
        muted: Cow::Borrowed("#6172b0"),
        faint: Cow::Borrowed("#8990b3"),
        accent: Cow::Borrowed("#2e7de9"),
        due: Cow::Borrowed("#f52a65"),
        warn: Cow::Borrowed("#8c6c3e"),
        ok: Cow::Borrowed("#587539"),
        area: Cow::Borrowed("#b15c00"),
        theme: Cow::Borrowed("#9854f1"),
        session: Cow::Borrowed("#007ea8"),
        concept: Cow::Borrowed("#007197"),
    },
    Theme {
        name: Cow::Borrowed("catppuccin-mocha"),
        label: Cow::Borrowed("Catppuccin Mocha"),
        light: false,
        bg: Cow::Borrowed("#1e1e2e"),
        panel: Cow::Borrowed("#313244"),
        sel: Cow::Borrowed("#45475a"),
        text: Cow::Borrowed("#cdd6f4"),
        muted: Cow::Borrowed("#a6adc8"),
        faint: Cow::Borrowed("#6c7086"),
        accent: Cow::Borrowed("#cba6f7"),
        due: Cow::Borrowed("#f38ba8"),
        warn: Cow::Borrowed("#f9e2af"),
        ok: Cow::Borrowed("#a6e3a1"),
        area: Cow::Borrowed("#fab387"),
        theme: Cow::Borrowed("#cba6f7"),
        session: Cow::Borrowed("#94e2d5"),
        concept: Cow::Borrowed("#89b4fa"),
    },
    Theme {
        name: Cow::Borrowed("catppuccin-macchiato"),
        label: Cow::Borrowed("Catppuccin Macchiato"),
        light: false,
        bg: Cow::Borrowed("#24273a"),
        panel: Cow::Borrowed("#363a4f"),
        sel: Cow::Borrowed("#494d64"),
        text: Cow::Borrowed("#cad3f5"),
        muted: Cow::Borrowed("#a5adcb"),
        faint: Cow::Borrowed("#6e738d"),
        accent: Cow::Borrowed("#c6a0f6"),
        due: Cow::Borrowed("#ed8796"),
        warn: Cow::Borrowed("#eed49f"),
        ok: Cow::Borrowed("#a6da95"),
        area: Cow::Borrowed("#f5a97f"),
        theme: Cow::Borrowed("#c6a0f6"),
        session: Cow::Borrowed("#8bd5ca"),
        concept: Cow::Borrowed("#8aadf4"),
    },
    Theme {
        name: Cow::Borrowed("catppuccin-frappe"),
        label: Cow::Borrowed("Catppuccin Frappé"),
        light: false,
        bg: Cow::Borrowed("#303446"),
        panel: Cow::Borrowed("#414559"),
        sel: Cow::Borrowed("#51576d"),
        text: Cow::Borrowed("#c6d0f5"),
        muted: Cow::Borrowed("#a5adce"),
        faint: Cow::Borrowed("#737994"),
        accent: Cow::Borrowed("#ca9ee6"),
        due: Cow::Borrowed("#e78284"),
        warn: Cow::Borrowed("#e5c890"),
        ok: Cow::Borrowed("#a6d189"),
        area: Cow::Borrowed("#ef9f76"),
        theme: Cow::Borrowed("#ca9ee6"),
        session: Cow::Borrowed("#81c8be"),
        concept: Cow::Borrowed("#8caaee"),
    },
    Theme {
        name: Cow::Borrowed("catppuccin-latte"),
        label: Cow::Borrowed("Catppuccin Latte"),
        light: true,
        bg: Cow::Borrowed("#eff1f5"),
        panel: Cow::Borrowed("#e6e9ef"),
        sel: Cow::Borrowed("#ccd0da"),
        text: Cow::Borrowed("#4c4f69"),
        muted: Cow::Borrowed("#6c6f85"),
        faint: Cow::Borrowed("#9ca0b0"),
        accent: Cow::Borrowed("#8839ef"),
        due: Cow::Borrowed("#d20f39"),
        warn: Cow::Borrowed("#df8e1d"),
        ok: Cow::Borrowed("#40a02b"),
        area: Cow::Borrowed("#fe640b"),
        theme: Cow::Borrowed("#8839ef"),
        session: Cow::Borrowed("#179299"),
        concept: Cow::Borrowed("#1e66f5"),
    },
    Theme {
        name: Cow::Borrowed("kanagawa-wave"),
        label: Cow::Borrowed("Kanagawa Wave"),
        light: false,
        bg: Cow::Borrowed("#1f1f28"),
        panel: Cow::Borrowed("#2a2a37"),
        sel: Cow::Borrowed("#363646"),
        text: Cow::Borrowed("#dcd7ba"),
        muted: Cow::Borrowed("#8a8980"),
        faint: Cow::Borrowed("#54546d"),
        accent: Cow::Borrowed("#957fb8"),
        due: Cow::Borrowed("#e46876"),
        warn: Cow::Borrowed("#e6c384"),
        ok: Cow::Borrowed("#98bb6c"),
        area: Cow::Borrowed("#ffa066"),
        theme: Cow::Borrowed("#957fb8"),
        session: Cow::Borrowed("#7fb4ca"),
        concept: Cow::Borrowed("#7e9cd8"),
    },
    Theme {
        name: Cow::Borrowed("rose-pine"),
        label: Cow::Borrowed("Rosé Pine"),
        light: false,
        bg: Cow::Borrowed("#191724"),
        panel: Cow::Borrowed("#1f1d2e"),
        sel: Cow::Borrowed("#26233a"),
        text: Cow::Borrowed("#e0def4"),
        muted: Cow::Borrowed("#908caa"),
        faint: Cow::Borrowed("#6e6a86"),
        accent: Cow::Borrowed("#c4a7e7"),
        due: Cow::Borrowed("#eb6f92"),
        warn: Cow::Borrowed("#f6c177"),
        ok: Cow::Borrowed("#95b1ac"),
        area: Cow::Borrowed("#eb6f92"),
        theme: Cow::Borrowed("#c4a7e7"),
        session: Cow::Borrowed("#9ccfd8"),
        concept: Cow::Borrowed("#31748f"),
    },
    Theme {
        name: Cow::Borrowed("rose-pine-dawn"),
        label: Cow::Borrowed("Rosé Pine Dawn"),
        light: true,
        bg: Cow::Borrowed("#faf4ed"),
        panel: Cow::Borrowed("#fffaf3"),
        sel: Cow::Borrowed("#f2e9e1"),
        text: Cow::Borrowed("#464261"),
        muted: Cow::Borrowed("#797593"),
        faint: Cow::Borrowed("#9893a5"),
        accent: Cow::Borrowed("#907aa9"),
        due: Cow::Borrowed("#b4637a"),
        warn: Cow::Borrowed("#b6740f"),
        ok: Cow::Borrowed("#6d8f89"),
        area: Cow::Borrowed("#b4637a"),
        theme: Cow::Borrowed("#907aa9"),
        session: Cow::Borrowed("#56949f"),
        concept: Cow::Borrowed("#286983"),
    },
];

fn themes_file() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("TUI_THEMES_FILE").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(p));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return Some(PathBuf::from(xdg).join("tui-themes/themes.json"));
    }
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(|h| PathBuf::from(h).join(".config/tui-themes/themes.json"))
}

fn load_themes() -> Vec<Theme> {
    if let Some(path) = themes_file() {
        if let Ok(s) = std::fs::read_to_string(path) {
            if let Ok(v) = serde_json::from_str::<Vec<Theme>>(&s) {
                if !v.is_empty() {
                    return v;
                }
            }
        }
    }
    BUILTIN_THEMES.to_vec()
}

pub fn themes() -> &'static [Theme] {
    static THEMES: OnceLock<Vec<Theme>> = OnceLock::new();
    THEMES.get_or_init(load_themes)
}

static CURRENT: AtomicUsize = AtomicUsize::new(0);

pub fn current() -> &'static Theme {
    let ts = themes();
    &ts[CURRENT.load(Ordering::Relaxed).min(ts.len() - 1)]
}

pub fn index() -> usize {
    CURRENT.load(Ordering::Relaxed)
}

pub fn set(i: usize) {
    let len = themes().len();
    CURRENT.store(i.min(len - 1), Ordering::Relaxed);
}

pub fn by_name(name: &str) -> Option<usize> {
    themes().iter().position(|t| t.name == name)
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
    hex(&current().bg)
}
pub fn panel() -> Color {
    hex(&current().panel)
}
/// Secondary hue of the palette (the "theme" colour of second-brain).
pub fn tone() -> Color {
    hex(&current().theme)
}
pub fn concept() -> Color {
    hex(&current().concept)
}
pub fn session() -> Color {
    hex(&current().session)
}
pub fn sel() -> Color {
    hex(&current().sel)
}
pub fn text() -> Color {
    hex(&current().text)
}
pub fn muted() -> Color {
    hex(&current().muted)
}
pub fn faint() -> Color {
    hex(&current().faint)
}
pub fn accent() -> Color {
    hex(&current().accent)
}
pub fn due() -> Color {
    hex(&current().due)
}
pub fn warn() -> Color {
    hex(&current().warn)
}
pub fn ok() -> Color {
    hex(&current().ok)
}

/// One colour per agent, taken from the palette.
pub fn agent(name: &str) -> Color {
    let t = current();
    hex(match name {
        "claude" => &t.area,
        "codex" => &t.session,
        _ => &t.concept,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curated_themes_present() {
        assert_eq!(BUILTIN_THEMES.len(), 17);
        assert_eq!(themes()[0].name, "github-dark");
        for name in [
            "github-dark",
            "gruvbox-dark",
            "tokyonight-night",
            "catppuccin-mocha",
            "kanagawa-wave",
            "rose-pine",
        ] {
            assert!(by_name(name).is_some(), "missing theme: {name}");
        }
    }

    #[test]
    fn deserializes_shared_schema() {
        let json = r##"[
            {
                "name": "github-dark",
                "label": "GitHub Dark",
                "colorscheme": "github_dark_default",
                "light": false,
                "bg": "#0d1117",
                "panel": "#161b22",
                "sel": "#262c36",
                "text": "#f0f6fc",
                "muted": "#9198a1",
                "faint": "#484f58",
                "accent": "#4493f8",
                "due": "#f85149",
                "warn": "#d29922",
                "ok": "#3fb950",
                "area": "#f85149",
                "theme": "#be8fff",
                "session": "#39c5cf",
                "concept": "#58a6ff",
                "resource": "#3fb950"
            },
            {
                "name": "minimal",
                "label": "Minimal",
                "bg": "#000000",
                "panel": "#111111",
                "sel": "#222222",
                "text": "#ffffff",
                "muted": "#aaaaaa",
                "faint": "#555555",
                "accent": "#4493f8",
                "due": "#f85149",
                "warn": "#d29922",
                "ok": "#3fb950",
                "area": "#f85149",
                "session": "#39c5cf",
                "concept": "#58a6ff"
            }
        ]"##;
        let parsed: Vec<Theme> = serde_json::from_str(json).expect("shared schema should parse");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed[0].name, "github-dark");
        assert!(!parsed[0].light);
        assert_eq!(parsed[0].theme, "#be8fff");
        assert_eq!(parsed[1].name, "minimal");
        assert!(!parsed[1].light);
        assert_eq!(parsed[1].theme, "");
    }
}
