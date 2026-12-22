//! Ghost Slot reservation lifecycle, in-place tile claiming, expiry deadlines, and title-free
//! `UiGhostDisplay` snapshots for visible workspaces.

use super::*;
impl<B: WorkspaceBackend> WorkspaceRuntime<B> {
    pub(in crate::app) fn alloc_launch_seq(&mut self) -> u64 {
        let seq = self.next_launch_seq.max(1);
        self.next_launch_seq = seq.saturating_add(1);
        seq
    }

    /// Whether `bundle_id`'s initial launched window is expected to tile rather than float, pin,
    /// or be ignored by app-wide rules, built-in defaults, or `settings.float_new_windows`.
    #[must_use]
    pub(in crate::app) fn bundle_launches_tiled(&self, bundle_id: &str) -> bool {
        let patch = self.config.bundle_patch(bundle_id);
        if patch.floats() || patch.is_ignored() {
            return false;
        }
        if self.config.float_new_windows()
            && patch.management != Some(crate::config::Management::Tile)
        {
            return false;
        }
        true
    }

    pub(in crate::app) fn is_pending_launch_active(
        &self,
        pending: &PendingLaunch,
        now: Instant,
    ) -> bool {
        !pending.satisfied
            && now.saturating_duration_since(pending.launched_at) < launch::LAUNCH_ROUTE_TIMEOUT
            && self.workspaces.is_enabled(pending.workspace)
            && self
                .scope
                .manages_selector(self.workspaces.assignment(pending.workspace))
    }

    /// Earliest instant an active unsatisfied pending launch expires, so `MainThreadAgent`
    /// schedules a retile at `launched_at + LAUNCH_ROUTE_TIMEOUT` even on an idle desk.
    #[must_use]
    pub(in crate::app) fn earliest_pending_launch_expiry(&self) -> Option<Instant> {
        if self.pending_launches.is_empty() {
            return None;
        }
        let now = self.backend.now();
        self.pending_launches
            .values()
            .filter(|pending| self.is_pending_launch_active(pending, now))
            .map(|pending| pending.launched_at + launch::LAUNCH_ROUTE_TIMEOUT)
            .min()
    }

    pub(in crate::app) fn clear_all_pending_launches(&mut self) {
        self.pending_launches.clear();
        self.workspaces.clear_ghost_stages();
    }

    /// Syncs `workspace`'s reserved ghost slots against active `PendingLaunch`es, claiming any
    /// ghost slot whose arriving window is now bound as a tile on `workspace`.
    pub(in crate::app) fn claim_and_sync_ghost_stage(
        &mut self,
        workspace: WorkspaceId,
        canvas: crate::Rect,
    ) -> bool {
        if self.pending_launches.is_empty() && !self.workspaces.engine(workspace).has_ghost_stage()
        {
            return false;
        }
        let now = self.backend.now();
        let mut raw_claims: Vec<(u64, crate::SlotId, crate::SlotId)> = Vec::new();
        let mut claimed_real: HashSet<crate::SlotId> = HashSet::new();

        let mut keys_for_ws: Vec<String> = self
            .pending_launches
            .iter()
            .filter(|(_, pending)| pending.workspace == workspace)
            .map(|(key, _)| key.clone())
            .collect();
        keys_for_ws.sort_by_key(|key| {
            self.pending_launches
                .get(key)
                .map_or(u64::MAX, |pending| pending.order)
        });

        for key in keys_for_ws {
            let (active, claimant, bundle_id, ghost_slot, order) = {
                let Some(pending) = self.pending_launches.get(&key) else {
                    continue;
                };
                (
                    self.is_pending_launch_active(pending, now),
                    pending.claimant.clone(),
                    pending.bundle_id.clone(),
                    pending.ghost_slot,
                    pending.order,
                )
            };
            if !active {
                if let Some(pending) = self.pending_launches.get_mut(&key) {
                    pending.ghost_slot = None;
                }
                continue;
            }
            let matched_real = if let Some(claimant) = claimant.as_ref() {
                if let Some(real_slot) = self.workspaces.engine(workspace).slot_for_window(claimant)
                {
                    Some(real_slot)
                } else if self.workspaces.floating_workspace_of(claimant) == Some(workspace) {
                    if let Some(pending) = self.pending_launches.get_mut(&key) {
                        pending.satisfied = true;
                        pending.claimant = None;
                        pending.ghost_slot = None;
                    }
                    continue;
                } else {
                    None
                }
            } else {
                self.workspaces
                    .engine(workspace)
                    .model()
                    .workspace
                    .slots
                    .iter()
                    .find_map(|slot| {
                        let window = slot.bound_window()?;
                        if claimed_real.contains(&slot.id) {
                            return None;
                        }
                        let known = self.bundle_id(&window.app)?;
                        crate::config::same_bundle_id(known, &bundle_id).then_some(slot.id)
                    })
            };

            if let Some(real_slot) = matched_real {
                claimed_real.insert(real_slot);
                if let Some(ghost_id) = ghost_slot {
                    raw_claims.push((order, ghost_id, real_slot));
                }
                if let Some(pending) = self.pending_launches.get_mut(&key) {
                    pending.satisfied = true;
                    pending.claimant = None;
                    pending.ghost_slot = None;
                }
            }
        }

        raw_claims.sort_by_key(|(order, _, _)| *order);
        let claims: Vec<(crate::SlotId, crate::SlotId)> = raw_claims
            .into_iter()
            .map(|(_, ghost_id, real_id)| (ghost_id, real_id))
            .collect();

        let mut active_ghosts: Vec<(u64, crate::SlotId)> = self
            .pending_launches
            .values()
            .filter(|pending| {
                pending.workspace == workspace
                    && self.is_pending_launch_active(pending, now)
                    && self.bundle_launches_tiled(&pending.bundle_id)
            })
            .filter_map(|pending| Some((pending.order, pending.ghost_slot?)))
            .collect();
        active_ghosts.sort_by_key(|(order, _)| *order);
        let ghost_ids: Vec<crate::SlotId> = active_ghosts.into_iter().map(|(_, id)| id).collect();

        let anchor = self.insertion_anchor(workspace);
        let mode = self.config.layout();
        self.workspaces
            .engine_mut(workspace)
            .sync_ghost_slots(&ghost_ids, &claims, mode, canvas, anchor)
    }

