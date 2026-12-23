#!/usr/bin/env python3
"""Writes assets/themes/*.tmTheme, the colour themes `miso ui` installs next to the Codex TUI's
own (`$CODEX_HOME/themes`, picked with /theme).

Each palette is the project's official one (the source and licence are in the table below and
in assets/themes/SOURCES.md); only MIT / Apache-2.0 projects are used. The tmTheme has the roles the
TUI reads from a theme: the text colours, `codex.accent` (accent, status line), `markup.inserted`
/ `markup.deleted` (diff fills) and the syntax scopes.
"""
import os, sys

# id, label, light, bg, fg, dim, accent, sel, ok, warn, error, info, purple, cyan, add_bg, del_bg, source
T = [
 ("github-dark", "GitHub Dark", 0, "0d1117", "f0f6fc", "9198a1", "4493f8", "262c36", "3fb950", "d29922", "f85149", "58a6ff", "be8fff", "39c5cf", "2ea04326", "f851491a", "primer/primitives 11.10.1 themes/dark.css (MIT)"),
 ("github-light", "GitHub Light", 1, "ffffff", "1f2328", "59636e", "0969da", "eff2f5", "1a7f37", "9a6700", "d1242f", "0969da", "8250df", "1b7c83", "dafbe1", "ffebe9", "primer/primitives 11.10.1 themes/light.css (MIT)"),
 ("github-dark-high-contrast", "GitHub Dark High Contrast", 0, "010409", "ffffff", "b7bdc8", "74b9ff", "2a313c", "2bd853", "f0b72f", "ff9492", "71b7ff", "cb9eff", "39c5cf", "0ac74033", "ff808033", "primer/primitives 11.10.1 themes/dark-high-contrast.css (MIT)"),
 ("github-dark-colorblind", "GitHub Dark Colorblind", 0, "0d1117", "f0f6fc", "9198a1", "4493f8", "262c36", "58a6ff", "d29922", "f0883e", "58a6ff", "be8fff", "39c5cf", "388bfd26", "db6d2826", "primer/primitives 11.10.1 themes/dark-colorblind.css (MIT)"),
 ("catppuccin-mocha", "Catppuccin Mocha", 0, "1e1e2e", "cdd6f4", "a6adc8", "cba6f7", "313244", "a6e3a1", "f9e2af", "f38ba8", "89b4fa", "cba6f7", "89dceb", None, None, "catppuccin/palette palette.json mocha (MIT)"),
 ("catppuccin-latte", "Catppuccin Latte", 1, "eff1f5", "4c4f69", "6c6f85", "8839ef", "ccd0da", "40a02b", "df8e1d", "d20f39", "1e66f5", "8839ef", "04a5e5", None, None, "catppuccin/palette palette.json latte (MIT)"),
 ("tokyo-night", "Tokyo Night", 0, "1a1b26", "c0caf5", "737aa2", "7aa2f7", "283457", "9ece6a", "e0af68", "f7768e", "7dcfff", "bb9af7", "7dcfff", None, None, "folke/tokyonight.nvim extras/kitty/tokyonight_night.conf (Apache-2.0)"),
 ("tokyo-night-storm", "Tokyo Night Storm", 0, "24283b", "c0caf5", "737aa2", "7aa2f7", "2e3c64", "9ece6a", "e0af68", "f7768e", "7dcfff", "bb9af7", "7dcfff", None, None, "folke/tokyonight.nvim extras/kitty/tokyonight_storm.conf (Apache-2.0)"),
 ("tokyo-night-day", "Tokyo Night Day", 1, "e1e2e7", "3760bf", "6172b0", "2e7de9", "b7c1e3", "587539", "8c6c3e", "f52a65", "007197", "9854f1", "007ea8", None, None, "folke/tokyonight.nvim extras/kitty/tokyonight_day.conf (Apache-2.0)"),
 ("dracula", "Dracula", 0, "282a36", "f8f8f2", "6272a4", "bd93f9", "44475a", "50fa7b", "f1fa8c", "ff5555", "8be9fd", "ff79c6", "8be9fd", None, None, "dracula/vim autoload/dracula.vim (MIT)"),
 ("nord", "Nord", 0, "2e3440", "d8dee9", "7b88a1", "88c0d0", "434c5e", "a3be8c", "ebcb8b", "bf616a", "81a1c1", "b48ead", "8fbcbb", None, None, "nordtheme/nord src/nord.css (MIT)"),
 ("gruvbox-dark", "Gruvbox Dark", 0, "282828", "ebdbb2", "a89984", "d3869b", "3c3836", "b8bb26", "fabd2f", "fb4934", "83a598", "d3869b", "8ec07c", None, None, "gruvbox-community/gruvbox colors/gruvbox.vim (MIT)"),
 ("gruvbox-light", "Gruvbox Light", 1, "fbf1c7", "3c3836", "7c6f64", "8f3f71", "ebdbb2", "79740e", "b57614", "9d0006", "076678", "8f3f71", "427b58", None, None, "gruvbox-community/gruvbox colors/gruvbox.vim (MIT)"),
 ("kanagawa-wave", "Kanagawa Wave", 0, "1f1f28", "dcd7ba", "8a8980", "957fb8", "2a2a37", "98bb6c", "e6c384", "e46876", "7e9cd8", "957fb8", "7fb4ca", "2b3328", "43242b", "rebelot/kanagawa.nvim lua/kanagawa/colors.lua (MIT)"),
 ("rose-pine", "Rosé Pine", 0, "191724", "e0def4", "908caa", "c4a7e7", "26233a", "95b1ac", "f6c177", "eb6f92", "9ccfd8", "c4a7e7", "9ccfd8", None, None, "rose-pine/neovim lua/rose-pine/palette.lua main (MIT)"),
 ("rose-pine-dawn", "Rosé Pine Dawn", 1, "faf4ed", "464261", "797593", "907aa9", "f2e9e1", "6d8f89", "b6740f", "b4637a", "286983", "907aa9", "56949f", None, None, "rose-pine/neovim lua/rose-pine/palette.lua dawn (MIT)"),
 ("one-dark", "One Dark", 0, "282c34", "abb2bf", "7f848e", "c678dd", "3e4452", "98c379", "e5c07b", "e06c75", "61afef", "c678dd", "56b6c2", None, None, "joshdick/onedark.vim autoload/onedark.vim (MIT)"),
 ("solarized-dark", "Solarized Dark", 0, "002b36", "93a1a1", "7d9093", "268bd2", "073642", "859900", "b58900", "dc322f", "268bd2", "6c71c4", "2aa198", None, None, "altercation/solarized README palette (MIT)"),
 ("solarized-light", "Solarized Light", 1, "fdf6e3", "586e75", "7b8b8d", "268bd2", "eee8d5", "6f7f00", "8f6c00", "dc322f", "1f78b4", "6c71c4", "2aa198", None, None, "altercation/solarized README palette (MIT)"),
 ("kanso-zen", "Kansō Zen", 0, "090e13", "c5c9c7", "909398", "938aa9", "22262d", "8a9a7b", "c4b28a", "c4746e", "658594", "a292a3", "6a9589", "2b3328", "43242b", "webhooked/kanso.nvim lua/kanso/colors.lua (MIT)"),
 ("kanso-mist", "Kansō Mist", 0, "22262d", "c5c9c7", "909398", "938aa9", "393b44", "8a9a7b", "c4b28a", "c4746e", "658594", "a292a3", "6a9589", "2b3328", "43242b", "webhooked/kanso.nvim lua/kanso/colors.lua (MIT)"),
]

