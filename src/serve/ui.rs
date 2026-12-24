//! `miso ui`: serve in-process on a free loopback port and run the stock Codex TUI against it.

use super::Server;
use crate::registry::Config;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Where the isolated Codex home of the TUI lives (never the user's `~/.codex`).
pub fn codex_home() -> PathBuf {
    if let Some(h) = std::env::var_os("MISO_CODEX_HOME") {
        return PathBuf::from(h);
    }
    std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from(".")).join(".miso/codex-home")
}

/// The TUI executable and whether it is the Miso build (`false`: the stock `codex` on PATH).
///
/// Looked up in order: `MISO_CODEX_BIN`, `~/.miso/bin/miso-tui`, a `miso-tui` next to the miso
/// executable, then `codex` on PATH.
pub fn tui_bin() -> (String, bool) {
    if let Ok(b) = std::env::var("MISO_CODEX_BIN") {
        return (b, true);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
    let beside = std::env::current_exe().ok().and_then(|e| e.parent().map(|d| d.join("miso-tui")));
    for c in [Some(home.join(".miso/bin/miso-tui")), beside].into_iter().flatten() {
        if c.is_file() {
            return (c.to_string_lossy().into_owned(), true);
        }
    }
    ("codex".into(), false)
}

/// The variable that carries the run's token to the client.
const TOKEN_ENV: &str = "MISO_UI_TOKEN";

/// The command line of the client: `codex --remote ws://addr <extra...>`.
///
/// The folder is given (`--cd`) because the resume picker of a remote server lists every thread
/// unless the client knows its own folder.
pub fn client_command(bin: &str, addr: std::net::SocketAddr, home: &Path, token: &str, cwd: &Path, extra: &[String]) -> Command {
    let mut c = Command::new(bin);
    c.arg("--remote").arg(format!("ws://{addr}")).args(["--remote-auth-token-env", TOKEN_ENV]);
    // the client's updater would announce Codex releases and update the user's own `codex`, not Miso
    c.args(["-c", "check_for_update_on_startup=false"]);
    if !extra.iter().any(|a| a == "--cd" || a == "-C" || a.starts_with("--cd=")) {
        c.arg("--cd").arg(cwd);
    }
    c.args(extra).env("CODEX_HOME", home).env(TOKEN_ENV, token).env("MISO_VERSION", env!("CARGO_PKG_VERSION"));
    c
}

macro_rules! theme_files {
    ($($id:literal),*) => { &[$(($id, include_str!(concat!("../../assets/themes/", $id, ".tmTheme")))),*] };
}

/// The colour themes `miso ui` installs next to the TUI's own (`scripts/gen-themes.py`).
const THEMES: &[(&str, &str)] = theme_files!(
    "github-dark",
    "github-dark-colorblind",
    "github-dark-high-contrast",
    "github-light",
    "kanagawa-wave",
    "kanso-mist",
    "kanso-zen",
    "one-dark",
    "rose-pine",
    "rose-pine-dawn",
    "tokyo-night",
    "tokyo-night-day",
    "tokyo-night-storm"
);

/// The `miso` theme's template, filled in from the user's theme file.
const MISO_THEME_TEMPLATE: &str = include_str!("../../assets/themes/miso.tmTheme.in");

/// `#rrggbb` as bytes.
fn rgb(h: &str) -> Option<[u8; 3]> {
    let h = h.strip_prefix('#')?;
    (h.len() == 6 && h.is_ascii()).then_some(())?;
    let p = |i: usize| u8::from_str_radix(&h[i..i + 2], 16).ok();
    Some([p(0)?, p(2)?, p(4)?])
}

fn mix(fg: [u8; 3], bg: [u8; 3], t: f32) -> [u8; 3] {
    [0, 1, 2].map(|i| (f32::from(fg[i]) * t + f32::from(bg[i]) * (1.0 - t)).round() as u8)
}

fn up(c: [u8; 3]) -> String {
    format!("{:02X}{:02X}{:02X}", c[0], c[1], c[2])
}

/// `s` as the text of an XML element.
fn xml_text(s: &str) -> String {
    let s: String = s.chars().filter(|c| !c.is_control()).collect();
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

/// The tmTheme of a theme file (`bg`, `text`, `muted`, `accent`, `sel`, `ok`, `warn`, `due`,
/// `concept`, `theme`, `session`), or `None` when its main colours are missing.
pub fn miso_theme_from(json: &str) -> Option<String> {
    let v: serde_json::Value = serde_json::from_str(json).ok()?;
    let get = |k: &str| v[k].as_str().and_then(rgb);
    let (bg, fg, accent) = (get("bg")?, get("text")?, get("accent")?);
    let (ok, warn, err) = (get("ok")?, get("warn")?, get("due")?);
    let info = get("concept").unwrap_or(accent);
    let t = if v["light"].as_bool().unwrap_or(false) { 0.16 } else { 0.18 };
    let fills = [
        ("@BG@", bg),
        ("@FG@", fg),
        ("@DIM@", get("muted").unwrap_or_else(|| mix(fg, bg, 0.6))),
        ("@ACCENT@", accent),
        ("@SEL@", get("sel").unwrap_or_else(|| mix(fg, bg, 0.1))),
        ("@OK@", ok),
        ("@WARN@", warn),
        ("@ERR@", err),
        ("@INFO@", info),
        ("@PURPLE@", get("theme").unwrap_or(accent)),
        ("@CYAN@", get("session").unwrap_or(ok)),
        ("@ADDBG@", mix(ok, bg, t)),
        ("@DELBG@", mix(err, bg, t)),
    ];
    let label = xml_text(v["label"].as_str().unwrap_or("your theme file"));
    let mut out = MISO_THEME_TEMPLATE.replace("Miso (your theme file)", &format!("Miso ({label})"));
    for (k, c) in fills {
        out = out.replace(k, &up(c));
    }
    Some(out)
}

/// Writes the themes into `<home>/themes` (the folder `/theme` lists custom themes from): the
/// bundled ones, and `miso` from the user's theme file when there is one. A file whose content is
/// already right is not rewritten.
pub fn install_themes(home: &Path, theme_file: Option<&Path>) {
    let dir = home.join("themes");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let put = |name: &str, text: &str| {
        let path = dir.join(format!("{name}.tmTheme"));
        if std::fs::read_to_string(&path).ok().as_deref() != Some(text) {
            let _ = std::fs::write(path, text);
        }
    };
    for (id, text) in THEMES {
        put(id, text);
    }
    match theme_file.and_then(|f| std::fs::read_to_string(f).ok()).and_then(|j| miso_theme_from(&j)) {
        Some(t) => put("miso", &t),
        None => {
            let _ = std::fs::remove_file(dir.join("miso.tmTheme"));
        }
    }
}

/// The status line of the isolated home: the folder (`~/…`) with its git branch (`[main]`) and
/// the thread name, then the 5 h and weekly usage and the context the client shows from Miso's
/// quota readings. The routed model (`Miso → …`) is drawn at the far right by the client itself.
pub const STATUS_LINE: [&str; 6] = ["current-dir", "git-branch", "thread-name", "five-hour-limit", "weekly-limit", "context-used"];

/// The line written by earlier versions, replaced by the current one (a line the user edited stays).
const OLD_STATUS_LINE: &str =
    r#"status_line = ["model-with-reasoning", "current-dir", "thread-name", "five-hour-limit", "weekly-limit", "context-used"]"#;

fn status_line_text() -> String {
    format!("status_line = [{}]", STATUS_LINE.iter().map(|i| format!("\"{i}\"")).collect::<Vec<_>>().join(", "))
}

/// The first line of a config file `miso ui` created.
const WRITTEN_BY_MISO: &str = "# written by `miso ui`; yours to edit";

/// Set once the one-time move to "tool rows stay visible" has run for a home.
const HISTORY_MIGRATION_MARKER: &str = ".history-visible";

/// Writes the settings of the isolated home that the TUI reads itself (`status_line`, and
/// `collapse_turn_details = false` so a finished turn keeps its tool rows), keeping whatever the
/// user already set there: a file that does not parse is left alone (with a warning) and missing
/// keys are inserted as text, comments untouched.
pub fn ensure_home_config(conf: &Path) {
    let mut text = std::fs::read_to_string(conf).unwrap_or_default();
    // A previous version flipped the file it wrote to `collapse_turn_details = true`, which folds
    // every finished turn into one row. Undo that once, in a file Miso wrote; the marker keeps a
    // level picked later (in the file or with ctrl+o) from being undone at the next start.
    let marker = conf.with_file_name(HISTORY_MIGRATION_MARKER);
    if !marker.exists() {
        if text.starts_with(WRITTEN_BY_MISO) && text.contains("\ncollapse_turn_details = true\n") {
            text = text.replace("\ncollapse_turn_details = true\n", "\ncollapse_turn_details = false\n");
            let _ = std::fs::write(conf, &text);
        }
        let _ = std::fs::write(&marker, "");
    }
    if text.contains(OLD_STATUS_LINE) {
        text = text.replace(OLD_STATUS_LINE, &status_line_text());
        let _ = std::fs::write(conf, &text);
    }
    let Ok(doc) = text.parse::<toml::Table>() else {
        eprintln!("miso ui: {} does not parse as TOML: left as it is (the status line and tool details may be hidden)", conf.display());
        return;
    };
    let tui = doc.get("tui").and_then(|t| t.as_table());
    if doc.contains_key("tui") && tui.is_none() {
        return;
    }
    let status = status_line_text();
    let mut missing: Vec<String> = vec![];
    if tui.is_none_or(|t| !t.contains_key("status_line")) {
        missing.push(status);
    }
    // only when absent: a value the user chose is never touched
    if tui.is_none_or(|t| !t.contains_key("collapse_turn_details")) {
        missing.push("collapse_turn_details = false".into());
    }
    if missing.is_empty() {
        return;
    }
    let new = if tui.is_none() {
        let head = if text.trim().is_empty() { format!("{WRITTEN_BY_MISO}\n") } else { format!("{}\n\n", text.trim_end()) };
        format!("{head}[tui]\n{}\n", missing.join("\n"))
    } else {
        // a `[tui]` header line: the missing keys go right under it
        let mut lines: Vec<String> = text.lines().map(String::from).collect();
        let Some(at) = lines.iter().position(|l| l.trim() == "[tui]") else {
            eprintln!("miso ui: [tui] in {} is not a plain table: left as it is", conf.display());
            return;
        };
        for (i, m) in missing.into_iter().enumerate() {
            lines.insert(at + 1 + i, m);
        }
        lines.join("\n") + "\n"
    };
    let _ = std::fs::write(conf, new);
}

pub fn run(cfg: Config, cwd: PathBuf, extra: &[String]) -> Result<ExitCode, String> {
    let cfg_ui = cfg.ui.clone();
    let home = codex_home();
    std::fs::create_dir_all(&home).map_err(|e| format!("cannot create {}: {e}", home.display()))?;
    // settings of the isolated home: the tool rows stay visible after a turn
    ensure_home_config(&home.join("config.toml"));
    let user_home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    install_themes(&home, cfg_ui.theme_file_in(&user_home).as_deref());
    let token = super::new_token();
    let server = Server::start(cfg, "ws://127.0.0.1:0", cwd.clone(), crate::sessions::default_dir().join("serve"), token.clone())?;
    // a signal to miso (not to the TUI, which is in raw mode) must not leave agents writing
    let sh = server.shared();
    let _ = ctrlc::set_handler(move || {
        super::shutdown(&sh);
        std::process::exit(130);
    });
    let (bin, miso_build) = tui_bin();
    if !miso_build {
        eprintln!("miso ui: miso-tui not found, using the stock Codex UI (build it with scripts/build-tui.sh)");
    }
    let mut cmd = client_command(&bin, server.addr, &home, &token, &cwd, extra);
    cmd.current_dir(&cwd);
    if let Some(theme) = cfg_ui.theme_file_in(&user_home) {
        cmd.env("MISO_THEME_FILE", theme);
    }
    let status = cmd.status().map_err(|e| format!("cannot start `{bin}`: {e} (set MISO_CODEX_BIN)"));
    server.stop();
    let status = status?;
    Ok(ExitCode::from(status.code().unwrap_or(1).clamp(0, 255) as u8))
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_theme_file_becomes_the_miso_theme_and_every_bundled_theme_is_installed() {
        let json = r##"{"label":"Kansō mist","bg":"#22262d","text":"#C5C9C7","muted":"#909398","accent":"#938AA9","sel":"#393B44","due":"#c4746e","warn":"#c4b28a","ok":"#8a9a7b","theme":"#a292a3","session":"#6A9589","concept":"#658594"}"##;
        let t = super::miso_theme_from(json).unwrap();
        assert!(t.contains("Miso (Kansō mist)") && t.contains("#22262D") && t.contains("#938AA9") && !t.contains('@'), "{t}");
        // a label is text, never markup
        let odd = json.replace("Kansō mist", r"A & B</string><key>x</key>\n");
        let t = super::miso_theme_from(&odd).unwrap();
        assert!(t.contains("Miso (A &amp; B&lt;/string&gt;&lt;key&gt;x&lt;/key&gt;)"), "{t}");
        assert!(super::miso_theme_from(r##"{"bg":"#000000"}"##).is_none());
        assert!(super::miso_theme_from("nope").is_none());
        let dir = std::env::temp_dir().join(format!("miso-themes-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let file = dir.join("theme.json");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&file, json).unwrap();
        super::install_themes(&dir, Some(&file));
        for id in ["github-dark", "github-light", "kanso-zen", "tokyo-night", "miso"] {
            let f = std::fs::read_to_string(dir.join("themes").join(format!("{id}.tmTheme"))).unwrap();
            assert!(f.contains("codex.accent") && f.contains("markup.inserted"), "{id}");
        }
        assert_eq!(std::fs::read_dir(dir.join("themes")).unwrap().count(), 14);
        super::install_themes(&dir, None);
        assert!(!dir.join("themes/miso.tmTheme").exists(), "no theme file, no miso theme");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_theme_file_is_the_configured_one_else_the_default_when_it_exists() {
        use crate::registry::UiConfig;
        let home = std::env::temp_dir().join(format!("miso-ui-theme-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(home.join("second-brain/data")).unwrap();
        let ui = UiConfig::default();
        assert_eq!(ui.theme_file_in(&home), None, "no file: the TUI keeps its own colours");
        std::fs::write(home.join("second-brain/data/theme.json"), "{}").unwrap();
        assert_eq!(ui.theme_file_in(&home), Some(home.join("second-brain/data/theme.json")));
        std::fs::write(home.join("mine.json"), "{}").unwrap();
        let mine = UiConfig { theme_file: Some("~/mine.json".into()) };
        assert_eq!(mine.theme_file_in(&home), Some(home.join("mine.json")));
        let gone = UiConfig { theme_file: Some("/nonexistent/theme.json".into()) };
        assert_eq!(gone.theme_file_in(&home), None);
        let _ = std::fs::remove_dir_all(&home);
    }

    use super::*;

    #[test]
    fn the_home_config_gets_the_status_line_without_overwriting_the_users_choice() {
        let dir = std::env::temp_dir().join(format!("miso-ui-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("config.toml");
        // an older file with only the setting written before
        std::fs::write(&conf, "[tui]\ncollapse_turn_details = false\n").unwrap();
        ensure_home_config(&conf);
        let t: toml::Table = std::fs::read_to_string(&conf).unwrap().parse().unwrap();
        assert!(t["tui"]["status_line"].as_array().unwrap().iter().any(|v| v.as_str() == Some("five-hour-limit")));
        // the line of an earlier version is replaced by the current one
        std::fs::write(&conf, format!("[tui]\n{OLD_STATUS_LINE}\n")).unwrap();
        ensure_home_config(&conf);
        let t: toml::Table = std::fs::read_to_string(&conf).unwrap().parse().unwrap();
        let items: Vec<&str> = t["tui"]["status_line"].as_array().unwrap().iter().filter_map(|v| v.as_str()).collect();
        assert_eq!(items[..2], ["current-dir", "git-branch"]);
        // the user's own line stays
        std::fs::write(&conf, "[tui]\nstatus_line = [\"current-dir\"]\ncollapse_turn_details = true\n").unwrap();
        ensure_home_config(&conf);
        let t: toml::Table = std::fs::read_to_string(&conf).unwrap().parse().unwrap();
        assert_eq!((t["tui"]["status_line"].as_array().unwrap().len(), t["tui"]["collapse_turn_details"].as_bool()), (1, Some(true)));
        // comments survive, keys are added under [tui]
        std::fs::write(&conf, "# my notes\n[other]\na = 1 # keep\n[tui]\n# mine\nanimations = false\n").unwrap();
        ensure_home_config(&conf);
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(text.contains("# my notes") && text.contains("a = 1 # keep") && text.contains("# mine"), "{text}");
        let t: toml::Table = text.parse().unwrap();
        assert_eq!((t["tui"]["animations"].as_bool(), t["tui"]["status_line"].as_array().is_some()), (Some(false), true));
        // a file the user wrote keeps what it says
        std::fs::write(&conf, "[tui]\ncollapse_turn_details = false\n").unwrap();
        ensure_home_config(&conf);
        let t: toml::Table = std::fs::read_to_string(&conf).unwrap().parse().unwrap();
        assert_eq!(t["tui"]["collapse_turn_details"].as_bool(), Some(false));
        // no [tui] at all: appended
        std::fs::write(&conf, "# hello\nx = 1\n").unwrap();
        ensure_home_config(&conf);
        let text = std::fs::read_to_string(&conf).unwrap();
        assert!(text.starts_with("# hello") && text.contains("[tui]"), "{text}");
        // a file that does not parse is not touched
        std::fs::write(&conf, "[tui\nbroken = ").unwrap();
        ensure_home_config(&conf);
        assert_eq!(std::fs::read_to_string(&conf).unwrap(), "[tui\nbroken = ");
    }

    fn fresh_home(name: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("miso-ui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let conf = dir.join("config.toml");
        (dir, conf)
    }

    fn collapse(conf: &Path) -> Option<bool> {
        let t: toml::Table = std::fs::read_to_string(conf).unwrap().parse().unwrap();
        t["tui"]["collapse_turn_details"].as_bool()
    }

    #[test]
    fn a_new_home_config_keeps_finished_turns_unfolded() {
        let (dir, conf) = fresh_home("history-new");
        ensure_home_config(&conf);
        assert_eq!(collapse(&conf), Some(false));
        assert!(std::fs::read_to_string(&conf).unwrap().starts_with(WRITTEN_BY_MISO));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_file_miso_wrote_moves_to_visible_history_once_and_a_later_choice_stays() {
        let (dir, conf) = fresh_home("history-migrate");
        // what the previous version left behind
        std::fs::write(&conf, format!("{WRITTEN_BY_MISO}\n[tui]\ncollapse_turn_details = true\n")).unwrap();
        ensure_home_config(&conf);
        assert_eq!(collapse(&conf), Some(false));
        // the user then picks the folded level: the next starts leave it alone
        std::fs::write(&conf, std::fs::read_to_string(&conf).unwrap().replace("= false", "= true")).unwrap();
        ensure_home_config(&conf);
        ensure_home_config(&conf);
        assert_eq!(collapse(&conf), Some(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_file_the_user_wrote_keeps_its_value_and_gets_the_default_only_when_absent() {
        let (dir, conf) = fresh_home("history-user");
        std::fs::write(&conf, "[tui]\ncollapse_turn_details = true\n").unwrap();
        ensure_home_config(&conf);
        assert_eq!(collapse(&conf), Some(true), "no Miso header: not migrated");
        let (dir2, conf2) = fresh_home("history-user-absent");
        std::fs::write(&conf2, "[tui]\nanimations = false\n").unwrap();
        ensure_home_config(&conf2);
        assert_eq!(collapse(&conf2), Some(false));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = std::fs::remove_dir_all(&dir2);
    }

    #[test]
    fn the_client_gets_the_remote_address_and_an_isolated_home() {
        let c =
            client_command("codex", "127.0.0.1:4242".parse().unwrap(), Path::new("/h"), "tok", Path::new("/w"), &["-m".into(), "x".into()]);
        let args: Vec<_> = c.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert_eq!(
            args,
            [
                "--remote",
                "ws://127.0.0.1:4242",
                "--remote-auth-token-env",
                "MISO_UI_TOKEN",
                "-c",
                "check_for_update_on_startup=false",
                "--cd",
                "/w",
                "-m",
                "x"
            ]
        );
        let tok = c.get_envs().find(|(k, _)| *k == "MISO_UI_TOKEN").and_then(|(_, v)| v).unwrap();
        assert_eq!(tok, "tok");
        let home = c.get_envs().find(|(k, _)| *k == "CODEX_HOME").and_then(|(_, v)| v).unwrap();
        assert_eq!(home, "/h");
    }
}
