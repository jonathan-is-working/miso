//! Vim keys for the input box (`/vim on|off`, on by default): Normal and Insert modes over
//! the multi-line prompt, the way vim users expect it (counts, operators + motions, text
//! objects, registers, undo/redo, `.` repeat). Insert-mode typing stays with the chat's
//! own line editor; this module only takes over in Normal mode and on `Esc`.
//!
//! Normal mode: `h l 0 ^ $ w b e W B E f F t T ; , gg G j k` motions · `x X D C s S r ~ J`
//! · `d c y` + motion, `dd cc yy`, `iw aw` objects · `p P` · `u` `Ctrl-r` · `.` · counts ·
//! `i a I A o O` insert · `Enter` send · `:` starts a `/` command.

use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Mode {
    Insert,
    Normal,
}

/// What the chat should do after a key.
#[derive(Debug, PartialEq)]
pub enum Out {
    /// Consumed by vim.
    Handled,
    /// Not a vim key here: the chat handles it (insert typing, Ctrl keys, arrows…).
    Pass,
    Submit,
    /// `j` / `k` past the first or last line: browse message history (-1 older, +1 newer).
    History(isize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Class {
    Space,
    Word,
    Punct,
}

fn class(c: char, big: bool) -> Class {
    if c.is_whitespace() {
        Class::Space
    } else if big || c.is_alphanumeric() || c == '_' {
        Class::Word
    } else {
        Class::Punct
    }
}

pub struct Vim {
    pub mode: Mode,
    /// Keys of the command being typed (count, operator, `f` target…).
    pending: Vec<KeyEvent>,
    /// Unnamed register; `true` when it holds whole lines.
    reg: (String, bool),
    undo: Vec<(Vec<char>, usize)>,
    redo: Vec<(Vec<char>, usize)>,
    last_find: Option<(char, char)>,
    /// Keys of the last change, for `.`.
    last_change: Vec<KeyEvent>,
    replaying: bool,
}

impl Default for Vim {
    fn default() -> Self {
        Vim {
            mode: Mode::Insert,
            pending: vec![],
            reg: (String::new(), false),
            undo: vec![],
            redo: vec![],
            last_find: None,
            last_change: vec![],
            replaying: false,
        }
    }
}

/// Start and end (exclusive of '\n') of the line containing `i`.
fn line_bounds(b: &[char], i: usize) -> (usize, usize) {
    let i = i.min(b.len());
    let s = b[..i].iter().rposition(|&c| c == '\n').map_or(0, |p| p + 1);
    let e = b[i..].iter().position(|&c| c == '\n').map_or(b.len(), |p| i + p);
    (s, e)
}

impl Vim {
    /// Pending command text, shown next to the mode pill (e.g. "2d").
    pub fn pending_text(&self) -> String {
        self.pending
            .iter()
            .map(|k| match k.code {
                KeyCode::Char(c) => c.to_string(),
                _ => String::new(),
            })
            .collect()
    }

    pub fn reset(&mut self) {
        self.mode = Mode::Insert;
        self.pending.clear();
    }

    fn snapshot(&mut self, b: &[char], cur: usize) {
        if self.undo.last().is_some_and(|(u, _)| u == b) {
            return;
        }
        self.undo.push((b.to_vec(), cur));
        if self.undo.len() > 200 {
            self.undo.remove(0);
        }
        self.redo.clear();
    }

    fn enter_insert(&mut self, b: &[char], cur: usize) {
        self.snapshot(b, cur);
        self.mode = Mode::Insert;
    }

    /// Keep the Normal-mode cursor on a character of its line.
    fn clamp(b: &[char], cur: &mut usize) {
        let (s, e) = line_bounds(b, *cur);
        if e > s && *cur >= e {
            *cur = e - 1;
        }
        *cur = (*cur).max(s).min(b.len());
    }

    pub fn key(&mut self, k: &KeyEvent, b: &mut Vec<char>, cur: &mut usize) -> Out {
        let ctrl = k.modifiers.contains(KeyModifiers::CONTROL);
        if self.mode == Mode::Insert {
            let esc = k.code == KeyCode::Esc || (ctrl && k.code == KeyCode::Char('['));
            if esc {
                self.mode = Mode::Normal;
                let (s, _) = line_bounds(b, *cur);
                if *cur > s {
                    *cur -= 1;
                }
                Self::clamp(b, cur);
                return Out::Handled;
            }
            return Out::Pass;
        }
        // ── Normal mode ──
        if ctrl {
            return match k.code {
                KeyCode::Char('r') => {
                    self.redo_(b, cur);
                    Out::Handled
                }
                _ => Out::Pass,
            };
        }
        match k.code {
            KeyCode::Enter if self.pending.is_empty() => return Out::Submit,
            KeyCode::Esc if !self.pending.is_empty() => {
                self.pending.clear();
                return Out::Handled;
            }
            KeyCode::Char(_) => {}
            KeyCode::Left => return self.key(&KeyEvent::from(KeyCode::Char('h')), b, cur),
            KeyCode::Right => return self.key(&KeyEvent::from(KeyCode::Char('l')), b, cur),
            KeyCode::Home => return self.key(&KeyEvent::from(KeyCode::Char('0')), b, cur),
            KeyCode::End => return self.key(&KeyEvent::from(KeyCode::Char('$')), b, cur),
            KeyCode::Backspace => return self.key(&KeyEvent::from(KeyCode::Char('h')), b, cur),
            KeyCode::Delete => return self.key(&KeyEvent::from(KeyCode::Char('x')), b, cur),
            KeyCode::Up if self.pending.is_empty() => return self.key(&KeyEvent::from(KeyCode::Char('k')), b, cur),
            KeyCode::Down if self.pending.is_empty() => return self.key(&KeyEvent::from(KeyCode::Char('j')), b, cur),
            _ => return Out::Pass,
        }
        self.pending.push(*k);
        let keys: Vec<char> = self.pending.iter().filter_map(|k| if let KeyCode::Char(c) = k.code { Some(c) } else { None }).collect();
        match self.run(&keys, b, cur) {
            Step::More => Out::Handled,
            Step::Done { change, out } => {
                if change && !self.replaying {
                    self.last_change = std::mem::take(&mut self.pending);
                } else {
                    self.pending.clear();
                }
                if self.mode == Mode::Normal {
                    Self::clamp(b, cur);
                }
                out
            }
        }
    }

    /// Interpret the pending keys. Grammar: [count] (command | operator [count] (motion | object)).
    fn run(&mut self, keys: &[char], b: &mut Vec<char>, cur: &mut usize) -> Step {
        let mut i = 0;
        let mut count = 0usize;
        while i < keys.len() && keys[i].is_ascii_digit() && !(keys[i] == '0' && count == 0) {
            count = count * 10 + keys[i].to_digit(10).unwrap_or(0) as usize;
            i += 1;
        }
        if i == keys.len() {
            return Step::More;
        }
        let n = count.max(1);
        let c = keys[i];
        let rest = &keys[i + 1..];
        let done = |change: bool| Step::Done { change, out: Out::Handled };
        match c {
            'd' | 'c' | 'y' => {
                let Some(range) = self.operator_range(c, rest, n, b, *cur) else {
                    return if self.incomplete(c, rest) { Step::More } else { done(false) };
                };
                let ((s, e), linewise) = range;
                let mut text: String = b[s..e].iter().collect();
                if linewise {
                    // registers hold whole lines without their separating newline
                    text = text.strip_suffix('\n').or_else(|| text.strip_prefix('\n')).unwrap_or(&text).to_string();
                }
                self.reg = (text, linewise);
                if c == 'y' {
                    *cur = s.min(b.len());
                    return done(false);
                }
                self.snapshot(b, *cur);
                b.drain(s..e);
                *cur = s.min(b.len());
                if c == 'c' {
                    if linewise {
                        // keep an empty line to type on
                        b.insert(*cur, '\n');
                        if *cur + 1 == b.len() || b.len() == 1 {
                            b.remove(*cur);
                        }
                    }
                    self.mode = Mode::Insert;
                }
                done(true)
            }
            'i' | 'a' | 'I' | 'A' | 'o' | 'O' | 's' | 'S' | 'C' => {
                self.enter_insert(b, *cur);
                let (ls, le) = line_bounds(b, *cur);
                match c {
                    'a' => *cur = (*cur + 1).min(le),
                    'I' => *cur = ls + b[ls..le].iter().take_while(|c| c.is_whitespace()).count(),
                    'A' => *cur = le,
                    'o' => {
                        b.insert(le, '\n');
                        *cur = le + 1;
                    }
                    'O' => {
                        b.insert(ls, '\n');
                        *cur = ls;
                    }
                    's' => {
                        let e = (*cur + n).min(le);
                        self.reg = (b[*cur..e].iter().collect(), false);
                        b.drain(*cur..e);
                    }
                    'S' => {
                        self.reg = (b[ls..le].iter().collect(), true);
                        b.drain(ls..le);
                        *cur = ls;
                    }
                    'C' => {
                        self.reg = (b[*cur..le].iter().collect(), false);
                        b.drain(*cur..le);
                    }
                    _ => {}
                }
                Step::Done { change: false, out: Out::Handled }
            }
            'x' | 'X' => {
                let (ls, le) = line_bounds(b, *cur);
                let (s, e) = if c == 'x' { (*cur, (*cur + n).min(le)) } else { ((*cur).saturating_sub(n).max(ls), *cur) };
                if s < e {
                    self.snapshot(b, *cur);
                    self.reg = (b[s..e].iter().collect(), false);
                    b.drain(s..e);
                    *cur = s;
                }
                done(true)
            }
            'D' => {
                let (_, le) = line_bounds(b, *cur);
                self.snapshot(b, *cur);
                self.reg = (b[*cur..le].iter().collect(), false);
                b.drain(*cur..le);
                done(true)
            }
            'r' => {
                let Some(&ch) = rest.first() else { return Step::More };
                let (_, le) = line_bounds(b, *cur);
                if *cur + n <= le {
                    self.snapshot(b, *cur);
                    for j in 0..n {
                        b[*cur + j] = ch;
                    }
                    *cur += n - 1;
                }
                done(true)
            }
            '~' => {
                let (_, le) = line_bounds(b, *cur);
                self.snapshot(b, *cur);
                for _ in 0..n {
                    if *cur >= le {
                        break;
                    }
                    let ch = b[*cur];
                    b[*cur] =
                        if ch.is_lowercase() { ch.to_uppercase().next().unwrap_or(ch) } else { ch.to_lowercase().next().unwrap_or(ch) };
                    *cur += 1;
                }
                done(true)
            }
            'J' => {
                self.snapshot(b, *cur);
                for _ in 0..n.max(1) {
                    let (_, le) = line_bounds(b, *cur);
                    if le >= b.len() {
                        break;
                    }
                    // join with the next line: one space, leading blanks dropped
                    let mut e = le + 1;
                    while e < b.len() && b[e] == ' ' {
                        e += 1;
                    }
                    b.splice(le..e, [' ']);
                    *cur = le;
                }
                done(true)
            }
            'p' | 'P' => {
                let (text, linewise) = self.reg.clone();
                if text.is_empty() {
                    return done(false);
                }
                self.snapshot(b, *cur);
                let chunk: String = text.repeat(n);
                if linewise {
                    let (ls, le) = line_bounds(b, *cur);
                    let at = if c == 'p' { le } else { ls };
                    let ins: Vec<char> =
                        if c == 'p' { format!("\n{chunk}").chars().collect() } else { format!("{chunk}\n").chars().collect() };
                    b.splice(at..at, ins);
                    *cur = if c == 'p' { le + 1 } else { ls };
                } else {
                    let at = if c == 'p' && !b.is_empty() { (*cur + 1).min(b.len()) } else { *cur };
                    let ins: Vec<char> = chunk.chars().collect();
                    let len = ins.len();
                    b.splice(at..at, ins);
                    *cur = at + len - 1;
                }
                done(true)
            }
            'u' => {
                for _ in 0..n {
                    self.undo_(b, cur);
                }
                done(false)
            }
            '.' => {
                let keys = self.last_change.clone();
                self.pending.clear();
                self.replaying = true;
                for _ in 0..n {
                    for k in &keys {
                        self.key(k, b, cur);
                    }
                }
                self.replaying = false;
                Step::Done { change: false, out: Out::Handled }
            }
            ':' => {
                self.snapshot(b, *cur);
                b.clear();
                b.push('/');
                *cur = 1;
                self.mode = Mode::Insert;
                done(false)
            }
            'j' | 'k' => {
                let down = c == 'j';
                for _ in 0..n {
                    let (ls, le) = line_bounds(b, *cur);
                    let col = *cur - ls;
                    if down {
                        if le >= b.len() {
                            return Step::Done { change: false, out: Out::History(1) };
                        }
                        let (ns, ne) = line_bounds(b, le + 1);
                        *cur = (ns + col).min(ne.saturating_sub(1).max(ns));
                    } else {
                        if ls == 0 {
                            return Step::Done { change: false, out: Out::History(-1) };
                        }
                        let (ps, pe) = line_bounds(b, ls - 1);
                        *cur = (ps + col).min(pe.saturating_sub(1).max(ps));
                    }
                }
                done(false)
            }
            _ => match self.motion(c, rest, n, b, *cur) {
                Motion::More => Step::More,
                Motion::None => done(false),
                Motion::To(p, _) => {
                    *cur = p.min(b.len());
                    done(false)
                }
            },
        }
    }

    fn incomplete(&self, op: char, rest: &[char]) -> bool {
        let r: String = rest.iter().filter(|c| !c.is_ascii_digit()).collect();
        matches!(r.as_str(), "" | "i" | "a" | "f" | "F" | "t" | "T" | "g") && rest.first() != Some(&op)
    }

    /// Range of `op` + motion/object, and whether it is linewise.
    fn operator_range(&mut self, op: char, rest: &[char], n: usize, b: &[char], cur: usize) -> Option<((usize, usize), bool)> {
        let mut i = 0;
        let mut count = 0usize;
        while i < rest.len() && rest[i].is_ascii_digit() && !(rest[i] == '0' && count == 0) {
            count = count * 10 + rest[i].to_digit(10).unwrap_or(0) as usize;
            i += 1;
        }
        let n = n * count.max(1);
        let m = *rest.get(i)?;
        let after = &rest[i + 1..];
        if m == op {
            // dd / cc / yy: n whole lines
            let (ls, _) = line_bounds(b, cur);
            let mut le = ls;
            for _ in 0..n {
                let (_, e) = line_bounds(b, le);
                le = if e < b.len() { e + 1 } else { e };
            }
            // a last line takes its preceding newline instead
            let s = if le == b.len() && ls > 0 && op == 'd' { ls - 1 } else { ls };
            let e = if op == 'c' && le > ls && b.get(le - 1) == Some(&'\n') { le - 1 } else { le };
            return Some(((s, e), op != 'c'));
        }
        if m == 'i' || m == 'a' {
            let obj = *after.first()?;
            if obj != 'w' && obj != 'W' {
                return None;
            }
            return Some((word_object(b, cur, m == 'a', obj == 'W'), false));
        }
        // `cw` behaves like `ce` (vim)
        let m2 = if op == 'c' && (m == 'w' || m == 'W') && b.get(cur).is_some_and(|c| !c.is_whitespace()) {
            if m == 'w' {
                'e'
            } else {
                'E'
            }
        } else {
            m
        };
        match self.motion(m2, after, n, b, cur) {
            Motion::To(p, inclusive) => {
                let (s, e) = if p >= cur { (cur, if inclusive { p + 1 } else { p }) } else { (p, cur) };
                Some(((s.min(b.len()), e.min(b.len())), false))
            }
            _ => None,
        }
    }

    fn motion(&mut self, c: char, rest: &[char], n: usize, b: &[char], cur: usize) -> Motion {
        let (ls, le) = line_bounds(b, cur);
        let mut p = cur;
        match c {
            'h' => Motion::To(cur.saturating_sub(n).max(ls), false),
            'l' => Motion::To((cur + n).min(le), false),
            '0' => Motion::To(ls, false),
            '^' => Motion::To(ls + b[ls..le].iter().take_while(|c| c.is_whitespace()).count(), false),
            '$' => Motion::To(le.saturating_sub(1).max(ls), true),
            'w' | 'W' => {
                for _ in 0..n {
                    p = next_word(b, p, c == 'W');
                }
                Motion::To(p, false)
            }
            'b' | 'B' => {
                for _ in 0..n {
                    p = prev_word(b, p, c == 'B');
                }
                Motion::To(p, false)
            }
            'e' | 'E' => {
                for _ in 0..n {
                    p = word_end(b, p, c == 'E');
                }
                Motion::To(p, true)
            }
            'G' => Motion::To(b.len().saturating_sub(1), true),
            'g' => match rest.first() {
                None => Motion::More,
                Some('g') => Motion::To(0, false),
                _ => Motion::None,
            },
            'f' | 'F' | 't' | 'T' => {
                let Some(&target) = rest.first() else { return Motion::More };
                self.last_find = Some((c, target));
                find(b, cur, c, target, n).map_or(Motion::None, |p| Motion::To(p, matches!(c, 'f' | 't')))
            }
            ';' | ',' => {
                let Some((k, t)) = self.last_find else { return Motion::None };
                let k = if c == ';' {
                    k
                } else {
                    match k {
                        'f' => 'F',
                        'F' => 'f',
                        't' => 'T',
                        _ => 't',
                    }
                };
                find(b, cur, k, t, n).map_or(Motion::None, |p| Motion::To(p, matches!(k, 'f' | 't')))
            }
            _ => Motion::None,
        }
    }

    fn undo_(&mut self, b: &mut Vec<char>, cur: &mut usize) {
        if let Some((prev, c)) = self.undo.pop() {
            self.redo.push((std::mem::replace(b, prev), *cur));
            *cur = c.min(b.len());
        }
    }

    fn redo_(&mut self, b: &mut Vec<char>, cur: &mut usize) {
        if let Some((next, c)) = self.redo.pop() {
            self.undo.push((std::mem::replace(b, next), *cur));
            *cur = c.min(b.len());
        }
    }
}

enum Step {
    More,
    Done { change: bool, out: Out },
}

enum Motion {
    More,
    None,
    /// Target position; `true` when the motion is inclusive for operators.
    To(usize, bool),
}

fn next_word(b: &[char], mut p: usize, big: bool) -> usize {
    if p >= b.len() {
        return b.len();
    }
    let start = class(b[p], big);
    while p < b.len() && class(b[p], big) == start && start != Class::Space {
        p += 1;
    }
    while p < b.len() && class(b[p], big) == Class::Space {
        p += 1;
    }
    p
}

fn prev_word(b: &[char], mut p: usize, big: bool) -> usize {
    if p == 0 {
        return 0;
    }
    p -= 1;
    while p > 0 && class(b[p], big) == Class::Space {
        p -= 1;
    }
    let k = class(b[p], big);
    while p > 0 && class(b[p - 1], big) == k {
        p -= 1;
    }
    p
}

fn word_end(b: &[char], mut p: usize, big: bool) -> usize {
    if b.is_empty() {
        return 0;
    }
    p += 1;
    while p < b.len() && class(b[p], big) == Class::Space {
        p += 1;
    }
    if p >= b.len() {
        return b.len() - 1;
    }
    let k = class(b[p], big);
    while p + 1 < b.len() && class(b[p + 1], big) == k {
        p += 1;
    }
    p
}

/// `iw` / `aw` (and `iW` / `aW`) around `cur`.
fn word_object(b: &[char], cur: usize, around: bool, big: bool) -> (usize, usize) {
    if b.is_empty() {
        return (0, 0);
    }
    let cur = cur.min(b.len() - 1);
    let k = class(b[cur], big);
    let mut s = cur;
    while s > 0 && class(b[s - 1], big) == k && b[s - 1] != '\n' {
        s -= 1;
    }
    let mut e = cur + 1;
    while e < b.len() && class(b[e], big) == k && b[e] != '\n' {
        e += 1;
    }
    if around {
        let e2 = (e..b.len()).find(|&i| b[i] != ' ').unwrap_or(b.len());
        if e2 > e {
            return (s, e2);
        }
        let s2 = (0..s).rev().find(|&i| b[i] != ' ').map_or(0, |i| i + 1);
        return (s2, e);
    }
    (s, e)
}

fn find(b: &[char], cur: usize, kind: char, target: char, n: usize) -> Option<usize> {
    let (ls, le) = line_bounds(b, cur);
    let mut p = cur;
    for _ in 0..n {
        p = match kind {
            'f' | 't' => ((p + 1).min(le)..le).find(|&i| b[i] == target)?,
            _ => (ls..p).rev().find(|&i| b[i] == target)?,
        };
        if kind == 't' {
            p -= 1;
        } else if kind == 'T' {
            p += 1;
        }
    }
    Some(p)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Feed keys to a Normal-mode editor; `<esc>` and `<cr>` are recognized.
    fn run(start: &str, cur: usize, keys: &str) -> (String, usize, Mode) {
        let mut v = Vim { mode: Mode::Normal, ..Default::default() };
        let mut b: Vec<char> = start.chars().collect();
        let mut c = cur;
        let mut it = keys.chars().peekable();
        while let Some(ch) = it.next() {
            let k = if ch == '<' {
                let name: String = it.by_ref().take_while(|&c| c != '>').collect();
                match name.as_str() {
                    "esc" => KeyEvent::from(KeyCode::Esc),
                    "cr" => KeyEvent::from(KeyCode::Enter),
                    "c-r" => KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL),
                    _ => panic!("{name}"),
                }
            } else {
                KeyEvent::from(KeyCode::Char(ch))
            };
            if v.key(&k, &mut b, &mut c) == Out::Pass && v.mode == Mode::Insert {
                if let KeyCode::Char(ch) = k.code {
                    b.insert(c, ch);
                    c += 1;
                }
            }
        }
        (b.into_iter().collect(), c, v.mode)
    }

    #[test]
    fn motions_and_deletes() {
        assert_eq!(run("hello world foo", 0, "w").1, 6);
        assert_eq!(run("hello world foo", 0, "2w").1, 12);
        assert_eq!(run("hello world foo", 12, "b").1, 6);
        assert_eq!(run("hello world foo", 0, "e").1, 4);
        assert_eq!(run("hello world foo", 0, "$").1, 14);
        assert_eq!(run("a.b c", 0, "W").1, 4);
        assert_eq!(run("hello world", 0, "dw").0, "world");
        assert_eq!(run("hello world", 0, "cwbye<esc>").0, "bye world");
        assert_eq!(run("hello world", 3, "diw").0, " world");
        assert_eq!(run("hello world", 3, "daw").0, "world");
        assert_eq!(run("hello world", 0, "d$").0, "");
        assert_eq!(run("hello world", 0, "3x").0, "lo world");
        assert_eq!(run("hello world", 5, "D").0, "hello");
        assert_eq!(run("a,b,c", 0, "dt,").0, ",b,c");
        assert_eq!(run("a,b,c", 0, "df,;").0, "b,c");
        assert_eq!(run("a,b,c", 0, "f,;").1, 3);
    }

    #[test]
    fn lines_insert_paste_undo_repeat() {
        assert_eq!(run("one\ntwo\nthree", 5, "dd").0, "one\nthree");
        assert_eq!(run("one\ntwo", 5, "dd").0, "one");
        assert_eq!(run("one\ntwo", 0, "yyp").0, "one\none\ntwo");
        assert_eq!(run("one", 0, "oz<esc>").0, "one\nz");
        assert_eq!(run("one", 0, "Az<esc>").0, "onez");
        assert_eq!(run("one", 2, "Iz<esc>").0, "zone");
        assert_eq!(run("ab", 0, "xp").0, "ba");
        assert_eq!(run("one two", 0, "dwu").0, "one two");
        assert_eq!(run("one two", 0, "dwu<c-r>").0, "two");
        assert_eq!(run("a b c d", 0, "dw..").0, "d");
        assert_eq!(run("abc", 0, "~~").0, "ABc");
        assert_eq!(run("abc", 0, "rz").0, "zbc");
        assert_eq!(run("one\n  two", 0, "J").0, "one two");
        assert_eq!(run("one two", 4, "ccnew<esc>").0, "new");
        assert_eq!(run("x", 0, ":").0, "/");
    }

    #[test]
    fn esc_enter_history_and_pass() {
        let mut v = Vim::default();
        let mut b: Vec<char> = "hi".chars().collect();
        let mut c = 2;
        assert_eq!(v.key(&KeyEvent::from(KeyCode::Char('x')), &mut b, &mut c), Out::Pass);
        assert_eq!(v.key(&KeyEvent::from(KeyCode::Esc), &mut b, &mut c), Out::Handled);
        assert_eq!((v.mode, c), (Mode::Normal, 1));
        assert_eq!(v.key(&KeyEvent::from(KeyCode::Char('k')), &mut b, &mut c), Out::History(-1));
        assert_eq!(v.key(&KeyEvent::from(KeyCode::Enter), &mut b, &mut c), Out::Submit);
        assert_eq!(v.key(&KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL), &mut b, &mut c), Out::Pass);
        assert_eq!(run("hi", 0, "2").2, Mode::Normal);
    }
}
