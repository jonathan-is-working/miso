//! Desktop notifications (`[chat] notify = true`): the end of a long turn or of a multi-pass
//! review, and an approval asked. OSC 777 goes to the terminal (harmless where it is not
//! understood); where the terminal is not known to show it, `notify-send` is tried too. Never
//! blocks: the helper runs in a detached thread.

use std::io::Write;
use std::time::Duration;

/// A turn longer than this is worth a notification.
pub const LONG_TURN: Duration = Duration::from_secs(20);

/// The escape sequence of a notification; control characters and `;` are dropped from `text`.
pub fn osc777(text: &str) -> String {
    let clean: String = text.chars().filter(|c| !c.is_control() && *c != ';').collect();
    format!("\x1b]777;notify;Miso;{clean}\x07")
}

/// Terminals known to turn OSC 777 into a desktop notification.
pub fn osc777_shown(term_program: Option<&str>, term: Option<&str>) -> bool {
    let tp = term_program.unwrap_or("").to_ascii_lowercase();
    tp.contains("ghostty") || tp.contains("wezterm") || term.is_some_and(|t| t.contains("foot") || t.contains("ghostty"))
}

/// Is a turn that took `took` and ran `passes` passes (the main one included) worth telling?
pub fn worth_telling(took: Duration, passes: usize) -> bool {
    took > LONG_TURN || passes > 1
}

/// Tell the user. Never fails and never waits.
pub fn send(text: &str) {
    let mut out = std::io::stdout();
    let _ = out.write_all(osc777(text).as_bytes());
    let _ = out.flush();
    let shown = osc777_shown(std::env::var("TERM_PROGRAM").ok().as_deref(), std::env::var("TERM").ok().as_deref());
    if !shown && cfg!(target_os = "linux") {
        let text = text.to_string();
        std::thread::spawn(move || {
            // not installed or no notification daemon: nothing to do about it
            let _ = std::process::Command::new("notify-send")
                .args(["--app-name=Miso", "Miso", &text])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sequence_is_osc_777_with_a_clean_body() {
        assert_eq!(osc777("done in 12 s"), "\x1b]777;notify;Miso;done in 12 s\x07");
        assert_eq!(osc777("a;b\x1b[31m\nc"), "\x1b]777;notify;Miso;ab[31mc\x07");
    }

    #[test]
    fn known_terminals_show_it_and_others_get_the_fallback() {
        assert!(osc777_shown(Some("ghostty"), None));
        assert!(osc777_shown(Some("WezTerm"), Some("xterm-256color")));
        assert!(!osc777_shown(Some("gnome-terminal"), Some("xterm-256color")));
        assert!(!osc777_shown(None, None));
    }

    #[test]
    fn a_turn_is_worth_telling_when_long_or_multi_pass() {
        assert!(!worth_telling(Duration::from_secs(20), 1));
        assert!(worth_telling(Duration::from_secs(21), 1));
        assert!(worth_telling(Duration::from_secs(3), 2));
    }
}
