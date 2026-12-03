use std::borrow::Cow;
use std::ops::Range;

pub struct ThreadTitleSearch(String);

impl ThreadTitleSearch {
    pub fn new(query: &str) -> Self {
        Self(query.to_lowercase())
    }

    pub fn display_title(title: &str) -> Cow<'_, str> {
        if !title.contains(['\n', '\r']) {
            return Cow::Borrowed(title.trim());
        }
        Cow::Owned(
            title
                .split(['\n', '\r'])
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

    pub fn matches(&self, title: &str) -> bool {
        self.0.is_empty()
            || self
                .matches_in(&Self::display_title(title).to_lowercase())
                .next()
                .is_some()
    }

    fn matches_in<'a, 'query>(
        &'query self,
        lowercase_title: &'a str,
    ) -> std::str::MatchIndices<'a, &'query str> {
        lowercase_title.match_indices(self.0.as_str())
    }

    /// Find matches in a display title. A partial match in a lowercase
    /// expansion covers the whole original character.
    pub fn ranges(&self, title: &str) -> Vec<Range<usize>> {
        if self.0.is_empty() {
            return Vec::new();
        }
        let mut lowercase_offset = 0;
        let mut boundaries = Vec::new();
        for (offset, character) in title.char_indices() {
            boundaries.push((lowercase_offset, offset));
            lowercase_offset += character.to_lowercase().map(char::len_utf8).sum::<usize>();
        }
        boundaries.push((lowercase_offset, title.len()));

        let lowercase_title = title.to_lowercase();
        self.matches_in(&lowercase_title)
            .map(|(start, matched)| {
                let first = boundaries.partition_point(|(offset, _)| *offset <= start) - 1;
                let end = boundaries.partition_point(|(offset, _)| *offset < start + matched.len());
                boundaries[first].1..boundaries[end].1
            })
            .collect()
    }
}