def rgb(h): return tuple(int(h[i:i+2], 16) for i in (0, 2, 4))
def hx(c): return "".join(f"{v:02x}" for v in c)
def blend(a, b, t): return hx(tuple(round(x * t + y * (1 - t)) for x, y in zip(rgb(a), rgb(b))))

def over(c, under):
    """#rrggbbaa (a translucent official colour) laid over `under`."""
    return blend(c[:6], under, int(c[6:8], 16) / 255) if len(c) == 8 else c

def rule(scope, fg=None, bg=None, font=None):
    s = "".join(f"<key>{k}</key><string>{v}</string>" for k, v in (("foreground", fg and "#" + fg.upper()), ("background", bg and "#" + bg.upper()), ("fontStyle", font)) if v)
    return f"    <dict><key>scope</key><string>{scope}</string><key>settings</key><dict>{s}</dict></dict>\n"

def tm(t):
    (id_, label, light, bg, fg, dim, acc, sel, ok, warn, err, info, purple, cyan, addbg, delbg, src) = t
    tint = 0.16 if light else 0.18
    addbg = over(addbg, bg) if addbg else blend(ok, bg, tint)
    delbg = over(delbg, bg) if delbg else blend(err, bg, tint)
    out = ['<?xml version="1.0" encoding="UTF-8"?>\n',
           '<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">\n',
           f"<!-- Generated by scripts/gen-themes.py. Palette: {src}. -->\n",
           '<plist version="1.0"><dict>\n', f"  <key>name</key><string>{label}</string>\n", "  <key>settings</key><array>\n",
           f"    <dict><key>settings</key><dict><key>background</key><string>#{bg.upper()}</string><key>foreground</key><string>#{fg.upper()}</string>"
           f"<key>caret</key><string>#{fg.upper()}</string><key>selection</key><string>#{sel.upper()}</string><key>lineHighlight</key><string>#{sel.upper()}</string></dict></dict>\n"]
    for scope, f, b, fs in [
        ("codex.accent", acc, None, None),
        ("comment, punctuation.definition.comment", dim, None, "italic"),
        ("string, punctuation.definition.string", ok, None, None),
        ("constant.numeric, constant.language, constant.character", warn, None, None),
        ("constant", info, None, None),
        ("keyword, storage, storage.type", purple, None, None),
        ("keyword.operator, punctuation", fg, None, None),
        ("entity.name.function, support.function", info, None, None),
        ("entity.name.type, entity.name.class, support.type, support.class", cyan, None, None),
        ("entity.name.tag, markup.heading", acc, None, "bold"),
        ("variable.parameter, variable.other", fg, None, None),
        ("markup.bold", None, None, "bold"), ("markup.italic", None, None, "italic"),
        ("markup.underline.link, string.other.link", cyan, None, "underline"),
        ("markup.quote", dim, None, "italic"),
        ("markup.inline.raw, markup.raw", acc, None, None),
        ("markup.inserted, diff.inserted", ok, addbg, None),
        ("markup.deleted, diff.deleted", err, delbg, None),
        ("markup.changed, diff.changed", info, None, None),
        ("invalid", err, None, None)]:
        out.append(rule(scope, f, b, fs))
    out.append("  </array>\n</dict></plist>\n")
    return "".join(out)