    /// Active title-free Ghost Slot overlays across currently visible managed displays.
    #[must_use]
    pub(in crate::app) fn ghost_displays(
        &self,
        visible: &[ResolvedWorkspace],
    ) -> Vec<UiGhostDisplay> {
        if self.pending_launches.is_empty() {
            return Vec::new();
        }
        let now = self.backend.now();
        let mut active_any = false;
        let mut out = Vec::new();
        for resolved in visible {
            if !self.scope.manages_selector(&resolved.selector) {
                continue;
            }
            let workspace = resolved.workspace;
            let mut active: Vec<&PendingLaunch> = self
                .pending_launches
                .values()
                .filter(|pending| {
                    pending.workspace == workspace
                        && self.is_pending_launch_active(pending, now)
                        && pending.ghost_slot.is_some()
                        && self.bundle_launches_tiled(&pending.bundle_id)
                })
                .collect();
            if active.is_empty() {
                continue;
            }
            if !active_any {
                if self.backend.displays_asleep() {
                    return Vec::new();
                }
                active_any = true;
            }
            active.sort_by_key(|pending| pending.order);
            let engine = self.workspaces.engine(workspace);
            let real_tiles = engine.bound_windows().len();
            let settings = self.layout_settings(resolved.output);
            if !self.workspaces.deck(workspace).is_split() {
                if real_tiles > 0 {
                    continue;
                }
                if let Some(first) = active.first()
                    && let Some(slot_id) = first.ghost_slot
                {
                    out.push(UiGhostDisplay {
                        display_id: resolved.display_id.clone(),
                        screen: resolved.screen,
                        workspace: Some(workspace),
                        slots: vec![UiGhostSlot {
                            key: crate::runtime::ghost::ghost_slot_key(slot_id),
                            bundle_id: first.bundle_id.clone(),
                            frame: settings.single(),
                            single: true,
                        }],
                    });
                }
                continue;
            }
            let placements = engine.ghost_placements(&settings);
            let single = real_tiles == 0 && placements.len() == 1;
            let slots: Vec<UiGhostSlot> = placements
                .into_iter()
                .filter_map(|(slot_id, frame)| {
                    let pending = active
                        .iter()
                        .find(|pending| pending.ghost_slot == Some(slot_id))?;
                    Some(UiGhostSlot {
                        key: crate::runtime::ghost::ghost_slot_key(slot_id),
                        bundle_id: pending.bundle_id.clone(),
                        frame,
                        single,
                    })
                })
                .collect();
            if !slots.is_empty() {
                out.push(UiGhostDisplay {
                    display_id: resolved.display_id.clone(),
                    screen: resolved.screen,
                    workspace: Some(workspace),
                    slots,
                });
            }
        }
        out
    }
}
