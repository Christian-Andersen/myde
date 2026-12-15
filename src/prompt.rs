//! The minibuffer: ex commands, search, and the command palette.

use crate::command::Command;

/// What the prompt is collecting.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Ex,
    Search,
    Palette,
}

/// An open minibuffer prompt.
#[derive(Debug)]
pub(crate) struct Prompt {
    pub(crate) kind: Kind,
    pub(crate) text: String,
    /// Char index of the caret inside `text`.
    pub(crate) cursor: usize,
    pub(crate) selected: usize,
    pub(crate) candidates: Vec<&'static str>,
}

impl Prompt {
    pub(crate) fn new(kind: Kind) -> Self {
        let candidates = if kind == Kind::Palette {
            Command::ALL.iter().map(|command| command.name()).collect()
        } else {
            Vec::new()
        };
        Self {
            kind,
            text: String::new(),
            cursor: 0,
            selected: 0,
            candidates,
        }
    }

    pub(crate) const fn prefix(&self) -> &'static str {
        match self.kind {
            Kind::Ex => ":",
            Kind::Search => "/",
            Kind::Palette => "M-x ",
        }
    }

    pub(crate) fn insert(&mut self, ch: char) {
        let at = self.byte_at(self.cursor);
        self.text.insert(at, ch);
        self.cursor += 1;
        self.selected = 0;
    }

    pub(crate) fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let from = self.byte_at(self.cursor - 1);
        let to = self.byte_at(self.cursor);
        if from < to {
            self.text.replace_range(from..to, "");
            self.cursor -= 1;
            self.selected = 0;
        }
    }

    pub(crate) fn delete(&mut self) {
        let from = self.byte_at(self.cursor);
        let to = self.byte_at(self.cursor + 1);
        if from < to {
            self.text.replace_range(from..to, "");
        }
    }

    pub(crate) const fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub(crate) fn right(&mut self) {
        if self.cursor < self.text.chars().count() {
            self.cursor += 1;
        }
    }

    pub(crate) const fn home(&mut self) {
        self.cursor = 0;
    }

    pub(crate) fn end(&mut self) {
        self.cursor = self.text.chars().count();
    }

    pub(crate) fn select_next(&mut self) {
        let count = self.matches().len();
        if count > 0 {
            self.selected = (self.selected + 1) % count;
        }
    }

    pub(crate) fn select_prev(&mut self) {
        let count = self.matches().len();
        if count > 0 {
            self.selected = (self.selected + count - 1) % count;
        }
    }

    pub(crate) fn selected_match(&self) -> Option<&'static str> {
        self.matches().get(self.selected).copied()
    }

    /// Fuzzy matches for the palette; empty for other prompts.
    pub(crate) fn matches(&self) -> Vec<&'static str> {
        if self.kind != Kind::Palette {
            return Vec::new();
        }
        let mut scored: Vec<(i32, &'static str)> = self
            .candidates
            .iter()
            .copied()
            .filter_map(|candidate| {
                fuzzy(self.text.as_str(), candidate).map(|score| (score, candidate))
            })
            .collect();
        scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        scored.into_iter().map(|(_, candidate)| candidate).collect()
    }

    fn byte_at(&self, char_index: usize) -> usize {
        self.text
            .char_indices()
            .nth(char_index)
            .map_or(self.text.len(), |(byte, _)| byte)
    }
}

/// Cheap subsequence match: earlier matches score higher, empty matches all.
pub(crate) fn fuzzy(needle: &str, haystack: &str) -> Option<i32> {
    if needle.is_empty() {
        return Some(0);
    }
    let mut score = 0_i32;
    let mut wanted = needle.chars().peekable();
    for (index, candidate) in haystack.chars().enumerate() {
        let Some(&next) = wanted.peek() else {
            break;
        };
        if candidate.eq_ignore_ascii_case(&next) {
            wanted.next();
            score += if index == 0 { 10 } else { 1 };
        }
    }
    wanted.peek().is_none().then_some(score)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn palette_filters_and_keeps_all_on_empty_query() {
        let prompt = Prompt::new(Kind::Palette);
        assert_eq!(prompt.matches().len(), Command::ALL.len());
        let mut prompt = Prompt::new(Kind::Palette);
        for ch in "sp".chars() {
            prompt.insert(ch);
        }
        assert!(prompt.matches().contains(&"split"));
    }
}
