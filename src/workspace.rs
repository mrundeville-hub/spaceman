use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use crate::{Engine, PhysicalWindowId};

mod deck;
mod display_map;
mod id;
mod lanes;
mod pools;
mod residency;
mod state;
pub(crate) use deck::DeckMode;
pub(crate) use display_map::DisplayMap;
pub use id::WorkspaceId;
pub(crate) use residency::{FloatCause, Residency};
pub(crate) use state::{SavedSlot, WorkspaceState};

#[derive(Clone, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
pub enum DisplaySelector {
    Main,
    Secondary,
    Preferred(String),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum DisplayTarget {
    Next,
    Prev,
    Selector(DisplaySelector),
}

/// One step along a display's workspaces, in `settings.workspace_order`: `switch next|prev`
/// and `move next|prev` (the Workspace Steps Lab). Steps stop at either end.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspaceStep {
    Next,
    Prev,
}

impl WorkspaceStep {
    /// Parses `next` or `prev`.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "next" => Some(Self::Next),
            "prev" => Some(Self::Prev),
            _ => None,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Next => "next",
            Self::Prev => "prev",
        }
    }

    /// The workspace one step from `current` in `ordered`, or `None` past either end or when
    /// `current` is not listed.
    #[must_use]
    pub fn target(self, ordered: &[WorkspaceId], current: WorkspaceId) -> Option<WorkspaceId> {
        let index = ordered.iter().position(|workspace| *workspace == current)?;
        match self {
            Self::Next => ordered.get(index + 1).copied(),
            Self::Prev => index
                .checked_sub(1)
                .and_then(|index| ordered.get(index).copied()),
        }
    }
}

impl DisplaySelector {
    #[must_use]
    pub fn parse(value: &str) -> Self {
        match value {
            "main" => Self::Main,
            "secondary" => Self::Secondary,
            value => Self::Preferred(value.to_owned()),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Main => "main",
            Self::Secondary => "secondary",
            Self::Preferred(value) => value.as_str(),
        }
    }
}

/// The tile and float a workspace remembers as focused ([`Workspaces::focus_intent`]).
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FocusIntent {
    tile: Option<crate::SlotId>,
    float: Option<PhysicalWindowId>,
}

#[derive(Clone, Debug)]
pub struct Workspaces {
    engines: [Engine; WorkspaceId::TOTAL_SLOTS],
    assignments: [DisplaySelector; WorkspaceId::TOTAL_SLOTS],
    /// What each display lane and each physical display shows.
    displays: DisplayMap,
    /// Every managed window that holds no tile: floats (pinned or not) and the Scratchpad.
    residency: residency::WindowTable,
    enabled: HashSet<WorkspaceId>,
    last_focused: [Option<crate::SlotId>; WorkspaceId::TOTAL_SLOTS],
    last_focused_float: [Option<PhysicalWindowId>; WorkspaceId::TOTAL_SLOTS],
    decks: [DeckMode; WorkspaceId::TOTAL_SLOTS],
    /// `layout = "scrolling"`: every workspace not in Fullscreen Layout is a strip.
    scrolling: bool,
    per_display: bool,
}

impl Default for Workspaces {
    fn default() -> Self {
        Self {
            engines: std::array::from_fn(|_| Engine::default()),
            assignments: std::array::from_fn(|index| {
                if index < WorkspaceId::COUNT {
                    Self::default_assignment(WorkspaceId::from_index(index))
                } else {
                    DisplaySelector::Secondary
                }
            }),
            displays: DisplayMap::new([
                (DisplaySelector::Main, WorkspaceId::ONE),
                (DisplaySelector::Secondary, WorkspaceId::SIX),
            ]),
            residency: residency::WindowTable::default(),
            enabled: WorkspaceId::numbered().collect(),
            last_focused: std::array::from_fn(|_| None),
            last_focused_float: std::array::from_fn(|_| None),
            decks: [DeckMode::Split; WorkspaceId::TOTAL_SLOTS],
            scrolling: false,
            per_display: false,
        }
    }
}

