// SPDX-License-Identifier: GPL-3.0-or-later
//! Workspaces (Phase C6) — dynamic Spaces, macOS-style.
//!
//! The workspace model: a list of workspaces, each holding a set of
//! window ids (registry ids, in mapping order); one current workspace.
//! Windows live in exactly one workspace. Only the current workspace's
//! windows are mapped in the `Space` — the rest keep their state but
//! render nothing and receive no input.
//!
//! The model is dynamic (Kevon, 2026-12-05): workspaces are created as
//! needed — switching to an index past the end creates the workspaces
//! up to it, and moving a window to such an index creates them too.
//! There is no fixed count. Empty non-first workspaces are pruned when
//! switching away (the macOS Spaces behaviour: an empty Space collapses
//! when you leave it); workspace 0 never prunes, so there is always at
//! least one workspace.
//!
//! The compositor is mechanism; the Shell defines policy — the four
//! C6 decisions (see `~/workspace/sevynos-genesis-complete/C6-DECISIONS.md`)
//! are the policy, and the workspace keys are the chords they point
//! at (see `DESIGN.md` in the C6 work dir, and the C10 design for the
//! move: Ctrl+arrows became the snap keys, so the workspace chords
//! moved one modifier over): Ctrl-Cmd-Left / Ctrl-Cmd-Right switch
//! workspaces, Ctrl-Cmd-Shift-Left / Ctrl-Cmd-Shift-Right move the
//! focused window to the adjacent workspace, and dragging a window
//! between workspaces happens in the overview. The dock is not involved
//! (decision 4: keep as-is).
//!
//! The model itself (`WorkspaceState`) is pure — no compositor state —
//! so it is unit-testable without a display. The `GenesisState` methods
//! below are the thin layer that applies a model change to the scene
//! (map/unmap + focus) and reports it to the bridge.

use serde::Serialize;
use smithay::utils::Point;

use crate::{marker, server::GenesisState};

/// One workspace: the window ids (registry ids) in it, in mapping
/// order, and whether persistent tiling mode is on for it (the
/// tiling gap fill — each workspace tiles or floats independently,
/// like a Space remembering its layout; the flag lives here so it
/// moves with the workspace when empty-workspace pruning shifts
/// indices).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Workspace {
    pub windows: Vec<u64>,
    pub tiling: bool,
}

/// The workspace model. `current` is always a valid index into
/// `workspaces`, and `workspaces` is never empty.
#[derive(Debug, Clone)]
pub struct WorkspaceState {
    pub workspaces: Vec<Workspace>,
    pub current: usize,
}

impl Default for WorkspaceState {
    fn default() -> Self {
        Self {
            workspaces: vec![Workspace::default()],
            current: 0,
        }
    }
}

impl WorkspaceState {
    pub fn new() -> Self {
        Self::default()
    }

    /// The workspace a window is in, if any.
    pub fn window_workspace(&self, id: u64) -> Option<usize> {
        self.workspaces
            .iter()
            .position(|workspace| workspace.windows.contains(&id))
    }

    /// The windows in the current workspace, in mapping order.
    pub fn current_windows(&self) -> &[u64] {
        &self.workspaces[self.current].windows
    }

    /// Whether persistent tiling mode is on for the workspace at
    /// `index` (false when it does not exist).
    pub fn tiling_at(&self, index: usize) -> bool {
        self.workspaces
            .get(index)
            .map(|w| w.tiling)
            .unwrap_or(false)
    }

    /// Whether persistent tiling mode is on for the current
    /// workspace.
    pub fn current_tiling(&self) -> bool {
        self.tiling_at(self.current)
    }

    /// Set persistent tiling mode on the workspace at `index`,
    /// creating workspaces up to it when needed (the dynamic
    /// model: naming an index creates it, like `switch_to`).
    /// Returns the previous value.
    pub fn set_tiling(&mut self, index: usize, tiling: bool) -> bool {
        self.ensure_workspace(index);
        let previous = self.workspaces[index].tiling;
        self.workspaces[index].tiling = tiling;
        previous
    }

