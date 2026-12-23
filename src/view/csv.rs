//! CSV / TSV: parsing (quotes, embedded separators and newlines) and an aligned table.

use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

pub const MAX_COL: usize = 40;

pub fn parse(src: &str, delim: u8) -> Vec<Vec<String>> {
    let d = delim as char;
    let mut rows = vec![];
    let mut row: Vec<String> = vec![];
    let mut cell = String::new();
    let mut quoted = false;
    let mut it = src.chars().peekable();
    while let Some(c) = it.next() {
        if quoted {
            if c == '"' {
                if it.peek() == Some(&'"') {
                    cell.push('"');
                    it.next();
                } else {
                    quoted = false;
                }
            } else {
                cell.push(c);
            }
        } else if c == '"' && cell.is_empty() {
            quoted = true;
        } else if c == d {
            row.push(std::mem::take(&mut cell));
        } else if c == '\n' || c == '\r' {
            if c == '\r' && it.peek() == Some(&'\n') {
                it.next();
            }
            row.push(std::mem::take(&mut cell));
            rows.push(std::mem::take(&mut row));
        } else {
            cell.push(c);
        }
    }
    if !cell.is_empty() || !row.is_empty() {
        row.push(cell);
        rows.push(row);
    }
    rows
}

fn clean(s: &str) -> String {
    s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect()
}

pub struct Table {
    pub rows: Vec<Vec<String>>,
    pub widths: Vec<usize>,
}

impl Table {
    pub fn new(rows: Vec<Vec<String>>) -> Table {
        let n = rows.iter().map(Vec::len).max().unwrap_or(0);
        let widths = (0..n)
            .map(|c| rows.iter().filter_map(|r| r.get(c)).map(|s| clean(s).chars().count()).max().unwrap_or(0).clamp(1, MAX_COL))
            .collect();
        Table { rows, widths }
    }

    pub fn row_text(&self, r: usize) -> String {
        self.rows[r].join(" ")
    }

    fn cell(&self, r: usize, c: usize) -> String {
        let s = clean(self.rows[r].get(c).map(String::as_str).unwrap_or(""));
        let w = self.widths[c];
        let n = s.chars().count();
        if n > w {
            let mut t: String = s.chars().take(w - 1).collect();
            t.push('…');
            t
        } else {
            let numeric = !s.is_empty() && s.parse::<f64>().is_ok();
            if numeric {
                format!("{s:>w$}")
            } else {
                format!("{s:<w$}")
            }
        }
    }

    /// One row as a line, columns `col_off..`; a gutter shows the row number (header: blank).
    pub fn line(&self, r: usize, col_off: usize, gutter: usize) -> Line<'static> {
        let hdr = r == 0;
        let mut spans =
            vec![Span::styled(format!("{:>gutter$} ", if hdr { String::new() } else { r.to_string() }), Style::new().fg(Color::DarkGray))];
        for c in col_off..self.widths.len() {
            let st = if hdr {
                Style::new().add_modifier(Modifier::BOLD).fg(Color::Rgb(130, 200, 255))
            } else if r.is_multiple_of(2) {
                Style::new().fg(Color::Gray)
            } else {
                Style::new()
            };
            spans.push(Span::styled(self.cell(r, c), st));
            spans.push(Span::styled(" │ ", Style::new().fg(Color::DarkGray)));
        }
        Line::from(spans)
    }

    pub fn rule(&self, col_off: usize, gutter: usize) -> Line<'static> {
        let mut s = "─".repeat(gutter + 1);
        for c in col_off..self.widths.len() {
            s += &"─".repeat(self.widths[c]);
            s += "─┼─";
        }
        Line::from(Span::styled(s, Style::new().fg(Color::DarkGray)))
    }

    pub fn gutter(&self) -> usize {
        self.rows.len().to_string().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_quotes_embedded_separators_and_newlines() {
        let r = parse("a,b,c\n1,\"x,y\",\"say \"\"hi\"\"\"\r\n\"two\nlines\",,end", b',');
        assert_eq!(r[0], ["a", "b", "c"]);
        assert_eq!(r[1], ["1", "x,y", "say \"hi\""]);
        assert_eq!(r[2], ["two\nlines", "", "end"]);
        assert_eq!(parse("a\tb\n", b'\t'), [["a", "b"]]);
        assert!(parse("", b',').is_empty());
    }

    #[test]
    fn aligns_columns_numbers_right_and_truncates() {
        let t = Table::new(parse("name,qty\nbolt,5\nwasher,120\n", b','));
        assert_eq!(t.widths, [6, 3]);
        let text = |l: Line| l.spans.iter().map(|s| s.content.to_string()).collect::<String>();
        assert_eq!(text(t.line(0, 0, 1)), "  name   │ qty │ ");
        assert_eq!(text(t.line(1, 0, 1)), "1 bolt   │   5 │ ");
        assert_eq!(text(t.line(2, 0, 1)), "2 washer │ 120 │ ");
        assert_eq!(text(t.line(2, 1, 1)), "2 120 │ ");
        let long = Table::new(vec![vec!["x".repeat(100)]]);
        assert_eq!(long.widths, [MAX_COL]);
        assert!(text(long.line(0, 0, 1)).contains('…'));
    }

    #[test]
    fn ragged_rows_are_padded() {
        let t = Table::new(parse("a,b,c\n1\n", b','));
        assert_eq!(t.widths.len(), 3);
        assert_eq!(t.line(1, 0, 1).spans.len(), 1 + 3 * 2);
    }
}
