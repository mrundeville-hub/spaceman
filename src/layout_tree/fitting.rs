//! Derive a display layout from the user's split tree and known window sizes.
//! Never write these temporary groupings to workspace state.
use std::collections::HashMap;

use super::{
    Child, LayoutTree, Node, extent,
    sizing::{pixel_weight, required_extent},
};
use crate::{Axis, Rect, SlotId, config::LayoutMode};

impl LayoutTree {
    /// Only Dwindle may stack tiles that do not fit side by side. Columns stay
    /// columns, so theirs overlap instead.
    pub(crate) fn fitted(
        &self,
        output: Rect,
        minimums: &HashMap<SlotId, (i32, i32)>,
        mode: LayoutMode,
    ) -> Option<Self> {
        if minimums.is_empty() {
            return None;
        }
        let mut candidate = self.clone();
        match mode {
            LayoutMode::Dwindle => group_if_needed(&mut candidate.root, output, minimums),
            LayoutMode::Columns | LayoutMode::Scrolling => {
                overlap_if_needed(&mut candidate.root, output, minimums)
            }
        }
        candidate.fit_minimums(output, minimums);
        (candidate != *self).then_some(candidate)
    }

    /// Whether this fit groups tiles that `requested` keeps apart, so it
    /// differs in more than weights and an edit to it must never be saved.
    pub(crate) fn regroups(&self, requested: &Self) -> bool {
        !same_shape(&self.root, &requested.root)
    }
}

fn same_shape(left: &Node, right: &Node) -> bool {
    match (left, right) {
        (Node::Leaf(left), Node::Leaf(right)) => left == right,
        (
            Node::Split {
                axis: left_axis,
                children: left,
                ..
            },
            Node::Split {
                axis: right_axis,
                children: right,
                ..
            },
        ) => {
            left_axis == right_axis
                && left.len() == right.len()
                && left
                    .iter()
                    .zip(right)
                    .all(|(left, right)| same_shape(&left.node, &right.node))
        }
        _ => false,
    }
}

/// Share a shortage no split of `output` can cover: the last tile keeps its
/// minimum, so its window ends at the display's edge instead of past it, and the
/// others overlap in proportion to theirs. No tile drops below half an even share.
fn overlap_if_needed(node: &mut Node, output: Rect, minimums: &HashMap<SlotId, (i32, i32)>) {
    let Node::Split { children, axis, .. } = node else {
        return;
    };
    let total = extent(output, *axis);
    let required: Vec<_> = children
        .iter()
        .map(|child| required_extent(&child.node, *axis, minimums))
        .collect();
    let [others @ .., last] = required.as_slice() else {
        return;
    };
    if others.is_empty() || required.iter().sum::<i32>() <= total {
        return;
    }
    let count = required.len() as i32;
    let floor = total / (2 * count);
    let last = (*last).clamp(floor, total - floor * (count - 1));
    let spare = i64::from(total - last - floor * (count - 1));
    let wanted: Vec<_> = others
        .iter()
        .map(|&r| i64::from((r - floor).max(0)))
        .collect();
    let all_wanted = wanted.iter().sum::<i64>().max(1);
    for (child, wanted) in children.iter_mut().zip(wanted) {
        child.weight = pixel_weight(floor + (spare * wanted / all_wanted) as i32);
    }
    if let Some(child) = children.last_mut() {
        child.weight = pixel_weight(last);
    }
}

/// Grouping neighbors on the other axis saves the smaller of their two
/// required extents, and costs the sum of their cross-axis minimums. Prefer
/// the trailing pair to keep the leading tile in place.
fn group_if_needed(node: &mut Node, output: Rect, minimums: &HashMap<SlotId, (i32, i32)>) {
    let Node::Split { children, axis, .. } = node else {
        return;
    };
    let cross = match axis {
        Axis::Horizontal => Axis::Vertical,
        Axis::Vertical => Axis::Horizontal,
    };
    let sizes: Vec<_> = children
        .iter()
        .map(|child| {
            (
                i64::from(required_extent(&child.node, *axis, minimums)),
                i64::from(required_extent(&child.node, cross, minimums)),
            )
        })
        .collect();
    let shortage = sizes.iter().map(|s| s.0).sum::<i64>() - i64::from(extent(output, *axis));
    let available = i64::from(extent(output, cross));
    if shortage <= 0 || sizes.iter().any(|s| s.1 > available) {
        return;
    }
    let Some(index) = sizes.windows(2).rposition(|pair| {
        pair[0].0.min(pair[1].0) >= shortage && pair[0].1 + pair[1].1 <= available
    }) else {
        return;
    };
    let mut right = children.remove(index + 1);
    let mut left = children.remove(index);
    let weight = left.weight.saturating_add(right.weight);
    left.weight = 1;
    right.weight = 1;
    let stack = Node::Split {
        axis: cross,
        auto_axis: false,
        children: vec![left, right],
    };
    if children.is_empty() {
        *node = stack;
    } else {
        children.insert(
            index,
            Child {
                weight,
                node: stack,
            },
        );
    }
}