impl Workspaces {
    #[must_use]
    pub(crate) fn state(&self) -> WorkspaceState {
        // An emptied workspace still keeps a split direction chosen for it (#402).
        let default_layout = crate::layout_tree::LayoutTree::default();
        let base_engines = &self.engines[..WorkspaceId::COUNT];
        let workspace_count = base_engines
            .iter()
            .rposition(|engine| {
                !engine.model().workspace.slots.is_empty() || *engine.layout() != default_layout
            })
            .map_or(WorkspaceId::NUMBERED_COUNT, |index| index + 1)
            .max(WorkspaceId::NUMBERED_COUNT);
        let fullscreen_flags: Vec<bool> = self.decks[..WorkspaceId::COUNT]
            .iter()
            .map(|deck| deck.is_monocle())
            .collect();
        let has_fronts = self.displays.fronts().next().is_some();
        let active_keeps = |lane: &DisplaySelector, ws: WorkspaceId| {
            ws.index() < WorkspaceId::COUNT
                && !(self.per_display
                    && has_fronts
                    && *lane != DisplaySelector::Main
                    && ws.letter().is_some()
                    && !self
                        .displays
                        .fronts()
                        .any(|(_, front_lane, _)| front_lane == lane))
        };
        WorkspaceState {
            active: sorted(
                self.displays
                    .lanes()
                    .filter(|(lane, ws)| active_keeps(lane, *ws))
                    .map(|(lane, ws)| (lane.clone(), ws)),
            ),
            previous: sorted(
                self.displays
                    .previous_lanes()
                    .filter(|(lane, ws)| {
                        ws.index() < WorkspaceId::COUNT
                            && self.displays.lane(lane).is_some_and(|active_ws| {
                                active_ws.pool().is_some() || active_keeps(lane, active_ws)
                            })
                    })
                    .map(|(lane, ws)| (lane.clone(), ws)),
            ),
            fronts: self.displays.fronts_in_order(),
            axes: Vec::new(),
            layouts: base_engines
                .iter()
                .take(workspace_count)
                .map(|engine| engine.layout().clone())
                .collect(),
            slots: base_engines
                .iter()
                .take(workspace_count)
                .map(|engine| {
                    let slots = engine.model().workspace.slots.iter();
                    slots.map(|slot| SavedSlot::new(slot, engine)).collect()
                })
                .collect(),
            floating: sorted(
                self.floating_entries()
                    .filter(|(_, ws)| ws.index() < WorkspaceId::COUNT)
                    .map(|(window, workspace)| (window.clone(), workspace)),
            ),
            pinned: sorted(self.residency.hand_pinned().cloned()),
            last_focused: trimmed(&self.last_focused[..WorkspaceId::COUNT], Option::is_some),
            fullscreen_layout: trimmed(&fullscreen_flags, |enabled| *enabled),
            maximized: Vec::new(),
            display_pools: self.saved_display_pools(),
        }
    }

