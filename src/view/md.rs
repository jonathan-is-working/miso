//! A small markdown renderer: headings, lists, quotes, fenced code, tables, rules and the usual
//! inline marks, word-wrapped to the width given.

use super::csv::Table;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

const CODE_BG: Color = Color::Rgb(40, 44, 52);

/// The rendered lines and, for search, the text of each.
pub struct Rendered {
    pub lines: Vec<Line<'static>>,
    pub plain: Vec<String>,
}

pub fn render(src: &str, width: usize) -> Rendered {
    let width = width.max(20);
    let mut out: Vec<Line<'static>> = Vec::new();
    let mut in_code = false;
    let mut table: Vec<&str> = Vec::new();
    for raw in src.lines() {
        let t = raw.trim_start();
        if !in_code && t.starts_with('|') {
            table.push(t);
            continue;
        }
        flush_table(&mut table, &mut out);
        if t.starts_with("```") || t.starts_with("~~~") {
            in_code = !in_code;
            let lang = t.trim_start_matches(['`', '~']).trim();
            out.push(Line::from(Span::styled(if in_code { format!("┌─ {lang}") } else { "└─".into() }, Style::new().fg(Color::DarkGray))));
            continue;
        }
        if in_code {
            let text = raw.replace('\t', "    ");
            out.push(Line::from(vec![
                Span::styled("│ ", Style::new().fg(Color::DarkGray)),
                Span::styled(text, Style::new().fg(Color::Rgb(200, 205, 150)).bg(CODE_BG)),
            ]));
            continue;
        }
        if t.is_empty() {
            out.push(Line::default());
        } else if let Some((level, text)) = heading(t) {
            let colour = [Color::Rgb(255, 160, 100), Color::Rgb(130, 200, 255), Color::Rgb(150, 220, 150), Color::Rgb(220, 160, 255)]
                [(level - 1).min(3)];
            let style = Style::new().fg(colour).add_modifier(Modifier::BOLD);
            let mut segs = inline(text, style);
            if level == 1 {
                segs.iter_mut().for_each(|(_, s)| *s = s.add_modifier(Modifier::UNDERLINED));
            }
            out.extend(wrap(&segs, width, vec![], vec![]));
        } else if is_rule(t) {
            out.push(Line::from(Span::styled("─".repeat(width.min(80)), Style::new().fg(Color::DarkGray))));
        } else if let Some(rest) = t.strip_prefix('>') {
            let bar = || vec![Span::styled("▎ ", Style::new().fg(Color::DarkGray))];
            out.extend(wrap(&inline(rest.trim_start(), Style::new().add_modifier(Modifier::ITALIC)), width, bar(), bar()));
        } else if let Some((indent, bullet, text)) = list_item(raw) {
            let pad = " ".repeat(indent);
            let first = vec![Span::raw(pad.clone()), Span::styled(format!("{bullet} "), Style::new().fg(Color::Cyan))];
            let rest = vec![Span::raw(format!("{pad}{}", " ".repeat(bullet.chars().count() + 1)))];
            out.extend(wrap(&inline(text, Style::new()), width, first, rest));
        } else {
            out.extend(wrap(&inline(t, Style::new()), width, vec![], vec![]));
        }
    }
    flush_table(&mut table, &mut out);
    let plain = out.iter().map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>()).collect();
    Rendered { lines: out, plain }
}

/// The cells of a `| a | b |` row.
fn cells(row: &str) -> Vec<String> {
    let t = row.trim();
    let t = t.strip_prefix('|').unwrap_or(t);
    let t = t.strip_suffix('|').unwrap_or(t);
    t.split('|').map(|c| c.trim().replace("\\|", "|")).collect()
}

/// `| --- | :-: |`
fn is_separator(row: &str) -> bool {
    let c = cells(row);
    !c.is_empty() && c.iter().all(|x| !x.is_empty() && x.contains('-') && x.chars().all(|ch| matches!(ch, '-' | ':' | ' ')))
}

/// The pending `|` lines as an aligned table (the same one `miso view` gives a CSV file): the
/// first row is the header, the separator row is dropped.
fn flush_table(pending: &mut Vec<&str>, out: &mut Vec<Line<'static>>) {
    if pending.is_empty() {
        return;
    }
    let rows: Vec<Vec<String>> = pending.drain(..).filter(|r| !is_separator(r)).map(cells).collect();
    let t = Table::new(rows);
    for r in 0..t.rows.len() {
        out.push(t.line(r, 0, 0));
        if r == 0 {
            out.push(t.rule(0, 0));
        }
    }
}