    /// Add a window to the current workspace. A no-op when the window
    /// is already in a workspace (a window lives in exactly one).
    pub fn add_window(&mut self, id: u64) {
        if self.window_workspace(id).is_some() {
            return;
        }
        self.workspaces[self.current].windows.push(id);
    }

    /// Remove a window from whichever workspace holds it. True when
    /// the window was in a workspace at all.
    pub fn remove_window(&mut self, id: u64) -> bool {
        let Some(index) = self.window_workspace(id) else {
            return false;
        };
        self.workspaces[index]
            .windows
            .retain(|window| *window != id);
        true
    }

    /// Ensure the workspace at `index` exists, creating empty
    /// workspaces up to it when it does not. The created workspaces
    /// are empty — creation never moves a window.
    fn ensure_workspace(&mut self, index: usize) {
        while self.workspaces.len() <= index {
            self.workspaces.push(Workspace::default());
        }
    }

    /// Drop every empty workspace except index 0 and `keep`, and
    /// return the new index of the workspace that was at `track`
    /// before the prune (indices below a pruned workspace shift down
    /// by one each). Pure, so the switch path can settle the model
    /// before touching the scene.
    fn prune_empty_except(&mut self, keep: usize, track: usize) -> usize {
        let mut tracked = track;
        let mut index = 0;
        self.workspaces.retain(|workspace| {
            let drop = index != 0 && index != keep && workspace.windows.is_empty();
            if drop && index < tracked {
                tracked -= 1;
            }
            index += 1;
            !drop
        });
        tracked
    }

    /// Switch to the workspace at `index`, creating workspaces up to
    /// it when it does not exist, and prune empty non-first
    /// workspaces (other than the target) on the way out. Returns the
    /// settled current index (it can differ from `index` when a
    /// prune below the target shifts it down).
    ///
    /// The prune runs FIRST, over the workspaces that exist now:
    /// the workspaces this switch creates (up to the target) are
    /// never pruned by it — creating them and then pruning would
    /// drop the intermediates and land one short of the target.
    pub fn switch_to(&mut self, index: usize) -> usize {
        let settled = self.prune_empty_except(index, index);
        self.ensure_workspace(settled);
        self.current = settled;
        self.current
    }

    /// Move a window to the workspace at `index`, creating workspaces
    /// up to it when needed. False when the window is in no workspace
    /// (the caller reports "unknown window"); a move to the window's
    /// own workspace is an ok no-op. Moving never prunes — the source
    /// workspace may go empty, and it collapses on the next switch.
    pub fn move_window(&mut self, id: u64, index: usize) -> bool {
        if self.window_workspace(id).is_none() {
            return false;
        }
        self.ensure_workspace(index);
        if self.window_workspace(id) == Some(index) {
            return true;
        }
        self.remove_window(id);
        self.workspaces[index].windows.push(id);
        true
    }
}

/// A workspace list, as the bridge `workspace-list` op reports it
/// (and as every workspace-op reply carries it, so the caller sees
/// the resulting state without a second roundtrip).
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceList {
    pub workspaces: Vec<WorkspaceInfo>,
    pub current: usize,
}

/// One workspace in a [`WorkspaceList`]: its index and its window
/// ids, in mapping order.
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceInfo {
    pub index: usize,
    pub windows: Vec<u64>,
    /// Whether persistent tiling mode is on for this workspace.
    pub tiling: bool,
}

impl GenesisState {
    /// The workspace list, as the bridge reports it.
    pub fn workspace_list(&self) -> WorkspaceList {
        WorkspaceList {
            workspaces: self
                .workspaces
                .workspaces
                .iter()
                .enumerate()
                .map(|(index, workspace)| WorkspaceInfo {
                    index,
                    windows: workspace.windows.clone(),
                    tiling: workspace.tiling,
                })
                .collect(),
            current: self.workspaces.current,
        }
    }

    /// The workspace a window is in, if any. Adopted Chromium windows
    /// follow their Browser window's workspace (they are not in the
    /// `Space` themselves — see `apply_workspace_visibility`).
    pub fn workspace_of(&self, id: u64) -> Option<usize> {
        if let Some(adoption) =
            self.adoption_for_chromium_window(&self.registry.get(id)?.window.clone())
        {
            return self
                .workspaces
                .window_workspace(adoption.browser_surface_id);
        }
        self.workspaces.window_workspace(id)
    }