    pub(crate) fn restore(&mut self, state: WorkspaceState) {
        self.enabled.extend(state.named_workspaces_in_use());
        let WorkspaceState {
            active,
            previous,
            fronts,
            axes,
            layouts,
            slots,
            floating,
            pinned,
            last_focused,
            fullscreen_layout,
            maximized,
            display_pools,
        } = state;
        for (index, saved) in slots.into_iter().take(WorkspaceId::COUNT).enumerate() {
            let workspace = WorkspaceId::from_index(index);
            for saved in &saved {
                saved.restore_into(self.engine_mut(workspace));
            }
            let layout = layouts.get(index).cloned().unwrap_or_else(|| {
                crate::layout_tree::LayoutTree::weighted_flat(
                    axes.get(index).copied().unwrap_or_default(),
                    saved.iter().map(|slot| (slot.id, slot.weight)),
                )
            });
            self.engine_mut(workspace).restore_layout(layout);
        }
        let mut restored_named_lanes = HashSet::new();
        for (selector, workspace) in active {
            if self.assignment(workspace) == &selector {
                if (self.per_display || !display_pools.is_empty())
                    && selector != DisplaySelector::Main
                    && workspace.letter().is_some()
                    && !fronts.is_empty()
                    && !fronts.iter().any(|(_, lane)| lane == &selector)
                {
                    continue;
                }
                if workspace.letter().is_some() {
                    restored_named_lanes.insert(selector.clone());
                }
                self.displays.set_lane(selector, workspace);
            }
        }
        if self.per_display {
            // Clear cold-boot non-Main named-workspace seeds that were not actually
            // active in saved state so restore_fronts / sync_display_pools never
            // mistake them for user-selected named lanes.
            let stale_named: Vec<DisplaySelector> = self
                .displays
                .lanes()
                .filter(|(selector, ws)| {
                    **selector != DisplaySelector::Main
                        && ws.letter().is_some()
                        && !restored_named_lanes.contains(*selector)
                })
                .map(|(selector, _)| selector.clone())
                .collect();
            for selector in stale_named {
                self.displays.remove_lane(&selector);
            }
        }
        // The saved state does not say why a window floated, so every restored float floats
        // by hand until its first observation settles whether a float rule holds it.
        for (window, workspace) in floating {
            if self.workspace_of(&window).is_none() {
                self.float(window, workspace, FloatCause::Restored);
            }
        }
        for index in 0..WorkspaceId::COUNT {
            let workspace = WorkspaceId::from_index(index);
            let valid_slot = |slots: &[Option<crate::SlotId>]| {
                slots
                    .get(index)
                    .copied()
                    .flatten()
                    .filter(|slot| self.has_slot(workspace, *slot))
            };
            let legacy_maximized = valid_slot(&maximized);
            self.last_focused[index] = legacy_maximized.or_else(|| valid_slot(&last_focused));
            let monocle = fullscreen_layout.get(index).copied().unwrap_or(false)
                || legacy_maximized.is_some();
            self.set_deck(workspace, DeckMode::from_fullscreen(monocle));
        }
        self.restore_display_pools(display_pools, &restored_named_lanes);
        // A lane's previous workspace is what its display showed before, which
        // another selector naming the same display may assign (#401). Restored
        // after display pools so pool active lanes are in place before comparing.
        for (selector, workspace) in previous {
            if self.is_enabled(workspace)
                && self
                    .active_for(&selector)
                    .is_some_and(|active| active != workspace)
            {
                self.displays.set_previous(selector, workspace);
            }
        }
        self.displays.restore_fronts(fronts);
        for window in pinned {
            let _: bool = self.pin(window);
        }
    }

    #[must_use]
    pub fn default_assignment(workspace: WorkspaceId) -> DisplaySelector {
        match workspace.number() {
            Some(number) if number >= 6 => DisplaySelector::Secondary,
            _ => DisplaySelector::Main,
        }
    }

    #[must_use]
    pub fn assignment(&self, workspace: WorkspaceId) -> &DisplaySelector {
        &self.assignments[workspace.index()]
    }

    pub fn enable(&mut self, workspace: WorkspaceId) {
        self.enabled.insert(workspace);
    }

    /// Disables every named workspace keep rejects that nothing refers to any
    /// more: no window, no display history, no Fullscreen Layout (#424).
    pub(crate) fn retain_named(&mut self, keep: impl Fn(WorkspaceId) -> bool) {
        let in_use = self.state().named_workspaces_in_use();
        let disabled: Vec<WorkspaceId> = self
            .enabled
            .iter()
            .copied()
            .filter(|workspace| {
                workspace.letter().is_some() && !keep(*workspace) && !in_use.contains(workspace)
            })
            .collect();
        if disabled.is_empty() {
            return;
        }
        for workspace in disabled {
            self.enabled.remove(&workspace);
            self.engines[workspace.index()]
                .restore_layout(crate::layout_tree::LayoutTree::default());
            self.assignments[workspace.index()] = Self::default_assignment(workspace);
            self.last_focused[workspace.index()] = None;
            self.last_focused_float[workspace.index()] = None;
            self.decks[workspace.index()] = DeckMode::Split;
        }
        let invalid_lanes: Vec<(DisplaySelector, WorkspaceId)> = self
            .displays
            .lanes()
            .filter(|(_, ws)| !self.is_enabled(*ws))
            .map(|(selector, ws)| (selector.clone(), ws))
            .collect();
        for (selector, ws) in invalid_lanes {
            match self.fallback_lane_replacement(&selector, ws) {
                Some(replacement) => {
                    self.displays.set_lane(selector, replacement);
                }
                None => self.displays.remove_lane(&selector),
            }
        }
        let enabled = &self.enabled;
        self.displays.retain_previous(|_, ws| enabled.contains(&ws));
    }