fn heading(t: &str) -> Option<(usize, &str)> {
    let n = t.chars().take_while(|c| *c == '#').count();
    (1..=6).contains(&n).then(|| t[n..].strip_prefix(' ').map(|r| (n, r.trim()))).flatten()
}

fn is_rule(t: &str) -> bool {
    let s: String = t.chars().filter(|c| !c.is_whitespace()).collect();
    s.len() >= 3 && ["-", "*", "_"].iter().any(|m| s.chars().all(|c| m.starts_with(c)))
}

fn list_item(raw: &str) -> Option<(usize, String, &str)> {
    let indent = raw.len() - raw.trim_start().len();
    let t = raw.trim_start();
    for m in ["- ", "* ", "+ "] {
        if let Some(r) = t.strip_prefix(m) {
            let (b, r) = match r.strip_prefix("[ ] ") {
                Some(r) => ("☐", r),
                None => match r.strip_prefix("[x] ").or_else(|| r.strip_prefix("[X] ")) {
                    Some(r) => ("☑", r),
                    None => ("•", r),
                },
            };
            return Some((indent, b.into(), r));
        }
    }
    let n = t.chars().take_while(char::is_ascii_digit).count();
    if n > 0 && n <= 9 {
        if let Some(r) = t[n..].strip_prefix(". ").or_else(|| t[n..].strip_prefix(") ")) {
            return Some((indent, format!("{}.", &t[..n]), r));
        }
    }
    None
}

/// Inline marks to styled segments. `base` is the style of plain text.
pub fn inline(s: &str, base: Style) -> Vec<(String, Style)> {
    let ch: Vec<char> = s.chars().collect();
    let mut out: Vec<(String, Style)> = Vec::new();
    let mut buf = String::new();
    let flush = |buf: &mut String, out: &mut Vec<(String, Style)>, st: Style| {
        if !buf.is_empty() {
            out.push((std::mem::take(buf), st));
        }
    };
    let find =
        |from: usize, pat: &[char]| -> Option<usize> { (from..ch.len().saturating_sub(pat.len() - 1)).find(|&i| ch[i..].starts_with(pat)) };
    let mut i = 0;
    while i < ch.len() {
        let c = ch[i];
        if c == '\\' && i + 1 < ch.len() && ch[i + 1].is_ascii_punctuation() {
            buf.push(ch[i + 1]);
            i += 2;
        } else if c == '`' {
            if let Some(e) = find(i + 1, &['`']) {
                flush(&mut buf, &mut out, base);
                out.push((ch[i + 1..e].iter().collect(), Style::new().fg(Color::Rgb(230, 200, 120)).bg(CODE_BG)));
                i = e + 1;
                continue;
            }
            buf.push(c);
            i += 1;
        } else if (c == '*' || c == '_') && ch.get(i + 1) == Some(&c) {
            if let Some(e) = find(i + 2, &[c, c]).filter(|e| *e > i + 2) {
                flush(&mut buf, &mut out, base);
                let inner: String = ch[i + 2..e].iter().collect();
                out.extend(inline(&inner, base.add_modifier(Modifier::BOLD)));
                i = e + 2;
                continue;
            }
            buf.push(c);
            i += 1;
        } else if (c == '*' || c == '_') && ch.get(i + 1).is_some_and(|n| !n.is_whitespace()) && (i == 0 || !ch[i - 1].is_alphanumeric()) {
            if let Some(e) = find(i + 1, &[c]).filter(|e| *e > i + 1 && !ch[e - 1].is_whitespace()) {
                flush(&mut buf, &mut out, base);
                let inner: String = ch[i + 1..e].iter().collect();
                out.extend(inline(&inner, base.add_modifier(Modifier::ITALIC)));
                i = e + 1;
                continue;
            }
            buf.push(c);
            i += 1;
        } else if c == '[' {
            if let Some(mid) = find(i + 1, &[']', '(']) {
                if let Some(end) = find(mid + 2, &[')']) {
                    flush(&mut buf, &mut out, base);
                    let text: String = ch[i + 1..mid].iter().collect();
                    let url: String = ch[mid + 2..end].iter().collect();
                    let link = base.fg(Color::Rgb(110, 170, 255)).add_modifier(Modifier::UNDERLINED);
                    out.extend(inline(&text, link));
                    out.push((format!(" ({url})"), Style::new().fg(Color::DarkGray)));
                    i = end + 1;
                    continue;
                }
            }
            buf.push(c);
            i += 1;
        } else {
            buf.push(c);
            i += 1;
        }
    }
    flush(&mut buf, &mut out, base);
    out
}

