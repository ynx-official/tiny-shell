//! Generate unified hunks without quadratic space on unrelated files.
//! The edit search is bounded. Its fallback still includes every changed byte.
use std::ops::Range;

const CONTEXT: usize = 2;
const MAX_EDITS: usize = 512;
const COMPARE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug)]
struct Change {
    old: Range<usize>,
    new: Range<usize>,
}

// Myers frontier depth d stores one furthest old-line position for each
// delete count 0..=d. Every other edit in the path is an insertion.
fn previous(row: &[usize], deletes: usize) -> usize {
    if deletes == 0 || (deletes < row.len() && row[deletes - 1] < row[deletes]) {
        deletes
    } else {
        deletes - 1
    }
}

fn reconstruct(trace: &[Vec<usize>], mut deletes: usize, base: usize) -> Vec<Change> {
    let mut edits = Vec::with_capacity(trace.len());
    for row in trace.iter().rev() {
        let prior = previous(row, deletes);
        let x = base + row[prior];
        // Remove the previous deletions, then add its insertions.
        let y = x - prior + (row.len() - 1 - prior);
        let deletion = usize::from(prior != deletes);
        edits.push(Change {
            old: x..x + deletion,
            new: y..y + 1 - deletion,
        });
        deletes = prior;
    }
    edits.reverse();
    let mut spans: Vec<Change> = Vec::new();
    for edit in edits {
        if let Some(last) = spans.last_mut()
            && last.old.end == edit.old.start
            && last.new.end == edit.new.start
        {
            last.old.end = edit.old.end;
            last.new.end = edit.new.end;
        } else {
            spans.push(edit);
        }
    }
    spans
}

fn changes(old: &[&str], new: &[&str]) -> Vec<Change> {
    let base = old.iter().zip(new).take_while(|(a, b)| a == b).count();
    let tail = old[base..]
        .iter()
        .rev()
        .zip(new[base..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let a = &old[base..old.len() - tail];
    let b = &new[base..new.len() - tail];
    if a.is_empty() && b.is_empty() {
        return Vec::new();
    }
    let fallback = || {
        vec![Change {
            old: base..base + a.len(),
            new: base..base + b.len(),
        }]
    };
    if a.is_empty() || b.is_empty() || a.len().abs_diff(b.len()) > MAX_EDITS {
        return fallback();
    }
    let mut trace = vec![vec![0usize]];
    let mut budget = COMPARE_BYTES;
    for depth in 1..=MAX_EDITS.min(a.len() + b.len()) {
        let row = &trace[depth - 1];
        let mut next = Vec::with_capacity(depth + 1);
        for deletes in 0..=depth {
            let prior = previous(row, deletes);
            let mut x = row[prior] + usize::from(prior != deletes);
            let mut y = x + depth - 2 * deletes;
            while x < a.len() && y < b.len() {
                let Some(left) = budget.checked_sub(1 + a[x].len().min(b[y].len())) else {
                    return fallback();
                };
                budget = left;
                if a[x] != b[y] {
                    break;
                }
                x += 1;
                y += 1;
            }
            if x == a.len() && y == b.len() {
                return reconstruct(&trace, deletes, base);
            }
            next.push(x);
        }
        trace.push(next);
    }
    fallback()
}

fn append(out: &mut String, sign: char, lines: &[&str]) {
    for line in lines {
        out.push(sign);
        out.push_str(line);
        if !line.ends_with('\n') {
            out.push_str("\n\\ ∅ LF\n");
        }
    }
}

pub(super) fn diff(old: &str, new: &str) -> String {
    let a = old.split_inclusive('\n').collect::<Vec<_>>();
    let b = new.split_inclusive('\n').collect::<Vec<_>>();
    let spans = changes(&a, &b);
    let mut result = String::new();
    let mut first = 0;
    while first < spans.len() {
        let mut last = first;
        while last + 1 < spans.len()
            && spans[last + 1].old.start <= spans[last].old.end + 2 * CONTEXT
        {
            last += 1;
        }
        let start = spans[first].old.start.saturating_sub(CONTEXT);
        let new_start = spans[first].new.start.saturating_sub(CONTEXT);
        let end = (spans[last].old.end + CONTEXT).min(a.len());
        let new_end = (spans[last].new.end + CONTEXT).min(b.len());
        result.push_str(&format!(
            "@@ -{},{} +{},{} @@\n",
            start + usize::from(start != end),
            end - start,
            new_start + usize::from(new_start != new_end),
            new_end - new_start
        ));
        let mut at = start;
        for span in &spans[first..=last] {
            append(&mut result, ' ', &a[at..span.old.start]);
            append(&mut result, '-', &a[span.old.clone()]);
            append(&mut result, '+', &b[span.new.clone()]);
            at = span.old.end;
        }
        append(&mut result, ' ', &a[at..end]);
        first = last + 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn small_scripts_reconstruct_both_repeated_and_distinct_lines() {
        let lines = |n: usize| {
            (0..n.ilog2())
                .map(|i| if (n >> i) & 1 == 1 { "a" } else { "b" })
                .collect::<Vec<_>>()
        };
        for before in 1..64 {
            for after in 1..64 {
                let (old, new) = (lines(before), lines(after));
                let mut at = 0;
                let mut rebuilt = Vec::new();
                for span in changes(&old, &new) {
                    rebuilt.extend_from_slice(&old[at..span.old.start]);
                    assert_eq!(rebuilt.len(), span.new.start);
                    rebuilt.extend_from_slice(&new[span.new]);
                    at = span.old.end;
                }
                rebuilt.extend_from_slice(&old[at..]);
                assert_eq!(rebuilt, new);
            }
        }
    }
}
