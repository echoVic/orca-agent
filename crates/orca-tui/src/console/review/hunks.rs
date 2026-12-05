use std::ops::Range;

use super::git;
use crate::diff_highlight::{hunk_ranges, parse_unified_diff, review_prelude_line_is_visible};

pub(super) struct HunkPosition {
    pub(super) rendered_line: usize,
    bytes: Range<usize>,
}

pub(super) fn positions(diff: &str) -> Vec<HunkPosition> {
    if [git::TRUNCATED, git::LOSSY]
        .iter()
        .any(|suffix| diff.ends_with(suffix))
    {
        return Vec::new();
    }
    let parsed = parse_unified_diff(diff);
    if !parsed.is_structurally_valid() || parsed.has_multiple_files {
        return Vec::new();
    }
    let mut offset = 0;
    let mut starts = Vec::new();
    for line in diff.split_inclusive('\n') {
        if line.starts_with("@@ ") {
            starts.push(offset);
        }
        offset += line.len();
    }
    if starts.len() != parsed.hunks.len() {
        return Vec::new();
    }
    starts.push(diff.len());
    let mut rendered_line = parsed
        .prelude
        .iter()
        .filter(|line| review_prelude_line_is_visible(line))
        .count();
    starts
        .windows(2)
        .zip(parsed.hunks)
        .map(|(bounds, hunk)| {
            let position = HunkPosition {
                rendered_line,
                bytes: bounds[0]..bounds[1],
            };
            rendered_line += 1 + hunk.entries.len();
            position
        })
        .collect()
}

impl HunkPosition {
    pub(super) fn text<'a>(&self, diff: &'a str) -> &'a str {
        &diff[self.bytes.clone()]
    }
}

pub(super) fn apply(blob: &[u8], hunk: &str, reverse: bool) -> Option<Vec<u8>> {
    let (header, body) = hunk.split_once('\n')?;
    let [old_range, new_range] = hunk_ranges(header)?;
    let mut old = Vec::new();
    let mut new = Vec::new();
    let mut lines = body.split_inclusive('\n').peekable();
    while let Some(line) = lines.next() {
        let (kind, mut line) = line.as_bytes().split_first()?;
        if lines
            .peek()
            .is_some_and(|line| *line == "\\ No newline at end of file\n")
        {
            lines.next();
            line = line.strip_suffix(b"\n")?;
        }
        match kind {
            b' ' => {
                old.push(line);
                new.push(line);
            }
            b'-' => old.push(line),
            b'+' => new.push(line),
            _ => return None,
        }
    }
    if old.len() != old_range.1 || new.len() != new_range.1 {
        return None;
    }
    let ((start, count), before, after) = if reverse {
        (new_range, new, old)
    } else {
        (old_range, old, new)
    };
    let offset = start - usize::from(count > 0);
    let mut remaining = blob.split_inclusive(|&byte| byte == b'\n');
    let mut result = Vec::with_capacity(blob.len());
    for _ in 0..offset {
        result.extend_from_slice(remaining.next()?);
    }
    for line in before {
        if remaining.next()? != line {
            return None;
        }
    }
    result.extend(after.into_iter().flatten());
    result.extend(remaining.flatten());
    Some(result)
}
