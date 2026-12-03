use std::fmt::Write;
use std::ops::Range;

use super::{ReviewFile, ReviewStatus, git};
use crate::diff_highlight::{isolated_hunk_header, parse_unified_diff};

pub(super) struct HunkPosition {
    pub(super) rendered_line: usize,
    bytes: Range<usize>,
}

pub(super) struct HunkPatch {
    pub(super) expected_diff: String,
    pub(super) input: Option<String>,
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
    let mut rendered_line = parsed.prelude.len();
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

pub(super) fn patch(
    file: &ReviewFile,
    diff: &str,
    hunks: &[HunkPosition],
    selected: usize,
) -> Option<HunkPatch> {
    let position = hunks.get(selected)?;
    let input = if file.status == ReviewStatus::Untracked {
        // An untracked text file is a single hunk. Add it as Git normally would,
        // including its mode and any configured file filters.
        if hunks.len() != 1 {
            return None;
        }
        None
    } else {
        let (header, body) = diff[position.bytes.clone()].split_once('\n')?;
        let prelude = &diff[..hunks[0].bytes.start];
        let mut patch = if prelude
            .lines()
            .any(|line| matches!(line, "--- /dev/null" | "+++ /dev/null"))
        {
            if hunks.len() != 1 {
                return None;
            }
            prelude.to_owned()
        } else {
            // Applying one content hunk leaves file moves and mode changes alone.
            let path = if !file.staged && file.status == ReviewStatus::Renamed {
                file.previous_path.as_deref()?
            } else {
                &file.path
            };
            let old = patch_path('a', path);
            let new = patch_path('b', path);
            format!("diff --git {old} {new}\n--- {old}\n+++ {new}\n")
        };
        writeln!(patch, "{}", isolated_hunk_header(header, file.staged)?).unwrap();
        patch.push_str(body);
        Some(patch)
    };
    Some(HunkPatch {
        expected_diff: diff.to_owned(),
        input,
    })
}

fn patch_path(prefix: char, path: &str) -> String {
    let mut quoted = format!("\"{prefix}/");
    for byte in path.bytes() {
        match byte {
            b'"' | b'\\' => {
                quoted.push('\\');
                quoted.push(char::from(byte));
            }
            b' '..=b'~' => quoted.push(char::from(byte)),
            _ => write!(quoted, "\\{byte:03o}").unwrap(),
        }
    }
    quoted.push('"');
    quoted
}
