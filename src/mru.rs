//! Recently-used window tracking and the recent-windows switcher (niri's `recent-windows`).
//!
//! A port of niri's `ui/mru.rs` data model without its rendering: [`FocusHistory`] records when
//! each window last held focus, and [`Switcher`] is the open Alt-Tab list with its selection,
//! scope and app-id filter. Neither touches macOS, so both are unit-tested here; the overlay that
//! draws the switcher lives in `platform::switcher`.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use niri_config::{MruDirection, MruFilter, MruScope};

/// When each window last held focus, for recently-used ordering.
///
/// Like niri, a window that already has a timestamp only gets a new one once focus has stayed on
/// it for the debounce period, so flicking through windows with focus binds doesn't reorder the
/// list. A window focused for the first time is stamped at once.
#[derive(Debug, Default)]
pub struct FocusHistory {
    stamps: HashMap<u64, Instant>,
    pending: Option<PendingStamp>,
    last_focused: Option<u64>,
}

#[derive(Debug, Clone, Copy)]
struct PendingStamp {
    id: u64,
    /// When the window was focused; this becomes its timestamp.
    stamp: Instant,
    /// When the stamp is applied if focus hasn't moved on.
    due: Instant,
}

impl FocusHistory {
    /// Records the currently focused window. Call after anything that may have moved focus.
    pub fn focus_changed(&mut self, focused: Option<u64>, now: Instant, debounce: Duration) {
        if focused == self.last_focused {
            return;
        }
        self.last_focused = focused;
        let Some(id) = focused else {
            return;
        };

        if debounce.is_zero() || !self.stamps.contains_key(&id) {
            self.stamps.insert(id, now);
        } else {
            // Replacing an earlier pending stamp drops it: focus didn't stay there long enough.
            self.pending = Some(PendingStamp {
                id,
                stamp: now,
                due: now + debounce,
            });
        }
    }

    /// Applies a pending stamp whose debounce period has passed.
    pub fn tick(&mut self, now: Instant) {
        if self.pending.is_some_and(|p| now >= p.due) {
            self.commit_pending();
        }
    }

    /// Applies a pending stamp now, as niri does before reading the history.
    pub fn commit_pending(&mut self) {
        if let Some(p) = self.pending.take() {
            self.stamps.insert(p.id, p.stamp);
        }
    }

    pub fn stamp(&self, id: u64) -> Option<Instant> {
        self.stamps.get(&id).copied()
    }

    /// Gives windows saved before a restart back their recent-use order (MAKI-62): `ids`, most
    /// recent first, get stamps just older than any window stamped since, so they line up
    /// behind it in the same order. Windows that already have a stamp keep it.
    pub fn restore_order(&mut self, ids: &[u64], now: Instant) {
        let base = self.stamps.values().copied().min().unwrap_or(now).min(now);
        let mut step = 0u64;
        for &id in ids {
            if self.stamps.contains_key(&id) {
                continue;
            }
            step += 1;
            if let Some(stamp) = base.checked_sub(Duration::from_millis(step)) {
                self.stamps.insert(id, stamp);
            }
        }
    }

    pub fn forget(&mut self, id: u64) {
        self.stamps.remove(&id);
        if self.pending.is_some_and(|p| p.id == id) {
            self.pending = None;
        }
        if self.last_focused == Some(id) {
            self.last_focused = None;
        }
    }
}

/// Why a window is out of the layout yet still offered by the switcher (MAKI-57). Picking it
/// brings it back: unminimized, its app unhidden, or its full-screen Space shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AwayReason {
    Minimized,
    /// Its app is hidden (Cmd+H).
    Hidden,
    /// It's in native macOS full screen, on a Space of its own.
    Fullscreen,
}

impl AwayReason {
    /// How the switcher labels it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Minimized => "minimized",
            Self::Hidden => "hidden",
            Self::Fullscreen => "full screen",
        }
    }
}

/// A window as the switcher sees it.
#[derive(Debug, Clone, PartialEq)]
pub struct SwitcherEntry {
    pub id: u64,
    pub app_id: Option<String>,
    pub title: String,
    pub on_current_output: bool,
    pub on_current_workspace: bool,
    /// Set for a window outside the layout (minimized, hidden, full screen).
    pub away: Option<AwayReason>,
}

/// Scopes in the order `MruCycleScope` steps through them, as in niri.
const SCOPE_CYCLE: [MruScope; 3] = [MruScope::All, MruScope::Workspace, MruScope::Output];