    #[must_use]
    pub fn is_enabled(&self, workspace: WorkspaceId) -> bool {
        self.enabled.contains(&workspace)
    }

    #[must_use]
    pub fn engine(&self, workspace: WorkspaceId) -> &Engine {
        &self.engines[workspace.index()]
    }

    pub fn engine_mut(&mut self, workspace: WorkspaceId) -> &mut Engine {
        &mut self.engines[workspace.index()]
    }

    #[cfg(test)]
    pub fn move_window(
        &mut self,
        window: &PhysicalWindowId,
        target: WorkspaceId,
    ) -> Option<WorkspaceId> {
        self.move_window_with(
            window,
            target,
            crate::config::LayoutMode::Columns,
            crate::Rect::default(),
            crate::Rect::default(),
        )
    }

    pub(crate) fn move_window_with(
        &mut self,
        window: &PhysicalWindowId,
        target: WorkspaceId,
        mode: crate::config::LayoutMode,
        source_output: crate::Rect,
        target_output: crate::Rect,
    ) -> Option<WorkspaceId> {
        let source = self.workspace_of(window)?;
        let source_index = source.index();
        let target_index = target.index();
        if source_index == target_index {
            return None;
        }
        let anchor = match mode {
            crate::config::LayoutMode::Dwindle | crate::config::LayoutMode::Scrolling => {
                self.last_focused[target_index]
            }
            crate::config::LayoutMode::Columns => None,
        };
        let (source_engine, target_engine) = if source_index < target_index {
            let (before, after) = self.engines.split_at_mut(target_index);
            (&mut before[source_index], &mut after[0])
        } else {
            let (before, after) = self.engines.split_at_mut(source_index);
            (&mut after[0], &mut before[target_index])
        };
        let slot = source_engine.take_slot_with(window, mode, source_output)?;
        target_engine.insert_slot_with(slot, mode, target_output, anchor);
        self.prune_intents(source);
        Some(source)
    }

    #[must_use]
    pub fn workspace_of(&self, window: &PhysicalWindowId) -> Option<WorkspaceId> {
        self.engines
            .iter()
            .position(|engine| {
                engine
                    .model()
                    .workspace
                    .slots
                    .iter()
                    .any(|slot| slot.identity_window() == window)
            })
            .map(WorkspaceId::from_index)
    }

    #[must_use]
    pub(crate) fn workspace_of_any(&self, window: &PhysicalWindowId) -> Option<WorkspaceId> {
        self.workspace_of(window)
            .or_else(|| self.floating_workspace_of(window))
    }

    /// The workspace's tiles in stable tile order, then its floats in a stable
    /// (app instance, window id) order so callers can walk them predictably.
    pub(crate) fn windows(&self, workspace: WorkspaceId) -> Vec<PhysicalWindowId> {
        let mut floats: Vec<_> = self
            .floating_entries()
            .filter(|(_, owner)| *owner == workspace)
            .map(|(window, _)| window.clone())
            .collect();
        floats.sort();
        let mut windows = self.engine(workspace).bound_windows();
        windows.extend(floats);
        windows
    }

    pub(crate) fn app_instances(
        &self,
        workspace: WorkspaceId,
    ) -> impl Iterator<Item = &crate::AppInstanceId> {
        self.engine(workspace)
            .model()
            .workspace
            .slots
            .iter()
            .map(|slot| &slot.identity_window().app)
    }

    pub(crate) fn app_owns_tiled_windows(&self, app: &crate::AppInstanceId) -> bool {
        WorkspaceId::all_slots()
            .any(|workspace| self.app_instances(workspace).any(|owner| owner == app))
    }

    pub(crate) fn app_owns_windows(&self, app: &crate::AppInstanceId) -> bool {
        self.app_owns_tiled_windows(app)
            || self
                .floating_entries()
                .any(|(window, _)| &window.app == app)
    }

    pub(crate) fn forget_app_with(
        &mut self,
        workspace: WorkspaceId,
        app: &crate::AppInstanceId,
        mode: crate::config::LayoutMode,
        output: crate::Rect,
    ) -> bool {
        let removed = self
            .engine_mut(workspace)
            .forget_app_with(app, mode, output);
        if removed {
            self.prune_intents(workspace);
        }
        removed
    }

