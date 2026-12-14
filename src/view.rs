//! Pane tree. A leaf owns a viewport onto one buffer.

use crate::screen::Rect;

/// Split direction: rows stack top/bottom, columns sit side by side.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Split {
    Rows,
    Cols,
}

/// A pane: a viewport plus its own scroll position.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Leaf {
    pub(crate) id: u64,
    pub(crate) buffer: usize,
    /// Terminal index in `Editor.terminals`, if this is a terminal pane.
    pub(crate) terminal: Option<usize>,
    pub(crate) top_line: usize,
    pub(crate) top_seg: usize,
    /// Column to keep when moving vertically.
    pub(crate) desired: Option<u16>,
}

/// The split tree.
#[derive(Debug)]
pub(crate) enum Node {
    Leaf(Leaf),
    Branch {
        dir: Split,
        ratio: u16,
        a: Box<Self>,
        b: Box<Self>,
    },
}

impl Node {
    pub(crate) const fn leaf(leaf: Leaf) -> Self {
        Self::Leaf(leaf)
    }

    pub(crate) fn find(&self, id: u64) -> Option<&Leaf> {
        match self {
            Self::Leaf(leaf) => (leaf.id == id).then_some(leaf),
            Self::Branch { a, b, .. } => a.find(id).or_else(|| b.find(id)),
        }
    }

    pub(crate) fn find_mut(&mut self, id: u64) -> Option<&mut Leaf> {
        match self {
            Self::Leaf(leaf) => (leaf.id == id).then_some(leaf),
            Self::Branch { a, b, .. } => a.find_mut(id).or_else(|| b.find_mut(id)),
        }
    }

    pub(crate) fn leaves(&self) -> Vec<Leaf> {
        let mut out = Vec::new();
        self.collect(&mut out);
        out
    }

    pub(crate) fn split(&mut self, id: u64, new: Leaf, dir: Split) {
        match self {
            Self::Leaf(leaf) if leaf.id == id => {
                let old = *leaf;
                *self = Self::Branch {
                    dir,
                    ratio: 50,
                    a: Box::new(Self::Leaf(old)),
                    b: Box::new(Self::Leaf(new)),
                };
            }
            Self::Branch { a, b, .. } => {
                a.split(id, new, dir);
                b.split(id, new, dir);
            }
            Self::Leaf(_) => {}
        }
    }

    /// Removes a leaf, collapsing the parent split. `None` when it was the
    /// only pane left.
    pub(crate) fn remove(self, id: u64) -> Option<Self> {
        match self {
            Self::Leaf(leaf) if leaf.id == id => None,
            Self::Leaf(leaf) => Some(Self::Leaf(leaf)),
            Self::Branch { dir, ratio, a, b } => {
                let a = a.remove(id);
                let b = b.remove(id);
                match (a, b) {
                    (Some(a), Some(b)) => Some(Self::Branch {
                        dir,
                        ratio,
                        a: Box::new(a),
                        b: Box::new(b),
                    }),
                    (Some(node), None) | (None, Some(node)) => Some(node),
                    (None, None) => None,
                }
            }
        }
    }

    pub(crate) fn rects(&self, rect: Rect, out: &mut Vec<(u64, Rect)>) {
        match self {
            Self::Leaf(leaf) => out.push((leaf.id, rect)),
            Self::Branch { dir, ratio, a, b } => {
                let (left, right) = split_rect(rect, *dir, *ratio);
                a.rects(left, out);
                b.rects(right, out);
            }
        }
    }

    pub(crate) fn rect_of(&self, rect: Rect, id: u64) -> Option<Rect> {
        match self {
            Self::Leaf(leaf) => (leaf.id == id).then_some(rect),
            Self::Branch { dir, ratio, a, b } => {
                let (left, right) = split_rect(rect, *dir, *ratio);
                a.rect_of(left, id).or_else(|| b.rect_of(right, id))
            }
        }
    }

    fn collect(&self, out: &mut Vec<Leaf>) {
        match self {
            Self::Leaf(leaf) => out.push(*leaf),
            Self::Branch { a, b, .. } => {
                a.collect(out);
                b.collect(out);
            }
        }
    }
}

/// The two halves of a split, with a one-cell separator when there is room.
pub(crate) fn split_rect(rect: Rect, dir: Split, ratio: u16) -> (Rect, Rect) {
    match dir {
        Split::Rows => {
            let (first, separator) = partition(rect.height, ratio);
            let second = rect.height.saturating_sub(first.saturating_add(separator));
            (
                Rect::new(rect.x, rect.y, rect.width, first),
                Rect::new(
                    rect.x,
                    rect.y.saturating_add(first).saturating_add(separator),
                    rect.width,
                    second,
                ),
            )
        }
        Split::Cols => {
            let (first, separator) = partition(rect.width, ratio);
            let second = rect.width.saturating_sub(first.saturating_add(separator));
            (
                Rect::new(rect.x, rect.y, first, rect.height),
                Rect::new(
                    rect.x.saturating_add(first).saturating_add(separator),
                    rect.y,
                    second,
                    rect.height,
                ),
            )
        }
    }
}

fn partition(length: u16, ratio: u16) -> (u16, u16) {
    match length {
        0 => (0, 0),
        1 | 2 => (1, 0),
        _ => {
            let separator = 1;
            let limit = length.saturating_sub(separator).saturating_sub(1);
            let first = (u32::from(length) * u32::from(ratio) / 100)
                .min(u32::from(limit))
                .max(1);
            (u16::try_from(first).unwrap_or(length), separator)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn leaf(id: u64) -> Leaf {
        Leaf {
            id,
            buffer: 0,
            terminal: None,
            top_line: 0,
            top_seg: 0,
            desired: None,
        }
    }

    #[test]
    fn removing_a_leaf_collapses_the_split() {
        let mut root = Node::leaf(leaf(1));
        root.split(1, leaf(2), Split::Cols);
        let remaining = root.remove(2);
        assert_eq!(remaining.map(|node| node.leaves().len()), Some(1));
    }

    #[test]
    fn splits_leave_a_separator() {
        let rect = Rect::new(0, 0, 10, 5);
        let (a, b) = split_rect(rect, Split::Rows, 50);
        assert_eq!(a.height, 2);
        assert_eq!(b.y, 3);
        assert_eq!(b.height, 2);
    }
}
