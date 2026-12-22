//! Pure in-memory layout reservation for active `PendingLaunch` ghost slots.
//!
//! Ghost slot IDs live in a disjoint high bit-space (`GHOST_SLOT_BIT`) and never enter
//! `Engine::model` or `Engine::layout` (`WorkspaceState`), so `workspace-state.json` and
//! `parked-windows.json` stay 100% free of placeholder entries while live tiles lay out directly
//! into their final split frames alongside launching siblings.

use std::collections::HashSet;

use crate::{Rect, Settings, SlotId, config::LayoutMode, layout_tree::LayoutTree};

use super::{DisplayFit, Engine, WindowMinimums};

pub(crate) const GHOST_SLOT_BIT: u64 = 1 << 62;

#[must_use]
pub(crate) const fn ghost_slot_id(seq: u64) -> SlotId {
    SlotId(GHOST_SLOT_BIT | seq)
}

#[must_use]
pub(crate) const fn ghost_slot_key(id: SlotId) -> u64 {
    id.0 & !GHOST_SLOT_BIT
}

#[must_use]
pub(crate) const fn is_ghost_slot(id: SlotId) -> bool {
    (id.0 & GHOST_SLOT_BIT) != 0
}

#[derive(Clone, Debug)]
pub(super) struct GhostStage {
    pub(super) slots: Vec<SlotId>,
    pub(super) layout: LayoutTree,
    pub(super) fit: Option<DisplayFit>,
    pub(super) mode: LayoutMode,
    pub(super) canvas: Rect,
}

impl Engine {
    #[must_use]
    pub(crate) const fn has_ghost_stage(&self) -> bool {
        self.ghost_stage.is_some()
    }

    pub(crate) fn clear_ghost_stage(&mut self) -> bool {
        if self.ghost_stage.take().is_some() {
            self.invalidate();
            true
        } else {
            false
        }
    }

    /// Reserved ghost-slot frames in `settings`'s display space, matching real tile spacing and
    /// minimum-size fitting to the point.
    #[must_use]
    pub(crate) fn ghost_placements(&self, settings: &Settings) -> Vec<(SlotId, Rect)> {
        let Some(stage) = &self.ghost_stage else {
            return Vec::new();
        };
        if stage.slots.is_empty() {
            return Vec::new();
        }
        settings
            .spacing
            .place(
                settings.usable(),
                self.display_layout().placements(settings.canvas()),
            )
            .into_iter()
            .filter(|(id, _)| is_ghost_slot(*id) && stage.slots.contains(id))
            .collect()
    }

    /// Projects `tree` down to only real slots currently in `self.model.workspace.slots`.
    pub(super) fn retain_real_layout(
        &self,
        tree: &LayoutTree,
        mode: LayoutMode,
        canvas: Rect,
    ) -> LayoutTree {
        let real_ids: HashSet<SlotId> = self
            .model
            .workspace
            .slots
            .iter()
            .map(|slot| slot.id)
            .collect();
        let reorient = mode == LayoutMode::Dwindle && canvas.width > 0 && canvas.height > 0;
        let mut projected = tree.retained_for(&real_ids, tree.root_axis(), canvas, reorient);
        projected.sync_near(
            projected.root_axis(),
            &self.model.workspace.slots,
            self.insertion_focus,
            mode,
            canvas,
        );
        debug_assert!(projected.validate(&self.model.workspace.slots).is_ok());
        projected
    }

    /// Commits an edited staged layout tree and re-projects the ghost-free `self.layout` using
    /// the stage's recorded `(mode, canvas)`, keeping persisted state aligned with `sync_ghost_slots`.
    pub(super) fn commit_ghost_stage_layout(&mut self, layout: LayoutTree) {
        let Some((mode, canvas)) = self
            .ghost_stage
            .as_ref()
            .map(|stage| (stage.mode, stage.canvas))
        else {
            return;
        };
        let real = self.retain_real_layout(&layout, mode, canvas);
        if let Some(stage) = &mut self.ghost_stage {
            stage.layout = layout;
            stage.fit = None;
        }
        self.layout = real;
        self.commit_layout();
    }

