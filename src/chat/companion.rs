//! The companion at the top left of the terminal: Miso, the pixel-art robot of `companion.md`
//! (see [`super::pets`]). It thinks while routing, works while an agent
//! runs (its face and motion strokes take that agent's colour), is happy or sad when a
//! reply ends, falls asleep when nothing happens, and can be petted (`/companion pet`).
//!
//! Pure rendering: the chat derives a [`View`] from its state at every frame.

pub use super::pets::Pet as Kind;
use super::pets;
use crate::registry::AgentKind;
use crate::theme as th;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;

/// Width of the sprite in the header (columns) and its height (rows).
pub const WIDTH: u16 = pets::COLS as u16;
pub const ROWS: usize = pets::ROWS;
/// Narrowest terminal that shows the sprite (the header text stays).
pub const MIN_TERM_WIDTH: u16 = 50;
/// Animation pace (about 3 frames per second).
const FRAME_MS: u128 = 330;

pub const DEFAULT: Kind = Kind::Sprout;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mood {
    Idle,
    Sleepy,
    Routing,
    Working,
    Happy,
    Sad,
    Love,
}

pub struct View {
    pub mood: Mood,
    /// Agent at work: its colour tints the satellites.
    pub agent: Option<AgentKind>,
    pub say: Option<String>,
}

const AGENTS: [(&str, AgentKind); 3] = [("claude", AgentKind::Claude), ("codex", AgentKind::Codex), ("agy", AgentKind::Antigravity)];

const DONE: [&str; 6] = ["done ✓", "nice one", "shipped", "all yours", "easy", "next?"];
const FAILED: [&str; 3] = ["ouch…", "that broke", "hmm, no"];

/// Line said after a reply, chosen by the reply's position so it stays stable while shown.
pub fn after_reply(ok: bool, interrupted: bool, n: usize) -> String {
    if interrupted {
        "stopped.".into()
    } else if ok {
        DONE[n % DONE.len()].into()
    } else {
        FAILED[n % FAILED.len()].into()
    }
}

pub fn short(agent: AgentKind) -> &'static str {
    AGENTS.iter().find(|(_, k)| *k == agent).map(|(n, _)| *n).unwrap_or("agent")
}

fn pet_state(m: Mood) -> pets::State {
    match m {
        Mood::Idle => pets::State::Idle,
        Mood::Sleepy => pets::State::Sleeping,
        Mood::Routing => pets::State::Thinking,
        Mood::Working => pets::State::Working,
        Mood::Happy | Mood::Love => pets::State::Success,
        Mood::Sad => pets::State::Error,
    }
}

/// A pet's frame: 6 rows of 16 columns.
/// Satellites: the working agent's colour; they scan the three agents while routing.
fn spark_of(v: &View, f: usize) -> Option<ratatui::style::Color> {
    match (v.mood, v.agent) {
        (Mood::Routing, _) => Some(th::agent(AGENTS[f % 3].0)),
        (_, Some(a)) => Some(th::agent(short(a))),
        (Mood::Love, None) => Some(th::warn()),
        _ => None,
    }
}

fn sprite_of(pet: Kind, v: &View, ms: u128) -> Vec<Line<'static>> {
    let f = (ms / FRAME_MS) as usize;
    pets::frame(pet, pet_state(v.mood), f, spark_of(v, f), pets::Res::detect())
}

/// The current frame as pixels for kitty, with a key that changes only when the image does.
pub fn image(pet: Kind, v: &View, ms: u128) -> (String, usize, usize, Vec<Option<ratatui::style::Color>>) {
    let f = (ms / FRAME_MS) as usize;
    let st = pet_state(v.mood);
    let spark = spark_of(v, f);
    let key = format!("{pet:?}/{st:?}/{}/{spark:?}/{}", f % pets::frames(pet, st), th::index());
    let (w, h, px) = pets::pixels(pet, st, f, spark);
    (key, w, h, px)
}

