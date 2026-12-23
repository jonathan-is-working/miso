//! `miso kitty-setup`: the kitty configuration the viewer, the diff and the drop-down terminal use.
//!
//! Files in the kitty config folder are written with a timestamped backup of what was there, and
//! only when the content would change, so running it again does nothing.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

const BEGIN: &str = "# >>> miso kitty-setup (managed block: rerun `miso kitty-setup` to update) >>>";
const END: &str = "# <<< miso kitty-setup <<<";
const QUICK_SCRIPT: &str = "miso-quick.sh";

pub fn config_dir() -> Result<PathBuf, String> {
    if let Some(d) = std::env::var_os("KITTY_CONFIG_DIRECTORY") {
        return Ok(PathBuf::from(d));
    }
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
        .ok_or("HOME is not set")?;
    Ok(base.join("kitty"))
}

fn arg(s: &str) -> String {
    if s.contains(' ') {
        format!("\"{s}\"")
    } else {
        s.to_string()
    }
}

/// The open-actions block, in kitty's order of matching: first match wins.
pub fn open_actions_block(miso: &str) -> String {
    let m = arg(miso);
    format!(
        "{BEGIN}
# a PDF page (`#3`, from the caption of a page shown in the transcript) opens the viewer there
protocol file
ext pdf
fragment_matches [0-9]+
action launch --type=overlay {m} view ${{FILE_PATH}}#${{FRAGMENT}}

# PDFs and pictures
protocol file
mime application/pdf,image/*
action launch --type=overlay {m} view ${{FILE_PATH}}

# markdown and tables: `#12` or `#L12` opens the viewer at that line
protocol file
ext md,markdown,csv,tsv
fragment_matches L?[0-9]+
action launch --type=overlay sh -c 'exec \"$0\" view \"$1#L$(echo \"$2\" | tr -d L)\"' {m} ${{FILE_PATH}} ${{FRAGMENT}}

protocol file
ext md,markdown,csv,tsv
action launch --type=overlay {m} view ${{FILE_PATH}}

# any other file with a line number (`#12` or `#L12`, as `src/main.rs:42` links) opens in nvim there
protocol file
fragment_matches L?[0-9]+
action launch --type=overlay sh -c 'exec nvim +\"$(echo \"$1\" | tr -d L)\" -- \"$0\"' ${{FILE_PATH}} ${{FRAGMENT}}
{END}
"
    )
}

/// The hints mapping, and the invalid one (`overlay` is no `--linenum-action` choice) older versions wrote.
const HINTS: &str = "map ctrl+shift+p>n kitten hints --type=linenum --linenum-action=window nvim +{line} {path}";
const OLD_HINTS: &str = "map ctrl+shift+p>n kitten hints --type=linenum --linenum-action=overlay nvim +{line} {path}";

/// `kitty.conf` lines the features need that the file does not already set.
pub fn conf_additions(existing: &str) -> Vec<String> {
    let set = |key: &str| existing.lines().map(str::trim).any(|l| !l.starts_with('#') && l.split_whitespace().next() == Some(key));
    let mut v = vec![];
    if !set("allow_remote_control") {
        v.push("allow_remote_control socket-only".to_string());
    }
    if !set("listen_on") {
        v.push("listen_on unix:@kitty".to_string());
    }
    if !existing.contains("--type=linenum") {
        v.push(HINTS.to_string());
    }
    v
}

pub fn quick_command(miso: &str) -> String {
    format!("kitten quick-access-terminal --detach --instance-group miso -o edge=top -o lines=30 -o hide_on_focus_loss=yes {}", arg(miso))
}

fn civil(secs: u64) -> String {
    let (days, rem) = ((secs / 86400) as i64, secs % 86400);
    let z = days + 719468;
    let era = z.div_euclid(146097);
    let doe = z.rem_euclid(146097);
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}{m:02}{d:02}-{:02}{:02}{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Replace the managed block of `existing` (or put it first, since the first matching entry wins).
fn with_block(existing: &str, block: &str) -> String {
    match (existing.find(BEGIN), existing.find(END)) {
        (Some(a), Some(b)) if b > a => {
            let end = b + END.len();
            let end = if existing[end..].starts_with('\n') { end + 1 } else { end };
            format!("{}{block}{}", &existing[..a], &existing[end..])
        }
        _ if existing.trim().is_empty() => block.to_string(),
        _ => format!("{block}\n{existing}"),
    }
}

#[derive(Default, Debug)]
pub struct Report {
    pub lines: Vec<String>,
    pub changed: Vec<PathBuf>,
    pub backups: Vec<PathBuf>,
}

/// Write `new` to `path` unless it already holds it; back the old file up first.
fn write_with_backup(path: &Path, new: &str, stamp: &str, dry: bool, r: &mut Report) -> Result<(), String> {
    let old = std::fs::read_to_string(path).ok();
    if old.as_deref() == Some(new) {
        r.lines.push(format!("  unchanged {}", path.display()));
        return Ok(());
    }
    let verb = if dry { "would write" } else { "wrote" };
    if old.is_some() {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let bak = path.with_file_name(format!("{name}.bak-{stamp}"));
        if !dry {
            std::fs::copy(path, &bak).map_err(|e| format!("backup {}: {e}", bak.display()))?;
        }
        r.lines.push(format!("  {verb} {} (backup {})", path.display(), bak.display()));
        r.backups.push(bak);
    } else {
        r.lines.push(format!("  {verb} {}", path.display()));
    }
    if !dry {
        if let Some(d) = path.parent() {
            std::fs::create_dir_all(d).map_err(|e| format!("{}: {e}", d.display()))?;
        }
        std::fs::write(path, new).map_err(|e| format!("{}: {e}", path.display()))?;
    }
    r.changed.push(path.to_path_buf());
    Ok(())
}

pub fn apply(dir: &Path, miso: &str, dry: bool, secs: u64) -> Result<Report, String> {
    let stamp = civil(secs);
    let mut r = Report::default();

    let oa = dir.join("open-actions.conf");
    let existing = std::fs::read_to_string(&oa).unwrap_or_default();
    write_with_backup(&oa, &with_block(&existing, &open_actions_block(miso)), &stamp, dry, &mut r)?;

    let conf = dir.join("kitty.conf");
    let existing = std::fs::read_to_string(&conf).unwrap_or_default();
    let repaired = existing.replace(OLD_HINTS, HINTS);
    if repaired != existing {
        write_with_backup(&conf, &repaired, &stamp, dry, &mut r)?;
        r.lines.push("    repaired the hints mapping an older kitty-setup wrote (--linenum-action=window)".into());
    }
    let existing = repaired;
    let add = conf_additions(&existing);
    if add.is_empty() {
        r.lines.push(format!("  unchanged {} (remote control and hints already set)", conf.display()));
    } else {
        let sep = if existing.is_empty() || existing.ends_with('\n') { "" } else { "\n" };
        let new = format!("{existing}{sep}\n{BEGIN}\n{}\n{END}\n", add.join("\n"));
        write_with_backup(&conf, &new, &stamp, dry, &mut r)?;
        r.lines.push("    adds:".into());
        r.lines.extend(add.iter().map(|l| format!("      {l}")));
    }

    let script = dir.join(QUICK_SCRIPT);
    write_with_backup(
        &script,
        &format!("#!/bin/sh\n# written by `miso kitty-setup`\nexec {}\n", quick_command(miso)),
        &stamp,
        dry,
        &mut r,
    )?;
    #[cfg(unix)]
    if !dry && script.is_file() {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755));
    }
    Ok(r)
}

pub fn gnome_commands(script: &Path) -> String {
    let k = "/org/gnome/settings-daemon/plugins/media-keys/custom-keybindings/miso-quick/";
    let s = "org.gnome.settings-daemon.plugins.media-keys";
    format!(
        "gsettings set {s} custom-keybindings \"['{k}']\"\n\
         gsettings set {s}.custom-keybinding:{k} name 'Miso quick terminal'\n\
         gsettings set {s}.custom-keybinding:{k} command '{}'\n\
         gsettings set {s}.custom-keybinding:{k} binding '<Control><Alt>m'",
        script.display()
    )
}

pub fn run(dry: bool) -> Result<ExitCode, String> {
    let dir = config_dir()?;
    let miso = std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "miso".into());
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let r = apply(&dir, &miso, dry, secs)?;
    println!("kitty config: {}{}", dir.display(), if dry { " (dry run: nothing is written)" } else { "" });
    for l in &r.lines {
        println!("{l}");
    }
    if dry {
        println!("\nopen-actions.conf would hold:\n{}", open_actions_block(&miso));
    }
    println!(
        "\nRemote control: `allow_remote_control socket-only` with `listen_on unix:@kitty` lets programs that run on this machine as you\n\
         (miso attach, kitten @ ...) open windows, read screen text and send keys to kitty through a socket. Nothing outside the\n\
         machine can reach it, but any local process of yours can, so a hostile program could type into your terminals. Set\n\
         `allow_remote_control no` to take that away; the viewer, the diff and open-actions do not need it."
    );
    println!("\nDrop-down Miso (a panel at the top of the screen, toggled by the same shortcut):\n  {}", quick_command(&miso));
    println!("  launcher: {}", dir.join(QUICK_SCRIPT).display());
    println!(
        "\nGlobal shortcut on GNOME (printed, not run; this replaces your custom keybinding list, so merge the path\ninto it if you already have some):\n{}",
        gnome_commands(&dir.join(QUICK_SCRIPT))
    );
    if !dry {
        println!("\nreload kitty config (ctrl+shift+F5) or restart kitty");
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::view::tmp_dir;

    #[test]
    fn formats_timestamps() {
        assert_eq!(civil(0), "19700101-000000");
        assert_eq!(civil(1_800_000_000), "20270115-080000");
    }

    #[test]
    fn first_run_writes_everything_and_second_run_changes_nothing() {
        let d = tmp_dir("ks");
        let r = apply(&d, "/opt/bin/miso", false, 1000).unwrap();
        assert_eq!(r.changed.len(), 3);
        assert!(r.backups.is_empty());
        let oa = std::fs::read_to_string(d.join("open-actions.conf")).unwrap();
        assert!(oa.contains("exec nvim +\"$(echo \"$1\" | tr -d L)\" -- \"$0\"' ${FILE_PATH} ${FRAGMENT}"), "{oa}");
        assert!(oa.contains("/opt/bin/miso view ${FILE_PATH}") && oa.contains("fragment_matches L?[0-9]+"));
        // a pdf or markdown link stays in the viewer: its rules come before the nvim one
        let (view, nvim) = (oa.find("application/pdf").unwrap(), oa.find("exec nvim").unwrap());
        assert!(view < nvim);
        let conf = std::fs::read_to_string(d.join("kitty.conf")).unwrap();
        assert!(conf.contains("allow_remote_control socket-only\nlisten_on unix:@kitty"));
        assert!(std::fs::read_to_string(d.join(QUICK_SCRIPT)).unwrap().contains("kitten quick-access-terminal"));
        let r = apply(&d, "/opt/bin/miso", false, 2000).unwrap();
        assert!(r.changed.is_empty() && r.backups.is_empty(), "{r:?}");
        assert_eq!(std::fs::read_to_string(d.join("kitty.conf")).unwrap(), conf);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 3);
    }

    #[test]
    fn existing_files_are_backed_up_kept_and_settings_not_duplicated() {
        let d = tmp_dir("ks-existing");
        std::fs::write(d.join("kitty.conf"), "font_size 14\nallow_remote_control yes\n").unwrap();
        std::fs::write(d.join("open-actions.conf"), "ext log\naction launch tail -f ${FILE_PATH}\n").unwrap();
        let r = apply(&d, "miso", false, 1_800_000_000).unwrap();
        assert_eq!(r.backups.len(), 2);
        assert!(d.join("kitty.conf.bak-20270115-080000").is_file());
        let conf = std::fs::read_to_string(d.join("kitty.conf")).unwrap();
        assert!(conf.starts_with("font_size 14\nallow_remote_control yes\n"));
        assert_eq!(conf.matches("allow_remote_control").count(), 1, "an existing setting is left alone");
        assert!(conf.contains("listen_on unix:@kitty"));
        let oa = std::fs::read_to_string(d.join("open-actions.conf")).unwrap();
        assert!(oa.starts_with(BEGIN) && oa.ends_with("action launch tail -f ${FILE_PATH}\n"), "{oa}");
        assert_eq!(
            std::fs::read_to_string(d.join("open-actions.conf.bak-20270115-080000")).unwrap(),
            "ext log\naction launch tail -f ${FILE_PATH}\n"
        );
    }

    #[test]
    fn the_managed_block_is_replaced_not_stacked() {
        let d = tmp_dir("ks-block");
        apply(&d, "/a/miso", false, 1).unwrap();
        let r = apply(&d, "/b/miso", false, 2).unwrap();
        assert_eq!(r.changed, [d.join("open-actions.conf"), d.join(QUICK_SCRIPT)]);
        let oa = std::fs::read_to_string(d.join("open-actions.conf")).unwrap();
        assert_eq!(oa.matches(BEGIN).count(), 1);
        assert!(oa.contains("/b/miso view") && !oa.contains("/a/miso"));
    }

    #[test]
    fn the_invalid_hints_mapping_of_an_older_run_is_repaired() {
        let d = tmp_dir("ks-repair");
        let old = format!("font_size 11\nallow_remote_control socket-only\nlisten_on unix:@kitty\n{OLD_HINTS}\n");
        std::fs::write(d.join("kitty.conf"), &old).unwrap();
        apply(&d, "/bin/miso", false, 0).unwrap();
        let now = std::fs::read_to_string(d.join("kitty.conf")).unwrap();
        assert!(now.contains(HINTS) && !now.contains("--linenum-action=overlay"), "{now}");
        assert_eq!(now.matches("--type=linenum").count(), 1, "{now}");
        assert!(now.starts_with("font_size 11\n"));
        apply(&d, "/bin/miso", false, 0).unwrap();
        assert_eq!(std::fs::read_to_string(d.join("kitty.conf")).unwrap(), now);
    }

    #[test]
    fn dry_run_writes_nothing() {
        let d = tmp_dir("ks-dry");
        let r = apply(&d, "miso", true, 1).unwrap();
        assert_eq!(r.changed.len(), 3);
        assert_eq!(std::fs::read_dir(&d).unwrap().count(), 0);
        assert!(r.lines.iter().any(|l| l.contains("would write")));
    }

    /// Loaded in kitty's own interpreter: its config parser and its open-actions matcher.
    const PROBE: &str = r#"
import os, json
from kitty.config import load_config
from kitty.fast_data_types import set_options
from kitty.open_actions import actions_for_url
bad = []
opts = load_config(os.environ['PROBE_DIR'] + '/kitty.conf', accumulate_bad_lines=bad)
set_options(opts)
from kittens.quick_access_terminal.main import definition
acts = {u: [list(a.args) for a in actions_for_url(u)] for u in os.environ['PROBE_URLS'].split('\n')}
print('PROBE' + json.dumps({'bad': [str(b) for b in bad], 'acts': acts, 'qat': sorted(definition.option_map)}))
"#;

    fn on_path(tool: &str) -> bool {
        std::process::Command::new(tool).arg("--version").output().is_ok_and(|o| o.status.success())
    }

    fn exec(argv: &[String], path_dir: &Path) -> Vec<String> {
        let path = format!("{}:{}", path_dir.display(), std::env::var("PATH").unwrap_or_default());
        let o = std::process::Command::new(&argv[0]).args(&argv[1..]).env("PATH", path).output().unwrap();
        assert!(o.status.success(), "{argv:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).lines().map(String::from).collect()
    }

    /// The written files, read by kitty itself: no bad line, the right entry for each link, the
    /// exact argv after `sh -c`, and the kitten options that exist in the installed version.
    #[test]
    fn kitty_accepts_what_kitty_setup_writes() {
        if !on_path("kitty") || !on_path("kitten") {
            eprintln!("kitty is not installed: skipped");
            return;
        }
        let d = crate::view::tmp_dir("ks-kitty");
        // a launcher path with a space, and a fake nvim that prints its argv one per line
        let bin = d.join("fake bin");
        std::fs::create_dir_all(&bin).unwrap();
        let fake = |name: &str| {
            let p = bin.join(name);
            std::fs::write(&p, "#!/bin/sh\nprintf '%s\\n' \"$@\"\n").unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        let miso = fake("miso");
        fake("nvim");
        let conf = d.join("conf");
        apply(&conf, &miso.display().to_string(), false, 1).unwrap();
        let urls = [
            "file://host/w/a%20b%23c.rs#L42",
            "file://host/w/a%20b.pdf",
            "file://host/w/n.md#L3",
            "file://host/w/n.md#7",
            "file://host/w/n.md",
            "file://host/w/p.png",
            "file://host/w/a%20b.pdf#3",
        ];
        let out = std::process::Command::new("kitty")
            .args(["+runpy", PROBE])
            .env("KITTY_CONFIG_DIRECTORY", &conf)
            .env("PROBE_DIR", &conf)
            .env("PROBE_URLS", urls.join("\n"))
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let line =
            text.lines().find_map(|l| l.strip_prefix("PROBE")).unwrap_or_else(|| panic!("{text}{}", String::from_utf8_lossy(&out.stderr)));
        let v: serde_json::Value = serde_json::from_str(line).unwrap();
        assert_eq!(v["bad"], serde_json::json!([]), "kitty rejected a config line");
        let argv = |u: &str| -> Vec<String> {
            let a = &v["acts"][u];
            assert_eq!(a.as_array().map(Vec::len), Some(1), "{u}: {a}");
            let args: Vec<String> = a[0].as_array().unwrap().iter().map(|x| x.as_str().unwrap().to_string()).collect();
            assert_eq!(args[0], "--type=overlay");
            args[1..].to_vec()
        };
        let m = miso.display().to_string();
        // a source file with a line number: nvim at that line, the path whole
        assert_eq!(exec(&argv(urls[0]), &bin), ["+42", "--", "/w/a b#c.rs"]);
        assert_eq!(argv(urls[1]), [m.clone(), "view".into(), "/w/a b.pdf".into()]);
        assert_eq!(exec(&argv(urls[2]), &bin), ["view", "/w/n.md#L3"]);
        assert_eq!(exec(&argv(urls[3]), &bin), ["view", "/w/n.md#L7"]);
        assert_eq!(argv(urls[4]), [m.clone(), "view".into(), "/w/n.md".into()]);
        assert_eq!(argv(urls[5]), [m.clone(), "view".into(), "/w/p.png".into()]);
        // a PDF page link opens the viewer on that page
        assert_eq!(argv(urls[6]), [m, "view".into(), "/w/a b.pdf#3".into()]);

        // the quick terminal's options exist, and the hints action is one of its choices
        let names: Vec<&str> = v["qat"].as_array().unwrap().iter().filter_map(|x| x.as_str()).collect();
        for o in quick_command("miso").split(" -o ").skip(1).map(|o| o.split(['=', ' ']).next().unwrap()) {
            assert!(names.contains(&o), "quick-access-terminal has no option {o}: {names:?}");
        }
        let help = std::process::Command::new("kitten").args(["hints", "--help"]).output().unwrap();
        let help = String::from_utf8_lossy(&help.stdout).replace('\n', " ");
        let kc = std::fs::read_to_string(conf.join("kitty.conf")).unwrap();
        let action = kc.split("--linenum-action=").nth(1).and_then(|s| s.split_whitespace().next()).expect("a hints mapping");
        let choices = help.split("--linenum-action [").nth(1).and_then(|s| s.split("Choices:").nth(1)).unwrap();
        assert!(
            choices.split_whitespace().take(8).any(|c| c.trim_end_matches(',') == action),
            "{action} is not a --linenum-action choice: {choices}"
        );
    }

    #[test]
    fn gnome_commands_are_complete() {
        let g = gnome_commands(Path::new("/home/u/.config/kitty/miso-quick.sh"));
        assert_eq!(g.lines().count(), 4);
        assert!(g.contains("command '/home/u/.config/kitty/miso-quick.sh'") && g.contains("binding '<Control><Alt>m'"));
    }
}