    /// Prunes any removed real slots from `ghost_stage` when a tile leaves outside a cycle
    /// (`take_slot_with`, `take_all_slots`, `forget_app_with`).
    pub(super) fn prune_ghost_stage_real_slots(&mut self, mode: LayoutMode, canvas: Rect) {
        let Some(stage) = &mut self.ghost_stage else {
            return;
        };
        stage.mode = mode;
        stage.canvas = canvas;
        let mut desired: Vec<SlotId> = self
            .model
            .workspace
            .slots
            .iter()
            .map(|slot| slot.id)
            .collect();
        desired.extend(stage.slots.iter().copied());
        let shown = stage
            .fit
            .as_ref()
            .and_then(|fit| fit.tree.as_ref())
            .cloned();
        if stage.layout.sync_ids(
            stage.layout.root_axis(),
            &desired,
            self.insertion_focus,
            mode,
            canvas,
            shown.as_ref(),
        ) {
            stage.fit = None;
        }
    }

    /// Synchronizes active `ghost_slots` and any newly satisfied `(ghost_id, real_id)` `claims`
    /// into this workspace's layout, keeping `self.layout` strictly ghost-free for persistence.
    pub(crate) fn sync_ghost_slots(
        &mut self,
        ghost_slots: &[SlotId],
        claims: &[(SlotId, SlotId)],
        mode: LayoutMode,
        canvas: Rect,
        anchor: Option<SlotId>,
    ) -> bool {
        if self.ghost_stage.is_none() && ghost_slots.is_empty() && claims.is_empty() {
            return false;
        }
        let prev_layout = self.display_layout().clone();
        let prev_slots = self
            .ghost_stage
            .as_ref()
            .map(|stage| stage.slots.clone())
            .unwrap_or_default();

        let mut stage = self.ghost_stage.take().unwrap_or_else(|| GhostStage {
            slots: Vec::new(),
            layout: self.layout.clone(),
            fit: None,
            mode,
            canvas,
        });
        stage.mode = mode;
        stage.canvas = canvas;

        let mut claimed_any = false;
        for &(ghost_id, real_id) in claims {
            if self.model.slot(real_id).is_some() && stage.layout.replace_slot(ghost_id, real_id) {
                claimed_any = true;
            }
        }
        if claimed_any {
            stage.fit = None;
        }

        let mut desired: Vec<SlotId> = self
            .model
            .workspace
            .slots
            .iter()
            .map(|slot| slot.id)
            .collect();
        for &ghost_id in ghost_slots {
            if is_ghost_slot(ghost_id) && !desired.contains(&ghost_id) {
                desired.push(ghost_id);
            }
        }

        let shown = stage
            .fit
            .as_ref()
            .and_then(|fit| fit.tree.as_ref())
            .cloned();
        if stage.layout.sync_ids(
            stage.layout.root_axis(),
            &desired,
            anchor.or(self.insertion_focus),
            mode,
            canvas,
            shown.as_ref(),
        ) {
            stage.fit = None;
        }

        let real_only = self.retain_real_layout(&stage.layout, mode, canvas);
        if self.layout != real_only {
            self.layout = real_only;
            self.fit = None;
        }

        if ghost_slots.is_empty() {
            self.ghost_stage = None;
        } else {
            stage.slots = ghost_slots
                .iter()
                .copied()
                .filter(|id| is_ghost_slot(*id))
                .collect();
            self.ghost_stage = Some(stage);
        }

        let next_slots = self
            .ghost_stage
            .as_ref()
            .map(|stage| stage.slots.as_slice())
            .unwrap_or(&[]);
        let changed =
            claimed_any || prev_slots != next_slots || *self.display_layout() != prev_layout;
        if changed {
            self.invalidate();
        }
        changed
    }

    pub(super) fn fit_ghost_minimums(
        &mut self,
        settings: &Settings,
        minimums: &WindowMinimums,
    ) -> Option<bool> {
        self.ghost_stage.as_ref()?;
        let output = settings.canvas();
        let slots = self.slot_minimums(settings, minimums);
        let stage = self.ghost_stage.as_mut()?;
        if slots.is_empty() {
            return Some(stage.fit.take().is_some_and(|fit| fit.tree.is_some()));
        }
        let mode = settings.layout;
        if stage
            .fit
            .as_ref()
            .is_some_and(|fit| fit.output == output && fit.minimums == slots && fit.mode == mode)
        {
            return Some(false);
        }
        let tree = stage.layout.fitted(output, &slots, mode);
        let changed = stage.fit.as_ref().and_then(|fit| fit.tree.as_ref()) != tree.as_ref();
        stage.fit = Some(DisplayFit {
            output,
            minimums: slots,
            mode,
            tree,
        });
        Some(changed)
    }
}