/// First frame of `kind` in `mood` with `label` below, for the `/companion list` gallery.
pub fn sample(kind: Kind, mood: Mood, label: &str) -> Vec<Line<'static>> {
    let agent = matches!(mood, Mood::Working).then_some(AgentKind::Claude);
    let v = View { mood, agent, say: None };
    let mut l = sprite_of(kind, &v, 0);
    l.push(Line::styled(format!("{label:^w$}", w = WIDTH as usize), Style::default().fg(th::faint())));
    l
}

/// Cut a styled line to `w` columns.
fn fit(line: Line<'static>, w: usize) -> Vec<Span<'static>> {
    let mut out = vec![];
    let mut used = 0;
    for sp in line.spans {
        let sw = sp.content.width();
        if used + sw <= w {
            used += sw;
            out.push(sp);
            continue;
        }
        let mut t = String::new();
        for ch in sp.content.chars() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if used + cw + 1 > w {
                break;
            }
            t.push(ch);
            used += cw;
        }
        t.push('…');
        out.push(Span::styled(t, sp.style));
        break;
    }
    out
}

/// How the header shows the companion.
#[derive(Clone, Copy, PartialEq)]
pub enum Sprite {
    Hidden,
    /// block characters
    Text,
    /// kitty draws it as a picture over these cells, which stay blank
    Image,
}

/// The header at the top of the terminal: the sprite on the left (unless hidden), and beside
/// it `text` (a few short lines) centred on its body, then what the companion says, if anything.
pub fn header(v: &View, kind: Kind, ms: u128, text: Vec<Line<'static>>, width: usize, how: Sprite) -> Vec<Line<'static>> {
    let sprite = how != Sprite::Hidden;
    let sw = if sprite { WIDTH as usize + 2 } else { 0 };
    let art = if how == Sprite::Text { sprite_of(kind, v, ms) } else { vec![] };
    // rows 1–4 hold the robot's body (row 0 its sprout, row 5 its feet)
    let mut rows = vec![Line::raw(""); ROWS];
    let top = usize::from(sprite);
    for (i, l) in text.into_iter().take(ROWS - top - 1).enumerate() {
        rows[top + i] = l;
    }
    if let (true, Some(say)) = (sprite, &v.say) {
        let at = rows.iter().rposition(|l| !l.spans.is_empty()).map_or(top, |i| i + 1).min(ROWS - 1);
        rows[at] = Line::styled(say.clone(), Style::default().fg(th::tone()).add_modifier(Modifier::ITALIC));
    }
    let text = rows;
    (0..ROWS)
        .map(|i| {
            let mut spans: Vec<Span<'static>> = vec![];
            if sprite {
                let l = art.get(i).cloned().unwrap_or_default();
                let w: usize = l.spans.iter().map(|s| s.content.width()).sum();
                spans.extend(l.spans);
                spans.push(Span::raw(" ".repeat(sw.saturating_sub(w))));
            }
            spans.extend(fit(text[i].clone(), width.saturating_sub(sw + 1)));
            Line::from(spans)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn header_rows_fit_the_width() {
        for mood in [Mood::Idle, Mood::Sleepy, Mood::Routing, Mood::Working, Mood::Happy, Mood::Sad, Mood::Love] {
            for ms in [0u128, 250, 500, 4200] {
                let v = View { mood, agent: Some(AgentKind::Codex), say: Some("who's free?".into()) };
                for kind in [Kind::Sprout] {
                    for width in [40usize, 60, 120] {
                        let text = vec![Line::raw("Miso v0.1.0 — claude · codex · agy · permissions edits · a long line"); 3];
                        let lines = header(&v, kind, ms, text, width, if width >= 50 { Sprite::Text } else { Sprite::Hidden });
                        assert_eq!(lines.len(), ROWS);
                        for l in &lines {
                            assert!(text_of(l).width() <= width, "{kind:?} {mood:?} {width}: {:?}", text_of(l));
                        }
                        if width >= 50 {
                            assert!(lines.iter().any(|l| text_of(l).contains("who's free?")), "{kind:?}");
                        }
                    }
                }
            }
        }
        assert_eq!(Kind::parse("sprout"), Some(Kind::Sprout));
        assert_eq!(Kind::parse("penguin"), None);
        assert_eq!(Kind::parse("hop"), None);
    }
}