# names the TUI already bundles (its bundled theme wins over a file of the same name): not written
BUNDLED = {"catppuccin-mocha", "catppuccin-latte", "dracula", "nord", "gruvbox-dark", "gruvbox-light", "solarized-dark", "solarized-light"}

def main():
    d = os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "assets", "themes")
    os.makedirs(d, exist_ok=True)
    notes = ["# Colour themes\n\nGenerated by `scripts/gen-themes.py`; palettes are each project's official ones.\n\n| theme | palette source (licence) |\n|---|---|\n"]
    for t in [t for t in T if t[0] not in BUNDLED]:
        open(os.path.join(d, t[0] + ".tmTheme"), "w").write(tm(t))
        notes.append(f"| {t[0]} | {t[16]} |\n")
    notes.append("\nCatppuccin, Dracula, Nord, Gruvbox and Solarized are bundled with the TUI itself (`/theme`).\n")
    open(os.path.join(d, "SOURCES.md"), "w").write("".join(notes))
    # the `miso` theme follows the user's theme file: its template is filled in by `miso ui`
    ph = ("miso", "Miso (your theme file)", 0, "@BG@", "@FG@", "@DIM@", "@ACCENT@", "@SEL@", "@OK@", "@WARN@", "@ERR@", "@INFO@", "@PURPLE@", "@CYAN@", "@ADDBG@", "@DELBG@", "the user's theme file")
    open(os.path.join(d, "miso.tmTheme.in"), "w").write(tm(ph))
    print(len([t for t in T if t[0] not in BUNDLED]), "themes")

main()