/// Greedy word wrap of styled segments; `first` / `rest` prefix the first and following lines.
fn wrap(segs: &[(String, Style)], width: usize, first: Vec<Span<'static>>, rest: Vec<Span<'static>>) -> Vec<Line<'static>> {
    let w = |sp: &[Span]| sp.iter().map(|s| s.content.chars().count()).sum::<usize>();
    let mut lines = vec![];
    let mut cur = first;
    let mut used = w(&cur);
    let prefix_w = w(&rest);
    let mut line_has_text = false;
    for (text, st) in segs {
        for (n, word) in text.split(' ').enumerate() {
            let sep = n > 0;
            let wl = word.chars().count();
            if line_has_text && used + usize::from(sep) + wl > width {
                lines.push(Line::from(std::mem::replace(&mut cur, rest.clone())));
                used = prefix_w;
                line_has_text = false;
            } else if sep && line_has_text {
                cur.push(Span::styled(" ", *st));
                used += 1;
            }
            if !word.is_empty() {
                cur.push(Span::styled(word.to_string(), *st));
                used += wl;
                line_has_text = true;
            }
        }
    }
    lines.push(Line::from(cur));
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text(l: &Line) -> String {
        l.spans.iter().map(|s| s.content.as_ref()).collect()
    }

    #[test]
    fn headings_are_bold_and_coloured() {
        let r = render("# Title\n\n## Sub", 60);
        assert_eq!(text(&r.lines[0]), "Title");
        let s = r.lines[0].spans[0].style;
        assert!(s.add_modifier.contains(Modifier::BOLD) && s.fg.is_some());
        assert_ne!(r.lines[0].spans[0].style.fg, r.lines[2].spans[0].style.fg);
    }

    #[test]
    fn code_blocks_keep_their_text_and_ignore_marks() {
        let r = render("```rust\nlet a = **b**;\n```", 60);
        assert_eq!(r.plain, ["┌─ rust", "│ let a = **b**;", "└─"]);
        assert_eq!(r.lines[1].spans[1].style.bg, Some(CODE_BG));
    }

    #[test]
    fn lists_quotes_and_rules() {
        let r = render("- one\n  - nested\n1. first\n- [x] done\n> quoted\n---", 60);
        assert_eq!(r.plain, ["• one", "  • nested", "1. first", "☑ done", "▎ quoted", &"─".repeat(60)]);
    }

    #[test]
    fn tables_are_aligned_with_a_rule_under_the_header() {
        let r = render("intro\n\n| name | qty |\n|:--|--:|\n| apple | 3 |\n| kiwi | 12 |\n\nafter", 80);
        let p: Vec<String> = r.plain.iter().map(|s| s.trim_end().to_string()).collect();
        let i = p.iter().position(|l| l.contains("name")).unwrap();
        assert!(p[i + 1].contains('┼') && !p.iter().any(|l| l.contains("--")), "{p:?}");
        assert_eq!(p[i + 2].find("3"), p[i + 3].find("12").map(|c| c + 1), "numbers align right: {p:?}");
        assert!(p[i + 2].contains("apple") && p[i + 3].contains("kiwi") && p.last().unwrap() == "after", "{p:?}");
        let code = render("```\n| a | b |\n```", 80);
        assert!(code.plain.iter().any(|l| l.contains("| a | b |")), "a table in a code block stays text");
    }

    #[test]
    fn inline_marks_and_links() {
        let segs = inline("a **b** *c* `d` [e](http://x) \\*f", Style::new());
        let t: String = segs.iter().map(|(s, _)| s.as_str()).collect();
        assert_eq!(t, "a b c d e (http://x) *f");
        assert!(segs.iter().any(|(s, st)| s == "b" && st.add_modifier.contains(Modifier::BOLD)));
        assert!(segs.iter().any(|(s, st)| s == "c" && st.add_modifier.contains(Modifier::ITALIC)));
        assert!(segs.iter().any(|(s, st)| s == "e" && st.add_modifier.contains(Modifier::UNDERLINED)));
        // an unmatched mark stays literal
        let t: String = inline("2 * 3 and a_b", Style::new()).iter().map(|(s, _)| s.clone()).collect();
        assert_eq!(t, "2 * 3 and a_b");
    }

    #[test]
    fn long_paragraphs_wrap_at_word_boundaries_and_lists_hang() {
        let r = render("aaa bbb ccc ddd eee fff ggg hhh iii jjj kkk lll", 20);
        assert!(r.plain.len() >= 3 && r.plain.iter().all(|l| l.chars().count() <= 20), "{:?}", r.plain);
        let r = render("- aaa bbb ccc ddd eee fff ggg hhh iii jjj", 20);
        assert!(r.plain[0].starts_with("• ") && r.plain[1].starts_with("  "), "{:?}", r.plain);
    }
}