    /// Map the current workspace's windows into the `Space` and unmap
    /// every other workspace's. A minimized window is never remapped
    /// (the manager's minimized flag is respected, never overridden —
    /// a minimized window stays hidden until it is restored). The
    /// caller sets `needs_redraw` / focus; this only moves elements.
    pub(crate) fn apply_workspace_visibility(&mut self) {
        let current = self.workspaces.current;
        let ids: Vec<u64> = self
            .registry
            .records()
            .iter()
            .map(|record| record.id)
            .collect();
        for id in ids {
            let Some(record) = self.registry.get(id) else {
                continue;
            };
            let window = record.window.clone();
            if self.workspace_of(id) == Some(current) {
                if self.manager_is_minimized(id) {
                    continue;
                }
                if self.space.element_location(&window).is_none() {
                    // The workspace location is where the window was
                    // when it left the scene (saved by the unmap
                    // below — the same "where it will reappear" rule
                    // as minimize/restore). Without it a remapped
                    // window falls back to (0, 0) and every window
                    // stacks there. The minimize/maximize saves are
                    // the fallback for a window that left the scene
                    // some other way.
                    let location = self
                        .manager_take_workspace_location(id)
                        .or_else(|| self.manager_saved_location(id))
                        .unwrap_or(Point::from((0, 0)));
                    // C9: the remap wins over any in-flight
                    // animation (a workspace switch is a scene
                    // change, not a transition).
                    self.cancel_animation(id);
                    self.space.map_element(window, location, false);
                }
            } else if let Some(location) = self.space.element_location(&window) {
                // Save where the window was before unmapping it, so
                // the remap above restores it exactly.
                self.manager_save_workspace_location(id, location);
                self.space.unmap_elem(&window);
            }
        }
    }

    /// Switch to the workspace at `index` (creating workspaces up to
    /// it), apply the visibility, and move keyboard focus to the
    /// topmost window of the new workspace (or clear it when the
    /// workspace is empty). Emits the `workspace-changed` event and
    /// the `WORKSPACE SWITCH` marker.
    pub fn workspace_switch(&mut self, index: usize) -> WorkspaceList {
        let settled = self.workspaces.switch_to(index);
        self.apply_workspace_visibility();
        // Do NOT clear `keyboard_focus_id` first: `set_keyboard_focus`
        // no-ops when the target already holds focus, and pre-clearing
        // makes that check fire for the empty-workspace target
        // (`None` == `None`), so the seat focus would stay on the
        // just-unmapped window and it would keep receiving keys while
        // hidden.
        let topmost = self
            .space
            .elements()
            .rev()
            .find(|window| {
                self.registry
                    .records()
                    .iter()
                    .find(|record| record.window == **window)
                    .map(|record| self.workspaces.window_workspace(record.id) == Some(settled))
                    .unwrap_or(false)
            })
            .cloned();
        self.set_keyboard_focus(topmost.as_ref());
        // Persistent tiling: arriving on a tiling workspace
        // re-tiles it (windows moved in while it was hidden, or
        // the work area changed since it was last visible, take
        // their cells now — eased, from where they remapped).
        self.retile_current_workspace();
        self.needs_redraw = true;
        marker!(
            "WORKSPACE SWITCH current={settled} count={}",
            self.workspaces.workspaces.len()
        );
        self.queue_workspace_changed_event(settled);
        self.workspace_list()
    }

