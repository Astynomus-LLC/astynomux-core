//! Cell geometry for a binary split tree. No borders or separator cells.

use std::cmp::Reverse;
use std::sync::Arc;

use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};

use crate::{PaneId, Size};

const MIN_COLS: u16 = 10;
const MIN_ROWS: u16 = 3;

impl Size {
    /// A valid root pane or requested leaf, not just a standalone VT grid.
    pub fn for_pane(cols: u16, rows: u16) -> Result<Self> {
        let size = Self::new(cols, rows)?;
        check_minimum(cols, rows)?;
        Ok(size)
    }
}

fn check_minimum(cols: u16, rows: u16) -> Result<()> {
    ensure!(
        cols >= MIN_COLS && rows >= MIN_ROWS,
        "layout has room for {cols}x{rows} cells; minimum pane size is {MIN_COLS}x{MIN_ROWS}"
    );
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Axis {
    /// Left and right panes (like `tmux split-window -h`).
    Horizontal,
    /// Top and bottom panes.
    Vertical,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

/// A pane's origin (zero-based column and row) and extent in cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: u16,
    pub y: u16,
    pub size: Size,
}

/// A nonempty pane tree. Edits leave the original layout usable and share
/// unchanged subtrees. Geometry depends only on the tree and the canvas size.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Layout(Node);

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum Node {
    Leaf {
        pane: PaneId,
    },
    Branch {
        axis: Axis,
        children: Arc<[Node; 2]>,
    },
}

impl Layout {
    pub fn new(pane: PaneId) -> Self {
        Self(Node::Leaf { pane })
    }

    /// Stage a split, retaining `target` on the left/top. Call `rectangles`
    /// with the actual canvas size before committing the change to a session.
    pub fn split(&self, target: PaneId, axis: Axis, new: PaneId) -> Result<Self> {
        ensure!(!self.0.contains(new), "pane {new:?} already in layout");
        self.0
            .rewrite(&|node| {
                node.is_leaf(target).then(|| {
                    (
                        Node::branch(axis, Node::Leaf { pane: target }, Node::Leaf { pane: new }),
                        (),
                    )
                })
            })
            .map(|(root, ())| Self(root))
            .ok_or_else(|| anyhow!("pane {target:?} not in layout"))
    }

    /// Collapse the removed pane's parent; the first leaf in the promoted
    /// sibling subtree is the replacement focus if `target` was focused.
    pub fn close(&self, target: PaneId) -> Result<(Self, PaneId)> {
        ensure!(
            !self.0.is_leaf(target),
            "cannot close the last pane in a layout"
        );
        self.0
            .rewrite(&|node| {
                let Node::Branch { children, .. } = node else {
                    return None;
                };
                let [first, second] = children.as_ref();
                let sibling = if first.is_leaf(target) {
                    second
                } else if second.is_leaf(target) {
                    first
                } else {
                    return None;
                };
                Some((sibling.clone(), sibling.first_pane()))
            })
            .map(|(root, focus)| (Self(root), focus))
            .ok_or_else(|| anyhow!("pane {target:?} not in layout"))
    }

    /// Tile `size` in tree order. The second child gets the odd cell at each
    /// split. A canvas on which any pane falls below the minimum is refused.
    pub fn rectangles(&self, size: Size) -> Result<Vec<(PaneId, Rect)>> {
        let mut out = Vec::new();
        self.0.tile(0, 0, size.cols(), size.rows(), &mut out)?;
        Ok(out)
    }

    pub(crate) fn canvas_for_pane(
        &self,
        canvas: Size,
        id: PaneId,
        old: Size,
        new: Size,
    ) -> Result<Size> {
        let (x, y) = self
            .0
            .scale(id)
            .ok_or_else(|| anyhow!("no such pane: {id:?}"))?;
        let extent = |base, scale, from, to| {
            u16::try_from(i64::from(base) + scale * (i64::from(to) - i64::from(from)))
                .map_err(|_| anyhow!("pane resize would exceed canvas bounds"))
        };
        Size::new(
            extent(canvas.cols(), x, old.cols(), new.cols())?,
            extent(canvas.rows(), y, old.rows(), new.rows())?,
        )
    }
}

impl Node {
    fn branch(axis: Axis, first: Self, second: Self) -> Self {
        Self::Branch {
            axis,
            children: Arc::new([first, second]),
        }
    }

    fn is_leaf(&self, id: PaneId) -> bool {
        matches!(self, Self::Leaf { pane } if *pane == id)
    }

    fn contains(&self, id: PaneId) -> bool {
        match self {
            Self::Leaf { pane } => *pane == id,
            Self::Branch { children, .. } => children.iter().any(|child| child.contains(id)),
        }
    }

    // In a validated tree, one more cell in this leaf requires two more
    // cells at every same-axis split on the path to the canvas.
    fn scale(&self, id: PaneId) -> Option<(i64, i64)> {
        match self {
            Self::Leaf { pane } => (*pane == id).then_some((1, 1)),
            Self::Branch { axis, children } => {
                let (x, y) = children.iter().find_map(|child| child.scale(id))?;
                Some(match axis {
                    Axis::Horizontal => (x * 2, y),
                    Axis::Vertical => (x, y * 2),
                })
            }
        }
    }

    fn first_pane(&self) -> PaneId {
        match self {
            Self::Leaf { pane } => *pane,
            Self::Branch { children, .. } => children[0].first_pane(),
        }
    }

    // Replace the first matching subtree, rebuilding only its ancestor path.
    fn rewrite<T>(&self, replace: &impl Fn(&Self) -> Option<(Self, T)>) -> Option<(Self, T)> {
        if let Some(result) = replace(self) {
            return Some(result);
        }
        let Self::Branch { axis, children } = self else {
            return None;
        };
        let [first, second] = children.as_ref();
        if let Some((changed, value)) = first.rewrite(replace) {
            return Some((Self::branch(*axis, changed, second.clone()), value));
        }
        second
            .rewrite(replace)
            .map(|(changed, value)| (Self::branch(*axis, first.clone(), changed), value))
    }

    fn tile(
        &self,
        x: u16,
        y: u16,
        cols: u16,
        rows: u16,
        out: &mut Vec<(PaneId, Rect)>,
    ) -> Result<()> {
        check_minimum(cols, rows)?;
        match self {
            Self::Leaf { pane } => {
                // A subdivision of a validated Size cannot exceed its bounds.
                out.push((
                    *pane,
                    Rect {
                        x,
                        y,
                        size: Size { cols, rows },
                    },
                ));
            }
            Self::Branch {
                axis: Axis::Horizontal,
                children,
            } => {
                let mid = cols / 2;
                children[0].tile(x, y, mid, rows, out)?;
                children[1].tile(x + mid, y, cols - mid, rows, out)?;
            }
            Self::Branch {
                axis: Axis::Vertical,
                children,
            } => {
                let mid = rows / 2;
                children[0].tile(x, y, cols, mid, out)?;
                children[1].tile(x, y + mid, cols, rows - mid, out)?;
            }
        }
        Ok(())
    }
}

/// Only a positive-length shared edge counts; corner contacts and wrapping do
/// not. For equal shared lengths choose the topmost, then leftmost neighbor.
pub(crate) fn neighbor(
    rects: &[(PaneId, Rect)],
    from: PaneId,
    direction: Direction,
) -> Option<PaneId> {
    let (_, src) = rects.iter().find(|(id, _)| *id == from)?;
    let right = |r: &Rect| r.x + r.size.cols();
    let bottom = |r: &Rect| r.y + r.size.rows();
    rects
        .iter()
        .filter_map(|(id, r)| {
            let (start, end) = match direction {
                Direction::Left if right(r) == src.x => {
                    (src.y.max(r.y), bottom(src).min(bottom(r)))
                }
                Direction::Right if r.x == right(src) => {
                    (src.y.max(r.y), bottom(src).min(bottom(r)))
                }
                Direction::Up if bottom(r) == src.y => (src.x.max(r.x), right(src).min(right(r))),
                Direction::Down if r.y == bottom(src) => (src.x.max(r.x), right(src).min(right(r))),
                _ => return None,
            };
            (end > start).then(|| ((Reverse(end - start), r.y, r.x), *id))
        })
        .min_by_key(|(key, _)| *key)
        .map(|(_, id)| id)
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: PaneId = PaneId(1);
    const B: PaneId = PaneId(2);
    const C: PaneId = PaneId(3);
    const D: PaneId = PaneId(4);

    fn size(cols: u16, rows: u16) -> Size {
        Size::new(cols, rows).unwrap()
    }

    fn rect(x: u16, y: u16, cols: u16, rows: u16) -> Rect {
        Rect {
            x,
            y,
            size: size(cols, rows),
        }
    }

    // A fills the left; B and C are the upper and lower right.
    fn three() -> Layout {
        Layout::new(A)
            .split(A, Axis::Horizontal, B)
            .unwrap()
            .split(B, Axis::Vertical, C)
            .unwrap()
    }

    #[test]
    fn nested_splits_tile_odd_extents_in_local_coordinates() {
        let tree = three().split(C, Axis::Horizontal, D).unwrap();
        assert_eq!(
            tree.rectangles(size(45, 15)).unwrap(),
            vec![
                (A, rect(0, 0, 22, 15)),
                (B, rect(22, 0, 23, 7)),
                (C, rect(22, 7, 11, 8)),
                (D, rect(33, 7, 12, 8)),
            ]
        );
        assert_eq!(
            tree.rectangles(size(40, 6)).unwrap(),
            vec![
                (A, rect(0, 0, 20, 6)),
                (B, rect(20, 0, 20, 3)),
                (C, rect(20, 3, 10, 3)),
                (D, rect(30, 3, 10, 3)),
            ]
        );
    }

    #[test]
    fn close_promotes_the_entire_sibling_and_returns_its_first_live_leaf() {
        let tree = three();
        let canvas = size(41, 11);
        let (promoted, next) = tree.close(A).unwrap();
        assert_eq!(next, B);
        assert_eq!(
            promoted.rectangles(canvas).unwrap(),
            vec![(B, rect(0, 0, 41, 5)), (C, rect(0, 5, 41, 6))]
        );
        assert!(promoted.close(A).is_err());
        assert!(promoted.split(A, Axis::Horizontal, D).is_err());
        let (single, next) = promoted.close(B).unwrap();
        assert_eq!(next, C);
        assert_eq!(
            single.rectangles(canvas).unwrap(),
            vec![(C, rect(0, 0, 41, 11))]
        );
        assert!(single.close(C).is_err());

        let (other, next) = tree.close(C).unwrap();
        assert_eq!(next, B);
        assert_eq!(
            other.rectangles(canvas).unwrap(),
            vec![(A, rect(0, 0, 20, 11)), (B, rect(20, 0, 21, 11))]
        );
    }

    #[test]
    fn cannot_introduce_duplicate_ids() {
        let tree = three();
        assert!(tree.split(A, Axis::Vertical, A).is_err());
        assert!(tree.split(A, Axis::Vertical, C).is_err());
    }

    #[test]
    fn minimum_is_enforced_for_every_leaf_including_the_root() {
        let leaf = Layout::new(A);
        let lr = leaf.split(A, Axis::Horizontal, B).unwrap();
        let nested = lr.split(B, Axis::Vertical, C).unwrap();
        for (layout, too_small) in [
            (&leaf, size(9, 3)),
            (&leaf, size(10, 2)),
            (&lr, size(19, 3)),
            (&nested, size(20, 5)),
        ] {
            assert!(
                layout
                    .rectangles(too_small)
                    .unwrap_err()
                    .to_string()
                    .contains("10x3")
            );
        }
        assert_eq!(
            nested.rectangles(size(20, 6)).unwrap(),
            vec![
                (A, rect(0, 0, 10, 6)),
                (B, rect(10, 0, 10, 3)),
                (C, rect(10, 3, 10, 3)),
            ]
        );
    }

    #[test]
    fn focus_uses_the_longest_shared_edge_then_the_top_or_left_neighbor() {
        use Direction::*;
        let tree = three();
        let mut rects = tree.rectangles(size(40, 13)).unwrap();
        assert_eq!(neighbor(&rects, A, Right), Some(C));
        assert_eq!(neighbor(&rects, C, Up), Some(B));
        assert_eq!(neighbor(&rects, B, Down), Some(C));
        assert_eq!(neighbor(&rects, C, Left), Some(A));
        assert_eq!(neighbor(&rects, A, Left), None);
        assert_eq!(neighbor(&rects, B, Right), None);
        assert_eq!(neighbor(&rects, D, Down), None);
        rects = tree.rectangles(size(40, 12)).unwrap();
        rects.reverse();
        assert_eq!(neighbor(&rects, A, Right), Some(B));

        let tree = Layout::new(A)
            .split(A, Axis::Vertical, B)
            .unwrap()
            .split(B, Axis::Horizontal, C)
            .unwrap();
        let rects = tree.rectangles(size(41, 12)).unwrap();
        assert_eq!(neighbor(&rects, A, Down), Some(C));
        let mut rects = tree.rectangles(size(40, 12)).unwrap();
        rects.reverse();
        assert_eq!(neighbor(&rects, A, Down), Some(B));
    }
}