    /// The one enabled workspace holding the app's windows, tiled or floating;
    /// none when they are spread over several. A pinned window shows on every
    /// workspace, so its home workspace does not count (#465).
    #[must_use]
    pub fn workspace_for_app(&self, app: &crate::AppInstanceId) -> Option<WorkspaceId> {
        self.workspace_for_live_app(app, |_| true)
    }

    /// [`Self::workspace_for_app`] counting only windows `alive` keeps. A bound
    /// window the window server no longer lists is closed and must not pull a
    /// switch to its workspace (#516); an unresolved slot counts only while at
    /// least one of its candidates is still alive (or it has none to check).
    #[must_use]
    pub fn workspace_for_live_app(
        &self,
        app: &crate::AppInstanceId,
        alive: impl Fn(&PhysicalWindowId) -> bool,
    ) -> Option<WorkspaceId> {
        let mut matches = WorkspaceId::all_slots().filter(|workspace| {
            self.is_enabled(*workspace)
                && (self
                    .engine(*workspace)
                    .model()
                    .workspace
                    .slots
                    .iter()
                    .any(|slot| {
                        slot.belongs_to(app)
                            && match &slot.binding {
                                crate::BindingState::Bound(window) => alive(window),
                                crate::BindingState::Unresolved { candidates, .. } => {
                                    candidates.is_empty() || candidates.iter().any(&alive)
                                }
                            }
                    })
                    || self.floating_entries().any(|(window, owner)| {
                        owner == *workspace
                            && &window.app == app
                            && !self.is_pinned(window)
                            && alive(window)
                    }))
        });
        let workspace = matches.next()?;
        matches.next().is_none().then_some(workspace)
    }