    /// Move a window to the workspace at `index` (creating workspaces
    /// up to it). "unknown window" when the window is in no
    /// workspace. A move out of the current workspace unmaps the
    /// window; a move into it maps it (at its saved location). The
    /// focus is untouched when the focused window stays visible; when
    /// the focused window leaves the scene, focus moves to the
    /// topmost remaining window of the current workspace.
    pub fn workspace_move_window(
        &mut self,
        id: u64,
        index: usize,
    ) -> Result<WorkspaceList, &'static str> {
        if !self.workspaces.move_window(id, index) {
            return Err("unknown window");
        }
        let current = self.workspaces.current;
        let focus_lost = self.keyboard_focus_id == Some(id) && index != current;
        self.apply_workspace_visibility();
        if focus_lost {
            // No pre-clear of `keyboard_focus_id` here either (see
            // `workspace_switch`): the topmost may be `None` when
            // nothing remains on the current workspace, and
            // pre-clearing would no-op the seat-focus clear, leaving
            // the moved-away window holding focus while hidden.
            let topmost = self
                .space
                .elements()
                .rev()
                .find(|window| {
                    self.registry
                        .records()
                        .iter()
                        .find(|record| record.window == **window)
                        .map(|record| self.workspaces.window_workspace(record.id) == Some(current))
                        .unwrap_or(false)
                })
                .cloned();
            self.set_keyboard_focus(topmost.as_ref());
        }
        // Persistent tiling: the source workspace closes the gap
        // and, when the target is the visible one, the moved
        // window takes a cell. (A hidden tiling target re-tiles
        // on switch — see `workspace_switch`.)
        self.retile_current_workspace();
        self.needs_redraw = true;
        marker!("WORKSPACE MOVE id={id} to={index}");
        Ok(self.workspace_list())
    }

    /// Prune dead windows from the MRU list and the workspaces, and
    /// close the switcher/overview when they have nothing left to
    /// show. Called from `reconcile_surfaces` (see `server.rs`).
    pub fn reconcile_workspaces(&mut self) {
        self.mru.retain(|id| self.registry.get(*id).is_some());
        for workspace in self.workspaces.workspaces.iter_mut() {
            workspace
                .windows
                .retain(|id| self.registry.get(*id).is_some());
        }
        let current = self.workspaces.current;
        self.workspaces.current = self.workspaces.prune_empty_except(current, current);
        // The mode is read first so the item rebuild below does not
        // borrow `self` while `self.switcher` is borrowed mutably.
        if let Some(mode) = self.switcher.as_ref().map(|switcher| switcher.mode) {
            let items = crate::switcher::switcher_items(self, mode);
            if items.is_empty() {
                self.switcher = None;
                marker!("SWITCHER CLOSE no windows left");
            } else if let Some(switcher) = &mut self.switcher {
                switcher.items = items;
                if switcher.selected >= switcher.items.len() {
                    switcher.selected = switcher.items.len() - 1;
                }
            }
        }
        if self.overview.is_some() {
            let geo = self.primary_output_geo();
            if crate::overview::overview_items(self, geo).is_empty() {
                self.overview = None;
                marker!("OVERVIEW CLOSE no windows left");
            }
        }
        self.needs_redraw = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state_with(windows: &[&[u64]]) -> WorkspaceState {
        let mut state = WorkspaceState::new();
        for (index, ids) in windows.iter().enumerate() {
            state.ensure_workspace(index);
            state.workspaces[index].windows = ids.to_vec();
        }
        state
    }

    #[test]
    fn new_state_is_one_empty_workspace() {
        let state = WorkspaceState::new();
        assert_eq!(state.workspaces.len(), 1);
        assert_eq!(state.current, 0);
        assert!(state.current_windows().is_empty());
    }

    #[test]
    fn add_window_goes_to_the_current_workspace() {
        let mut state = WorkspaceState::new();
        state.add_window(3);
        state.add_window(5);
        assert_eq!(state.current_windows(), &[3, 5]);
        assert_eq!(state.window_workspace(3), Some(0));
        assert_eq!(state.window_workspace(9), None);
    }

    #[test]
    fn add_window_twice_is_a_no_op() {
        let mut state = WorkspaceState::new();
        state.add_window(3);
        state.add_window(3);
        assert_eq!(state.current_windows(), &[3]);
    }

    #[test]
    fn remove_window_leaves_the_rest() {
        let mut state = state_with(&[&[1, 2, 3]]);
        assert!(state.remove_window(2));
        assert_eq!(state.current_windows(), &[1, 3]);
        assert!(!state.remove_window(2));
        assert!(!state.remove_window(99));
    }

    #[test]
    fn switch_to_creates_workspaces_up_to_the_index() {
        let mut state = state_with(&[&[1, 2]]);
        let settled = state.switch_to(2);
        assert_eq!(settled, 2);
        assert_eq!(state.workspaces.len(), 3);
        assert_eq!(state.current, 2);
        assert!(state.current_windows().is_empty());
    }

    #[test]
    fn switch_away_prunes_an_empty_non_first_workspace() {
        let mut state = state_with(&[&[1], &[]]);
        state.current = 1;
        let settled = state.switch_to(0);
        assert_eq!(settled, 0);
        assert_eq!(state.workspaces.len(), 1);
        assert_eq!(state.current, 0);
    }

    #[test]
    fn switch_away_keeps_an_empty_first_workspace() {
        let mut state = state_with(&[&[], &[1]]);
        state.current = 1;
        let settled = state.switch_to(0);
        assert_eq!(settled, 0);
        assert_eq!(state.workspaces.len(), 2);
    }

    #[test]
    fn switch_prunes_below_the_target_and_shifts_the_index() {
        // Workspaces: 0=[1], 1=[] (current), 2=[2], 3=[] — switching
        // to 3 prunes 1 (empty, below the target), so the target
        // shifts from 3 to 2. The [2] workspace shifts down to
        // index 1 with it; the target (empty) lands at index 2.
        let mut state = state_with(&[&[1], &[], &[2], &[]]);
        state.current = 1;
        let settled = state.switch_to(3);
        assert_eq!(settled, 2);
        assert_eq!(state.workspaces.len(), 3);
        assert_eq!(state.current, 2);
        assert_eq!(state.workspaces[1].windows, &[2]);
        assert!(state.workspaces[2].windows.is_empty());
    }

    #[test]
    fn move_window_creates_the_target_and_keeps_the_source() {
        let mut state = state_with(&[&[1, 2, 3]]);
        assert!(state.move_window(2, 1));
        assert_eq!(state.workspaces[0].windows, &[1, 3]);
        assert_eq!(state.workspaces[1].windows, &[2]);
        assert_eq!(state.window_workspace(2), Some(1));
    }

    #[test]
    fn move_window_to_its_own_workspace_is_a_no_op() {
        let mut state = state_with(&[&[1, 2]]);
        assert!(state.move_window(1, 0));
        assert_eq!(state.workspaces[0].windows, &[1, 2]);
    }

    #[test]
    fn tiling_defaults_off_and_sets_per_workspace() {
        let mut state = state_with(&[&[1], &[2]]);
        assert!(!state.tiling_at(0));
        assert!(!state.current_tiling());
        assert!(!state.set_tiling(1, true));
        assert!(state.tiling_at(1));
        assert!(!state.tiling_at(0));
        // Setting again reports the previous value.
        assert!(state.set_tiling(1, true));
        assert!(state.set_tiling(1, false));
        assert!(!state.tiling_at(1));
        // Naming a workspace past the end creates it (floating
        // intermediates, tiling target).
        assert!(!state.set_tiling(3, true));
        assert_eq!(state.workspaces.len(), 4);
        assert!(!state.tiling_at(2));
        assert!(state.tiling_at(3));
        assert!(!state.tiling_at(99));
    }

    #[test]
    fn tiling_flag_moves_with_its_workspace_across_a_prune() {
        // 0=[1] tiling, 1=[] (current), 2=[2] tiling — switching
        // to 2 prunes 1, so the [2] workspace shifts to index 1
        // and its tiling flag shifts with it.
        let mut state = state_with(&[&[1], &[], &[2]]);
        state.set_tiling(0, true);
        state.set_tiling(2, true);
        state.current = 1;
        let settled = state.switch_to(2);
        assert_eq!(settled, 1);
        assert!(state.tiling_at(0));
        assert!(state.tiling_at(1));
        assert!(state.current_tiling());
    }

    #[test]
    fn move_unknown_window_is_false() {
        let mut state = state_with(&[&[1]]);
        assert!(!state.move_window(99, 1));
        assert_eq!(state.workspaces.len(), 1);
    }

    #[test]
    fn move_window_does_not_prune_the_emptied_source() {
        // The source goes empty but stays until the next switch —
        // a move is not a switch, so the prune does not run here.
        let mut state = state_with(&[&[1], &[2]]);
        assert!(state.move_window(1, 1));
        assert_eq!(state.workspaces.len(), 2);
        assert!(state.workspaces[0].windows.is_empty());
    }
}