/// The open recent-windows switcher.
#[derive(Debug)]
pub struct Switcher {
    /// Every window, most recently used first; scope and filter only hide entries.
    entries: Vec<SwitcherEntry>,
    current: Option<u64>,
    scope: MruScope,
    app_id_filter: Option<String>,
    /// Output the switcher opened on.
    pub output: String,
    /// The switcher is drawn only from this time on, so a quick Alt+Tab switches without
    /// flashing the overlay.
    pub show_at: Instant,
}

impl Switcher {
    /// `entries` must already be in most-recently-used order. The first entry starts selected.
    pub fn new(entries: Vec<SwitcherEntry>, output: String, show_at: Instant) -> Self {
        let current = entries.first().map(|e| e.id);
        Self {
            entries,
            current,
            scope: MruScope::All,
            app_id_filter: None,
            output,
            show_at,
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The entries as `(id, app id, on current output, on current workspace)`, for logs.
    pub fn entries_debug(&self) -> Vec<(u64, Option<&str>, bool, bool)> {
        self.entries
            .iter()
            .map(|e| {
                (
                    e.id,
                    e.app_id.as_deref(),
                    e.on_current_output,
                    e.on_current_workspace,
                )
            })
            .collect()
    }

    pub fn current(&self) -> Option<u64> {
        self.current
    }

    pub fn scope(&self) -> MruScope {
        self.scope
    }

    pub fn app_id_filter(&self) -> Option<&str> {
        self.app_id_filter.as_deref()
    }

    /// The entries the current scope and filter let through, in display order.
    pub fn visible(&self) -> impl DoubleEndedIterator<Item = &SwitcherEntry> + Clone {
        let scope = self.scope;
        let filter = self.app_id_filter.as_deref();
        self.entries
            .iter()
            .filter(move |e| matches(scope, filter, e))
    }

    fn visible_with_idx(&self) -> impl Iterator<Item = (usize, &SwitcherEntry)> {
        let scope = self.scope;
        let filter = self.app_id_filter.as_deref();
        self.entries
            .iter()
            .enumerate()
            .filter(move |(_, e)| matches(scope, filter, e))
    }

    fn first_id(&self) -> Option<u64> {
        self.visible().next().map(|e| e.id)
    }

    pub fn advance(&mut self, direction: MruDirection, filter: Option<MruFilter>) {
        if let Some(filter) = filter {
            self.set_filter(filter);
        }
        match direction {
            MruDirection::Forward => self.forward(),
            MruDirection::Backward => self.backward(),
        }
    }

    fn forward(&mut self) {
        let Some(id) = self.current else { return };
        let next = self.visible().skip_while(|e| e.id != id).nth(1);
        // Past the end, wrap around to the first entry.
        let next = next.or_else(|| self.visible().next()).map(|e| e.id);
        self.current = next;
    }

    fn backward(&mut self) {
        let Some(id) = self.current else { return };
        let next = self.visible().rev().skip_while(|e| e.id != id).nth(1);
        let next = next.or_else(|| self.visible().next_back()).map(|e| e.id);
        self.current = next;
    }

    pub fn first(&mut self) {
        self.current = self.first_id();
    }

    pub fn last(&mut self) {
        let last = self.visible().next_back().map(|e| e.id);
        self.current = last;
    }

    /// Selects a visible entry directly (e.g. from mouse hover). Returns true if selection changed.
    pub fn select(&mut self, id: u64) -> bool {
        if self.current == Some(id) {
            return false;
        }
        if self.visible().any(|e| e.id == id) {
            self.current = Some(id);
            true
        } else {
            false
        }
    }

    pub fn set_scope(&mut self, scope: MruScope) {
        if self.scope == scope {
            return;
        }
        let current_idx = self.current_idx();
        self.scope = scope;
        self.reselect(current_idx);
    }

    pub fn cycle_scope(&mut self) {
        let pos = SCOPE_CYCLE
            .iter()
            .position(|s| *s == self.scope)
            .unwrap_or(0);
        self.set_scope(SCOPE_CYCLE[(pos + 1) % SCOPE_CYCLE.len()]);
    }

    pub fn set_filter(&mut self, filter: MruFilter) {
        if self.app_id_filter.is_some() == (filter == MruFilter::AppId) {
            return;
        }
        let current_idx = self.current_idx();
        match filter {
            MruFilter::All => self.app_id_filter = None,
            MruFilter::AppId => {
                // Filter by the selected window's app; without a selection or app id there is
                // nothing to filter by.
                let app_id = self
                    .current
                    .and_then(|id| self.entries.iter().find(|e| e.id == id))
                    .and_then(|e| e.app_id.clone());
                let Some(app_id) = app_id else { return };
                self.app_id_filter = Some(app_id);
            }
        }
        self.reselect(current_idx);
    }

    /// Removes a window that went away while the switcher was open.
    pub fn remove(&mut self, id: u64) {
        let Some(idx) = self.entries.iter().position(|e| e.id == id) else {
            return;
        };
        if self.current == Some(id) {
            self.forward();
            if self.current == Some(id) {
                // It was the only visible entry.
                self.current = None;
            }
        }
        self.entries.remove(idx);
    }

    fn current_idx(&self) -> Option<usize> {
        let id = self.current?;
        self.entries.iter().position(|e| e.id == id)
    }

    /// After the visible set changed, keeps the selection on the same entry, or the nearest
    /// visible one before it, or failing that the first visible one, as niri does.
    fn reselect(&mut self, previous_idx: Option<usize>) {
        let mut id = self.first_id();
        if let Some(previous_idx) = previous_idx {
            for (idx, entry) in self.visible_with_idx() {
                if idx > previous_idx {
                    break;
                }
                id = Some(entry.id);
            }
        }
        self.current = id;
    }
}

fn matches(scope: MruScope, app_id_filter: Option<&str>, entry: &SwitcherEntry) -> bool {
    let in_scope = match scope {
        MruScope::All => true,
        MruScope::Output => entry.on_current_output,
        MruScope::Workspace => entry.on_current_workspace,
    };
    in_scope && app_id_filter.is_none_or(|app_id| entry.app_id.as_deref() == Some(app_id))
}

/// Sorts entries most recently used first. Windows never focused go last, in layout order.
pub fn sort_by_recency(entries: &mut [SwitcherEntry], history: &FocusHistory) {
    entries.sort_by_key(|e| std::cmp::Reverse(history.stamp(e.id)));
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEBOUNCE: Duration = Duration::from_millis(750);

    fn entry(id: u64, app: &str, output: bool, workspace: bool) -> SwitcherEntry {
        SwitcherEntry {
            id,
            app_id: Some(app.to_string()),
            title: format!("window {id}"),
            on_current_output: output,
            on_current_workspace: workspace,
            away: None,
        }
    }

    fn switcher(entries: Vec<SwitcherEntry>) -> Switcher {
        Switcher::new(entries, "main".into(), Instant::now())
    }

    fn visible_ids(s: &Switcher) -> Vec<u64> {
        s.visible().map(|e| e.id).collect()
    }

    #[test]
    fn restored_order_lines_up_behind_newer_stamps() {
        let t0 = Instant::now() + Duration::from_secs(10);
        let mut h = FocusHistory::default();
        h.focus_changed(Some(9), t0, DEBOUNCE);
        h.restore_order(&[3, 9, 1, 2], t0 + Duration::from_secs(1));
        let mut entries: Vec<SwitcherEntry> = [1, 2, 3, 9, 7]
            .map(|id| entry(id, "app", true, true))
            .into();
        sort_by_recency(&mut entries, &h);
        let order: Vec<u64> = entries.iter().map(|e| e.id).collect();
        // 9 keeps its newer stamp; 7 was never focused.
        assert_eq!(order, [9, 3, 1, 2, 7]);
    }

    #[test]
    fn first_focus_is_stamped_immediately() {
        let t0 = Instant::now();
        let mut h = FocusHistory::default();
        h.focus_changed(Some(1), t0, DEBOUNCE);
        assert_eq!(h.stamp(1), Some(t0));
    }

    #[test]
    fn refocus_waits_for_debounce() {
        let t0 = Instant::now();
        let mut h = FocusHistory::default();
        h.focus_changed(Some(1), t0, DEBOUNCE);
        h.focus_changed(Some(2), t0, DEBOUNCE);

        let t1 = t0 + Duration::from_secs(1);
        h.focus_changed(Some(1), t1, DEBOUNCE);
        h.tick(t1 + Duration::from_millis(100));
        assert_eq!(h.stamp(1), Some(t0), "not yet applied");

        h.tick(t1 + DEBOUNCE);
        assert_eq!(h.stamp(1), Some(t1));
    }

    #[test]
    fn passing_through_a_window_does_not_stamp_it() {
        let t0 = Instant::now();
        let mut h = FocusHistory::default();
        for id in [1, 2, 3] {
            h.focus_changed(Some(id), t0, DEBOUNCE);
        }
        let t1 = t0 + Duration::from_secs(5);
        h.focus_changed(Some(2), t1, DEBOUNCE);
        h.focus_changed(Some(3), t1 + Duration::from_millis(50), DEBOUNCE);
        h.tick(t1 + Duration::from_secs(5));
        assert_eq!(
            h.stamp(2),
            Some(t0),
            "2 lost focus before the debounce ended"
        );
        assert_eq!(h.stamp(3), Some(t1 + Duration::from_millis(50)));
    }

    #[test]
    fn commit_pending_applies_immediately() {
        let t0 = Instant::now();
        let mut h = FocusHistory::default();
        h.focus_changed(Some(1), t0, DEBOUNCE);
        h.focus_changed(Some(2), t0, DEBOUNCE);
        let t1 = t0 + Duration::from_secs(1);
        h.focus_changed(Some(1), t1, DEBOUNCE);
        h.commit_pending();
        assert_eq!(h.stamp(1), Some(t1));
    }

    #[test]
    fn sorts_most_recent_first_and_unfocused_last() {
        let t0 = Instant::now();
        let mut h = FocusHistory::default();
        h.focus_changed(Some(2), t0, Duration::ZERO);
        h.focus_changed(Some(3), t0 + Duration::from_secs(1), Duration::ZERO);
        let mut entries = vec![
            entry(1, "a", true, true),
            entry(2, "a", true, true),
            entry(3, "a", true, true),
        ];
        sort_by_recency(&mut entries, &h);
        assert_eq!(entries.iter().map(|e| e.id).collect::<Vec<_>>(), [3, 2, 1]);
    }

    #[test]
    fn advance_wraps_both_ways() {
        let mut s = switcher(vec![
            entry(1, "a", true, true),
            entry(2, "a", true, true),
            entry(3, "a", true, true),
        ]);
        assert_eq!(s.current(), Some(1));
        s.advance(MruDirection::Forward, None);
        s.advance(MruDirection::Forward, None);
        assert_eq!(s.current(), Some(3));
        s.advance(MruDirection::Forward, None);
        assert_eq!(s.current(), Some(1));
        s.advance(MruDirection::Backward, None);
        assert_eq!(s.current(), Some(3));
    }

    #[test]
    fn scope_hides_entries_and_keeps_nearest_selection() {
        let mut s = switcher(vec![
            entry(1, "a", true, true),
            entry(2, "a", false, false),
            entry(3, "a", true, false),
            entry(4, "a", true, true),
        ]);
        s.advance(MruDirection::Forward, None);
        s.advance(MruDirection::Forward, None);
        assert_eq!(s.current(), Some(3));

        s.set_scope(MruScope::Workspace);
        assert_eq!(visible_ids(&s), [1, 4]);
        assert_eq!(s.current(), Some(1), "nearest visible entry before 3");

        s.set_scope(MruScope::Output);
        assert_eq!(visible_ids(&s), [1, 3, 4]);
        assert_eq!(s.current(), Some(1));
    }

    #[test]
    fn cycle_scope_order_matches_niri() {
        let mut s = switcher(vec![entry(1, "a", true, true)]);
        s.cycle_scope();
        assert_eq!(s.scope(), MruScope::Workspace);
        s.cycle_scope();
        assert_eq!(s.scope(), MruScope::Output);
        s.cycle_scope();
        assert_eq!(s.scope(), MruScope::All);
    }

    #[test]
    fn app_id_filter_uses_selected_window() {
        let mut s = switcher(vec![
            entry(1, "term", true, true),
            entry(2, "browser", true, true),
            entry(3, "term", true, true),
        ]);
        s.advance(MruDirection::Forward, Some(MruFilter::AppId));
        assert_eq!(s.app_id_filter(), Some("term"));
        assert_eq!(visible_ids(&s), [1, 3]);
        assert_eq!(s.current(), Some(3));

        s.set_filter(MruFilter::All);
        assert_eq!(visible_ids(&s), [1, 2, 3]);
        assert_eq!(s.current(), Some(3));
    }

    #[test]
    fn removing_selected_entry_moves_selection_forward() {
        let mut s = switcher(vec![entry(1, "a", true, true), entry(2, "a", true, true)]);
        s.remove(1);
        assert_eq!(s.current(), Some(2));
        s.remove(2);
        assert_eq!(s.current(), None);
        assert!(s.is_empty());
    }

    #[test]
    fn select_only_picks_visible_entries() {
        let mut s = switcher(vec![
            entry(1, "a", true, true),
            entry(2, "b", true, false),
            entry(3, "a", true, true),
        ]);
        s.set_scope(MruScope::Workspace);
        assert!(!s.select(1), "already selected");
        assert!(!s.select(2), "filtered out by workspace scope");
        assert!(s.select(3));
        assert_eq!(s.current(), Some(3));
    }
}
