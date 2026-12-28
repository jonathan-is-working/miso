//! Unified diff of two texts, hunks only (`@@ -a,b +c,d @@` with three lines of context), the
//! shape the client parses for an update of a file: real line numbers, context, `+` and `-`.

const CONTEXT: usize = 3;
/// Cells of the table of the longest common subsequence; beyond it the changed middle is
/// shown as one block removed and one added.
const MAX_CELLS: usize = 4_000_000;

#[derive(Clone, Copy, PartialEq)]
enum Op {
    Keep,
    Del,
    Add,
}

/// The edit script between `a` and `b` (indices into the line lists).
fn script<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<(Op, &'a str)> {
    let pre = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    let suf = a[pre..].iter().rev().zip(b[pre..].iter().rev()).take_while(|(x, y)| x == y).count();
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut out: Vec<(Op, &str)> = a[..pre].iter().map(|l| (Op::Keep, *l)).collect();
    if (am.len() + 1) * (bm.len() + 1) > MAX_CELLS {
        out.extend(am.iter().map(|l| (Op::Del, *l)));
        out.extend(bm.iter().map(|l| (Op::Add, *l)));
    } else {
        let w = bm.len() + 1;
        let mut t = vec![0u32; (am.len() + 1) * w];
        for i in (0..am.len()).rev() {
            for j in (0..bm.len()).rev() {
                t[i * w + j] = if am[i] == bm[j] { t[(i + 1) * w + j + 1] + 1 } else { t[(i + 1) * w + j].max(t[i * w + j + 1]) };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < am.len() || j < bm.len() {
            if i < am.len() && j < bm.len() && am[i] == bm[j] {
                out.push((Op::Keep, am[i]));
                i += 1;
                j += 1;
            } else if i < am.len() && (j == bm.len() || t[(i + 1) * w + j] >= t[i * w + j + 1]) {
                out.push((Op::Del, am[i]));
                i += 1;
            } else {
                out.push((Op::Add, bm[j]));
                j += 1;
            }
        }
    }
    out.extend(a[a.len() - suf..].iter().map(|l| (Op::Keep, *l)));
    out
}

/// The hunks that turn `old` into `new`; empty when they are the same.
pub fn hunks(old: &str, new: &str) -> String {
    let (a, b): (Vec<&str>, Vec<&str>) = (old.lines().collect(), new.lines().collect());
    let ops = script(&a, &b);
    let changed: Vec<usize> = ops.iter().enumerate().filter(|(_, (o, _))| *o != Op::Keep).map(|(i, _)| i).collect();
    let mut out = String::new();
    let mut k = 0;
    while k < changed.len() {
        // the changes close enough to share their context make one hunk
        let mut end = k;
        while end + 1 < changed.len() && changed[end + 1] - changed[end] <= 2 * CONTEXT + 1 {
            end += 1;
        }
        let from = changed[k].saturating_sub(CONTEXT);
        let to = (changed[end] + CONTEXT + 1).min(ops.len());
        let before = ops[..from].iter().filter(|(o, _)| *o != Op::Add).count();
        let after = ops[..from].iter().filter(|(o, _)| *o != Op::Del).count();
        let slice = &ops[from..to];
        let n_old = slice.iter().filter(|(o, _)| *o != Op::Add).count();
        let n_new = slice.iter().filter(|(o, _)| *o != Op::Del).count();
        // an empty side starts on the line before, as git writes it
        let start = |n: usize, seen: usize| if n == 0 { seen } else { seen + 1 };
        // git leaves out a count of one
        let range = |at: usize, n: usize| if n == 1 { at.to_string() } else { format!("{at},{n}") };
        out.push_str(&format!("@@ -{} +{} @@\n", range(start(n_old, before), n_old), range(start(n_new, after), n_new)));
        for (o, l) in slice {
            out.push(match o {
                Op::Keep => ' ',
                Op::Del => '-',
                Op::Add => '+',
            });
            out.push_str(l);
            out.push('\n');
        }
        k = end + 1;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_change_in_the_middle_keeps_three_lines_of_context_and_real_numbers() {
        let old = (1..=20).map(|i| format!("l{i}\n")).collect::<String>();
        let new = old.replace("l10\n", "ten\nten b\n");
        assert_eq!(hunks(&old, &new), "@@ -7,7 +7,8 @@\n l7\n l8\n l9\n-l10\n+ten\n+ten b\n l11\n l12\n l13\n");
    }

    #[test]
    fn distant_changes_make_two_hunks_and_the_same_text_none() {
        let old = (1..=30).map(|i| format!("l{i}\n")).collect::<String>();
        let new = old.replace("l2\n", "x\n").replace("l29\n", "y\n");
        assert_eq!(hunks(&old, &new).matches("@@ -").count(), 2);
        assert_eq!(hunks(&old, &old), "");
    }

    #[test]
    fn an_empty_side_starts_on_the_line_before() {
        assert_eq!(hunks("", "a\nb\n"), "@@ -0,0 +1,2 @@\n+a\n+b\n");
        assert_eq!(hunks("a\nb\n", ""), "@@ -1,2 +0,0 @@\n-a\n-b\n");
    }
}