    /// Candidate evidence is reserved, not owned: only reconciliation may bind
    /// it. More than one reserving workspace means adoption must be deferred.
    pub(crate) fn replacement_workspaces<'a>(
        &'a self,
        window: &'a PhysicalWindowId,
    ) -> impl Iterator<Item = WorkspaceId> + 'a {
        WorkspaceId::all_slots().filter(|workspace| {
            self.engine(*workspace)
                .model()
                .workspace
                .slots
                .iter()
                .any(|slot| {
                    matches!(&slot.binding, crate::BindingState::Unresolved { candidates, .. }
                    if candidates.contains(window))
                })
        })
    }

    #[cfg(test)]
    pub fn forget_window(&mut self, workspace: WorkspaceId, window: &PhysicalWindowId) {
        self.forget_window_with(
            workspace,
            window,
            crate::config::LayoutMode::Columns,
            crate::Rect::default(),
        );
    }

    pub(crate) fn forget_window_with(
        &mut self,
        workspace: WorkspaceId,
        window: &PhysicalWindowId,
        mode: crate::config::LayoutMode,
        output: crate::Rect,
    ) {
        self.engine_mut(workspace)
            .take_slot_with(window, mode, output);
        self.prune_intents(workspace);
    }

    /// Remember `window` as the workspace's focused tile or float. Focusing a
    /// float records it without overwriting the remembered tile (#138, #240).
    pub(crate) fn remember_focus(&mut self, workspace: WorkspaceId, window: &PhysicalWindowId) {
        if let Some(slot) = self.engine(workspace).slot_for_window(window) {
            self.last_focused[workspace.index()] = Some(slot);
            self.last_focused_float[workspace.index()] = None;
        } else if self.floating_workspace_of(window) == Some(workspace) {
            self.last_focused_float[workspace.index()] = Some(window.clone());
        }
    }

    /// The tile and float `workspace` remembers as focused, for
    /// [`Self::restore_focus_intent`] to put back when a switch that changed them fails.
    pub(crate) fn focus_intent(&self, workspace: WorkspaceId) -> FocusIntent {
        FocusIntent {
            tile: self.last_focused[workspace.index()],
            float: self.last_focused_float[workspace.index()].clone(),
        }
    }

    pub(crate) fn restore_focus_intent(&mut self, workspace: WorkspaceId, intent: FocusIntent) {
        self.last_focused[workspace.index()] = intent.tile;
        self.last_focused_float[workspace.index()] = intent.float;
    }

    pub(crate) const fn last_focused_tile(&self, workspace: WorkspaceId) -> Option<crate::SlotId> {
        self.last_focused[workspace.index()]
    }

    pub(crate) fn restore_last_focused_tile(
        &mut self,
        workspace: WorkspaceId,
        slot: Option<crate::SlotId>,
    ) {
        self.last_focused[workspace.index()] = slot.filter(|&slot| self.has_slot(workspace, slot));
    }

    /// Remember `window`, focused while `workspace` shows where it sits. A pin
    /// from another workspace (its home hidden or elsewhere) counts as that
    /// workspace's focused float, so coming back refocuses it (#676). The
    /// caller has resolved the workspace the window shows on.
    pub(crate) fn remember_shown_focus(
        &mut self,
        workspace: WorkspaceId,
        window: &PhysicalWindowId,
    ) {
        if self.is_pinned(window) && self.floating_workspace_of(window) != Some(workspace) {
            self.last_focused_float[workspace.index()] = Some(window.clone());
        } else {
            self.remember_focus(workspace, window);
        }
    }

    /// The workspace's most recently focused floating window, if it still
    /// belongs to `workspace` or is a pin (which may show on any workspace of
    /// its display; callers check where it is).
    pub(crate) fn preferred_float_focus(&self, workspace: WorkspaceId) -> Option<PhysicalWindowId> {
        self.last_focused_float[workspace.index()]
            .as_ref()
            .filter(|window| {
                self.floating_workspace_of(window) == Some(workspace) || self.is_pinned(window)
            })
            .cloned()
    }

    pub(crate) fn preferred_focus(&self, workspace: WorkspaceId) -> Option<PhysicalWindowId> {
        let slot = self.last_focused[workspace.index()]?;
        self.engine(workspace)
            .model()
            .slot(slot)?
            .bound_window()
            .cloned()
    }

    /// How the workspace shows its tiles.
    pub(crate) fn deck(&self, workspace: WorkspaceId) -> DeckMode {
        match self.decks[workspace.index()] {
            DeckMode::Split if self.scrolling => DeckMode::Strip,
            deck => deck,
        }
    }

    pub(crate) const fn set_scrolling(&mut self, scrolling: bool) {
        self.scrolling = scrolling;
    }

    /// An empty workspace always shows its (nonexistent) tiles split, so the
    /// next window to arrive starts in the ordinary layout.
    pub(crate) fn set_deck(&mut self, workspace: WorkspaceId, deck: DeckMode) {
        let empty = self.engine(workspace).model().workspace.slots.is_empty();
        self.decks[workspace.index()] = DeckMode::from_fullscreen(deck.is_monocle() && !empty);
    }

    pub(crate) fn prune_intents(&mut self, workspace: WorkspaceId) {
        let index = workspace.index();
        self.last_focused[index] =
            self.last_focused[index].filter(|slot| self.has_slot(workspace, *slot));
        self.set_deck(workspace, self.decks[index]);
    }

    pub(super) fn has_slot(&self, workspace: WorkspaceId, slot: crate::SlotId) -> bool {
        self.engine(workspace).model().slot(slot).is_some()
    }

    pub(crate) fn clear_ghost_stages(&mut self) {
        for engine in &mut self.engines {
            engine.clear_ghost_stage();
        }
    }

    pub(crate) fn inactive_windows_except(
        &self,
        visible: &HashSet<WorkspaceId>,
    ) -> Vec<(WorkspaceId, PhysicalWindowId)> {
        WorkspaceId::all_slots()
            .filter(|workspace| self.is_enabled(*workspace) && !visible.contains(workspace))
            .flat_map(|workspace| {
                self.windows(workspace)
                    .into_iter()
                    .map(move |window| (workspace, window))
            })
            .collect()
    }
}

fn sorted<T: Ord>(items: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut items: Vec<_> = items.into_iter().collect();
    items.sort();
    items
}

fn trimmed<T: Clone>(items: &[T], keep: impl Fn(&T) -> bool) -> Vec<T> {
    let length = items.iter().rposition(keep).map_or(0, |index| index + 1);
    items[..length].to_vec()
}

#[cfg(test)]
mod tests;
