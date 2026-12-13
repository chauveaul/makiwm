//! Saving the layout and restoring it when makiwm restarts.
//!
//! makiwm keeps the layout in memory only, so every restart (an upgrade, a crash, quitting and
//! relaunching) used to rebuild it from scratch: windows in whatever order macOS listed them, at
//! default widths. The daemon now saves a [`LayoutSnapshot`] whenever the layout changes, and on
//! startup [`Wm::restore`] moves the freshly adopted windows back to their saved workspaces,
//! columns and widths using the same layout actions a user would.
//!
//! The file keeps one snapshot per display topology (the set of connected displays), so
//! undocking a laptop doesn't overwrite the docked layout: when the displays change, the daemon
//! saves the outgoing topology's layout and restores the incoming one's.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use makiwm_layout::{ColumnWidth, LayoutElement, WorkspaceId};
use niri_config::binds::Action;
use niri_config::{Config, WorkspaceReference};
use niri_ipc::{ColumnDisplay, SizeChange};
use serde::{Deserialize, Serialize};

use crate::wm::{WindowInfo, Wm};

/// Bump when the snapshot format changes incompatibly; older snapshots are then ignored.
const FORMAT_VERSION: u32 = 1;

/// Version of the file holding one snapshot per topology. Version 1 files held a bare
/// snapshot, which still loads.
const STORE_VERSION: u32 = 2;

/// At most this many topologies are remembered; the least recently saved go first.
const MAX_TOPOLOGIES: usize = 8;

/// At startup, snapshots older than this are ignored: by then the windows have usually moved
/// on.
pub const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

/// When displays are plugged back in: a docked layout from a few days ago is still the one
/// to come back to.
pub const TOPOLOGY_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The `layout.json` file: the last snapshot of each display topology.
#[derive(Debug, Serialize, Deserialize)]
struct LayoutStore {
    version: u32,
    layouts: Vec<LayoutSnapshot>,
}

/// Identifies a set of connected displays, whatever their order: their sorted names.
pub fn topology_of<'a>(names: impl IntoIterator<Item = &'a str>) -> String {
    let mut names: Vec<&str> = names.into_iter().collect();
    names.sort_unstable();
    names.dedup();
    names.join(" + ")
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub version: u32,
    /// Seconds since the Unix epoch.
    pub saved_at: u64,
    pub outputs: Vec<OutputSnapshot>,
    pub focused: Option<WindowKey>,
    /// Windows by recent use, most recent first, so Option+Tab keeps its order across a
    /// restart (MAKI-62). Missing from files saved before it.
    #[serde(default)]
    pub recent: Vec<WindowKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OutputSnapshot {
    pub name: String,
    pub workspaces: Vec<WorkspaceSnapshot>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkspaceSnapshot {
    pub name: Option<String>,
    pub columns: Vec<ColumnSnapshot>,
    pub floating: Vec<WindowKey>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ColumnSnapshot {
    pub width: SavedWidth,
    pub full_width: bool,
    pub tabbed: bool,
    pub windows: Vec<WindowKey>,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub enum SavedWidth {
    /// Fraction of the working area width.
    Proportion(f64),
    /// Logical pixels.
    Fixed(f64),
}

/// Identifies a window across a makiwm restart. Window ids stay the same while the app keeps
/// running; when the app restarted too, app id and title are the next best thing.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct WindowKey {
    pub id: u64,
    pub app_id: String,
    pub title: String,
}

impl LayoutSnapshot {
    fn windows(&self) -> impl Iterator<Item = &WindowKey> {
        self.outputs
            .iter()
            .flat_map(|o| &o.workspaces)
            .flat_map(|ws| {
                ws.columns
                    .iter()
                    .flat_map(|c| &c.windows)
                    .chain(&ws.floating)
            })
    }

    pub fn is_empty(&self) -> bool {
        self.windows().next().is_none()
    }

    /// Same layout, ignoring when it was saved.
    pub fn same_layout(&self, other: &Self) -> bool {
        self.outputs == other.outputs && self.focused == other.focused
    }

    /// The display topology this layout was saved on.
    pub fn topology(&self) -> String {
        topology_of(self.outputs.iter().map(|o| o.name.as_str()))
    }
}

/// Where the snapshot lives: `~/Library/Application Support/makiwm/layout.json`.
pub fn default_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/makiwm/layout.json"))
}

/// Saves `snapshot` as its topology's layout, keeping the other topologies' layouts. Writes
/// atomically, so a crash mid-write can't leave a broken file behind.
pub fn save(path: &Path, snapshot: &LayoutSnapshot) -> std::io::Result<()> {
    let topology = snapshot.topology();
    let mut layouts = read_layouts(path);
    layouts.retain(|l| l.topology() != topology);
    layouts.push(snapshot.clone());
    layouts.sort_by_key(|l| std::cmp::Reverse(l.saved_at));
    layouts.truncate(MAX_TOPOLOGIES);
    let store = LayoutStore {
        version: STORE_VERSION,
        layouts,
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(&store)?)?;
    std::fs::rename(&tmp, path)
}

/// Reads the layout saved for `topology` if it's worth restoring: right format version, not
/// older than `max_age`, not empty.
pub fn load(path: &Path, topology: &str, max_age: Duration) -> Option<LayoutSnapshot> {
    let snapshot = read_layouts(path)
        .into_iter()
        .find(|l| l.topology() == topology)?;
    if snapshot.version != FORMAT_VERSION || snapshot.is_empty() {
        return None;
    }
    let age = unix_now().saturating_sub(snapshot.saved_at);
    if age > max_age.as_secs() {
        tracing::info!(
            "ignoring saved layout for {topology}: it is {} h old",
            age / 3600
        );
        return None;
    }
    Some(snapshot)
}

/// Every saved layout in the file; a version 1 file is one layout.
fn read_layouts(path: &Path) -> Vec<LayoutSnapshot> {
    let Ok(data) = std::fs::read(path) else {
        return Vec::new();
    };
    if let Ok(store) = serde_json::from_slice::<LayoutStore>(&data) {
        if store.version == STORE_VERSION {
            return store.layouts;
        }
    }
    match serde_json::from_slice::<LayoutSnapshot>(&data) {
        Ok(snapshot) => vec![snapshot],
        Err(err) => {
            tracing::warn!("ignoring saved layout {}: {err}", path.display());
            Vec::new()
        }
    }
}

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn key_for<W: LayoutElement<Id = u64> + WindowInfo>(win: &W) -> WindowKey {
    WindowKey {
        id: *win.id(),
        app_id: win.app_id().unwrap_or_default().to_owned(),
        title: win.title().to_owned(),
    }
}

impl<W: LayoutElement<Id = u64> + WindowInfo> Wm<W> {
    /// The current layout, per output and workspace in order.
    pub fn snapshot(&self) -> LayoutSnapshot {
        let mut outputs: Vec<OutputSnapshot> = Vec::new();
        for (mon, _, ws) in self.layout.workspaces() {
            let Some(mon) = mon else { continue };
            let name = mon.output_name().clone();
            let in_columns: HashSet<u64> = ws
                .scrolling()
                .columns()
                .flat_map(|c| c.tiles().map(|(t, _)| *t.window().id()))
                .collect();
            let columns = ws
                .scrolling()
                .columns()
                .map(|col| ColumnSnapshot {
                    width: match col.desired_width() {
                        ColumnWidth::Proportion(p) => SavedWidth::Proportion(p),
                        ColumnWidth::Fixed(px) => SavedWidth::Fixed(px),
                    },
                    full_width: col.is_full_width(),
                    tabbed: col.display_mode() == ColumnDisplay::Tabbed,
                    windows: col.tiles().map(|(t, _)| key_for(t.window())).collect(),
                })
                .collect();
            let floating = ws
                .windows()
                .filter(|w| !in_columns.contains(w.id()))
                .map(key_for)
                .collect();
            let workspace = WorkspaceSnapshot {
                name: ws.name().cloned(),
                columns,
                floating,
            };
            match outputs.iter_mut().find(|o| o.name == name) {
                Some(out) => out.workspaces.push(workspace),
                None => outputs.push(OutputSnapshot {
                    name,
                    workspaces: vec![workspace],
                }),
            }
        }
        let focused = self.layout.focus_window_id().and_then(|id| {
            self.layout
                .find_window_and_output(id)
                .map(|(win, _)| key_for(win))
        });
        let mut recent: Vec<(Instant, WindowKey)> = Vec::new();
        self.layout.with_windows(|win, _, _, _| {
            if let Some(stamp) = self.focus_history.stamp(*win.id()) {
                recent.push((stamp, key_for(win)));
            }
        });
        recent.sort_by_key(|(stamp, _)| std::cmp::Reverse(*stamp));
        LayoutSnapshot {
            version: FORMAT_VERSION,
            saved_at: unix_now(),
            outputs,
            focused,
            recent: recent.into_iter().map(|(_, key)| key).collect(),
        }
    }

    /// Pairs each saved window with a window now in the layout: by id first (the app kept
    /// running), then by app id and title, then by app id alone when that's unambiguous.
    fn match_snapshot(&self, snapshot: &LayoutSnapshot) -> HashMap<WindowKey, u64> {
        let mut current: Vec<WindowKey> = Vec::new();
        self.layout
            .with_windows(|win, _, _, _| current.push(key_for(win)));
        let saved: Vec<&WindowKey> = snapshot.windows().collect();

        let mut matched: HashMap<WindowKey, u64> = HashMap::new();
        let mut used: HashSet<u64> = HashSet::new();
        let mut try_match =
            |matched: &mut HashMap<WindowKey, u64>,
             same: &dyn Fn(&WindowKey, &WindowKey) -> bool| {
                for key in &saved {
                    if matched.contains_key(*key) {
                        continue;
                    }
                    let candidates: Vec<&WindowKey> = current
                        .iter()
                        .filter(|c| !used.contains(&c.id) && same(key, c))
                        .collect();
                    if let Some(c) = candidates.first() {
                        used.insert(c.id);
                        matched.insert((*key).clone(), c.id);
                    }
                }
            };
        try_match(&mut matched, &|k, c| k.id == c.id && k.app_id == c.app_id);
        try_match(&mut matched, &|k, c| {
            k.app_id == c.app_id && k.title == c.title
        });
        // App id alone, only when exactly one saved and one live window of that app are left.
        let unmatched_saved: Vec<&WindowKey> = saved
            .iter()
            .copied()
            .filter(|k| !matched.contains_key(*k))
            .collect();
        for key in &unmatched_saved {
            let saved_of_app = unmatched_saved
                .iter()
                .filter(|k| k.app_id == key.app_id)
                .count();
            let live: Vec<&WindowKey> = current
                .iter()
                .filter(|c| !matched.values().any(|id| *id == c.id) && c.app_id == key.app_id)
                .collect();
            if saved_of_app == 1 && live.len() == 1 && !key.app_id.is_empty() {
                matched.insert((*key).clone(), live[0].id);
            }
        }
        matched
    }

    /// Moves windows back to where `snapshot` had them. Windows the snapshot doesn't know stay
    /// where they are (to the right of the restored columns). Returns how many were placed.
    pub fn restore(&mut self, snapshot: &LayoutSnapshot, config: &Config, now: Instant) -> usize {
        let matched = self.match_snapshot(snapshot);
        if matched.is_empty() {
            return 0;
        }
        let mut placed = 0;
        for out in &snapshot.outputs {
            if !self.outputs.contains_key(&out.name) {
                continue;
            }
            // Workspaces whose windows are all gone are skipped, so the rest close up.
            let mut target_idx = 0usize;
            for ws in &out.workspaces {
                let columns: Vec<(&ColumnSnapshot, Vec<u64>)> = ws
                    .columns
                    .iter()
                    .map(|c| {
                        (
                            c,
                            c.windows
                                .iter()
                                .filter_map(|k| matched.get(k).copied())
                                .collect::<Vec<_>>(),
                        )
                    })
                    .filter(|(_, ids)| !ids.is_empty())
                    .collect();
                let floating: Vec<u64> = ws
                    .floating
                    .iter()
                    .filter_map(|k| matched.get(k).copied())
                    .collect();
                if columns.is_empty() && floating.is_empty() {
                    continue;
                }
                let reference = match &ws.name {
                    Some(name) if self.layout.find_workspace_by_name(name).is_some() => {
                        WorkspaceReference::Name(name.clone())
                    }
                    _ => WorkspaceReference::Index((target_idx + 1).min(255) as u8),
                };

                let all = columns.iter().flat_map(|(_, ids)| ids).chain(&floating);
                for &id in all {
                    self.layout.activate_window(&id);
                    self.dispatch(Action::MoveWindowToMonitor(out.name.clone()), config, now);
                    self.dispatch(
                        Action::MoveWindowToWorkspace(reference.clone(), true),
                        config,
                        now,
                    );
                    placed += 1;
                }

                for (pos, (col, ids)) in columns.iter().enumerate() {
                    let first = ids[0];
                    self.layout.activate_window(&first);
                    self.dispatch(Action::MoveColumnToIndex(pos + 1, true), config, now);
                    for &extra in &ids[1..] {
                        // Every window starts in a column of its own: put it right after the
                        // column, then consume it in at the bottom.
                        self.layout.activate_window(&extra);
                        self.dispatch(Action::MoveColumnToIndex(pos + 2, true), config, now);
                        self.dispatch(Action::ConsumeOrExpelWindowLeft, config, now);
                    }
                    self.layout.activate_window(&first);
                    let change = match col.width {
                        SavedWidth::Proportion(p) => SizeChange::SetProportion(p * 100.),
                        SavedWidth::Fixed(px) => SizeChange::SetFixed(px.round() as i32),
                    };
                    self.dispatch(Action::SetColumnWidth(change), config, now);
                    if col.tabbed {
                        self.dispatch(Action::SetColumnDisplay(ColumnDisplay::Tabbed), config, now);
                    }
                    if col.full_width {
                        self.dispatch(Action::MaximizeColumn, config, now);
                    }
                }
                target_idx += 1;
            }
        }
        if let Some(id) = snapshot.focused.as_ref().and_then(|k| matched.get(k)) {
            self.layout.activate_window(id);
        }
        let recent: Vec<u64> = snapshot
            .recent
            .iter()
            .filter_map(|k| matched.get(k).copied())
            .collect();
        self.focus_history.restore_order(&recent, now);
        placed
    }

    /// Where window `id` sits in the layout, to put it back with [`Wm::return_to_spot`] after it
    /// left the layout for a while (MAKI-71: a native full-screen app).
    pub fn layout_spot(&self, id: u64) -> Option<LayoutSpot> {
        let (mon, _, ws) = self
            .layout
            .workspaces()
            .find(|(_, _, ws)| ws.has_window(&id))?;
        let column = ws
            .scrolling()
            .columns()
            .enumerate()
            .find_map(|(index, col)| {
                let row = col.tiles().position(|(t, _)| *t.window().id() == id)?;
                Some(ColumnSpot {
                    index,
                    row,
                    shared: col.tiles().count() > 1,
                    width: match col.desired_width() {
                        ColumnWidth::Proportion(p) => SavedWidth::Proportion(p),
                        ColumnWidth::Fixed(px) => SavedWidth::Fixed(px),
                    },
                    full_width: col.is_full_width(),
                    tabbed: col.display_mode() == ColumnDisplay::Tabbed,
                })
            });
        Some(LayoutSpot {
            output: mon?.output_name().clone(),
            workspace: ws.id(),
            column,
        })
    }

    /// Moves window `id`, back in the layout, to `spot` and focuses it. Columns that came or went
    /// meanwhile shift it; a workspace that's gone leaves it where it was added.
    pub fn return_to_spot(&mut self, id: u64, spot: &LayoutSpot, config: &Config, now: Instant) {
        if !self.layout.has_window(&id) {
            return;
        }
        self.layout.activate_window(&id);
        if self.layout.find_workspace_by_id(spot.workspace).is_some() {
            if self.outputs.contains_key(&spot.output) {
                self.dispatch(
                    Action::MoveWindowToMonitor(spot.output.clone()),
                    config,
                    now,
                );
            }
            self.dispatch(
                Action::MoveWindowToWorkspace(WorkspaceReference::Id(spot.workspace.get()), true),
                config,
                now,
            );
        }
        let Some(col) = &spot.column else {
            return;
        };
        if col.shared {
            // Its column is still there: put it right after, take it in at the bottom, then move
            // it up to its row.
            self.dispatch(Action::MoveColumnToIndex(col.index + 2, true), config, now);
            self.dispatch(Action::ConsumeOrExpelWindowLeft, config, now);
            let below = self
                .layout
                .workspaces()
                .find(|(_, _, ws)| ws.has_window(&id))
                .and_then(|(_, _, ws)| {
                    ws.scrolling().columns().find_map(|c| {
                        let row = c.tiles().position(|(t, _)| *t.window().id() == id)?;
                        Some(row.saturating_sub(col.row))
                    })
                })
                .unwrap_or(0);
            for _ in 0..below {
                self.dispatch(Action::MoveWindowUp(true), config, now);
            }
        } else {
            self.dispatch(Action::MoveColumnToIndex(col.index + 1, true), config, now);
            let change = match col.width {
                SavedWidth::Proportion(p) => SizeChange::SetProportion(p * 100.),
                SavedWidth::Fixed(px) => SizeChange::SetFixed(px.round() as i32),
            };
            self.dispatch(Action::SetColumnWidth(change), config, now);
            if col.tabbed {
                self.dispatch(Action::SetColumnDisplay(ColumnDisplay::Tabbed), config, now);
            }
            if col.full_width {
                self.dispatch(Action::MaximizeColumn, config, now);
            }
        }
        self.layout.activate_window(&id);
    }
}

/// A window's place in the layout: see [`Wm::layout_spot`].
#[derive(Debug, Clone, PartialEq)]
pub struct LayoutSpot {
    output: String,
    workspace: WorkspaceId,
    /// `None` for a floating window.
    column: Option<ColumnSpot>,
}

impl LayoutSpot {
    pub fn output(&self) -> &str {
        &self.output
    }

    pub fn workspace(&self) -> WorkspaceId {
        self.workspace
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ColumnSpot {
    /// Column index on the workspace, from 0.
    index: usize,
    /// Position in the column, from the top.
    row: usize,
    /// Whether other windows share the column (it stays when this one leaves).
    shared: bool,
    width: SavedWidth,
    full_width: bool,
    tabbed: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wm::tests::Harness;

    fn ids_by_workspace(h: &Harness) -> Vec<Vec<Vec<u64>>> {
        h.wm.layout
            .workspaces()
            .map(|(_, _, ws)| {
                ws.scrolling()
                    .columns()
                    .map(|c| c.tiles().map(|(t, _)| *t.window().id()).collect())
                    .collect()
            })
            .filter(|cols: &Vec<Vec<u64>>| !cols.is_empty())
            .collect()
    }

    fn widths(h: &Harness) -> Vec<ColumnWidth> {
        h.wm.layout
            .workspaces()
            .flat_map(|(_, _, ws)| {
                ws.scrolling()
                    .columns()
                    .map(|c| c.desired_width())
                    .collect::<Vec<_>>()
            })
            .collect()
    }

    /// Builds: workspace 1 = [1] [2 over 3, tabbed] [4 at 30%], workspace 2 = [5], focus on 4.
    fn arranged() -> Harness {
        let mut h = Harness::new("", &["A"]);
        for (id, app) in [(1, "term"), (2, "web"), (3, "web"), (4, "chat")] {
            h.open(id, app);
        }
        h.wm.layout.activate_window(&3);
        h.run(Action::ConsumeOrExpelWindowLeft);
        h.run(Action::SetColumnDisplay(ColumnDisplay::Tabbed));
        h.wm.layout.activate_window(&4);
        h.run(Action::SetColumnWidth(SizeChange::SetProportion(30.)));
        h.run(Action::FocusWorkspaceDown);
        h.open(5, "mail");
        h.wm.layout.activate_window(&4);
        h.settle();
        h
    }

    /// The same windows, freshly adopted in a different order, the way startup finds them.
    fn fresh(order: &[(u64, &str)]) -> Harness {
        let mut h = Harness::new("", &["A"]);
        for &(id, app) in order {
            h.open(id, app);
        }
        h
    }

    /// Takes `id` out of the layout and adds it again (on the active workspace, focused), the way
    /// a window leaving and coming back from native full screen does.
    fn take_out_and_back(h: &mut Harness, id: u64, app: &str) -> LayoutSpot {
        let spot = h.wm.layout_spot(id).expect("window is in the layout");
        h.wm.remove_window(id);
        h.settle();
        h.open(id, app);
        spot
    }

    #[test]
    fn window_returns_to_its_own_column() {
        let mut h = arranged();
        let before = (ids_by_workspace(&h), widths(&h));
        let spot = take_out_and_back(&mut h, 4, "chat");
        h.wm.layout.activate_window(&1);
        h.settle();
        h.wm.return_to_spot(4, &spot, &h.config, h.now);
        h.settle();
        assert_eq!((ids_by_workspace(&h), widths(&h)), before);
        assert_eq!(h.focused(), Some(4));

        let spot = take_out_and_back(&mut h, 1, "term");
        h.wm.return_to_spot(1, &spot, &h.config, h.now);
        h.settle();
        assert_eq!((ids_by_workspace(&h), widths(&h)), before);
        assert_eq!(h.focused(), Some(1));
    }

    #[test]
    fn window_returns_to_its_row_in_a_shared_column() {
        let mut h = arranged();
        let before = ids_by_workspace(&h);
        let spot = take_out_and_back(&mut h, 2, "web");
        h.wm.return_to_spot(2, &spot, &h.config, h.now);
        h.settle();
        assert_eq!(ids_by_workspace(&h), before);
        assert_eq!(h.focused(), Some(2));
    }

    #[test]
    fn window_returns_to_its_workspace_from_another_one() {
        let mut h = arranged();
        let before = ids_by_workspace(&h);
        let spot = h.wm.layout_spot(4).unwrap();
        h.wm.remove_window(4);
        h.run(Action::FocusWorkspaceDown);
        h.open(4, "chat");
        h.wm.return_to_spot(4, &spot, &h.config, h.now);
        h.settle();
        assert_eq!(ids_by_workspace(&h), before);
        assert_eq!(h.focused(), Some(4));
    }

    #[test]
    fn restore_puts_windows_back() {
        let before = arranged();
        let snapshot = before.wm.snapshot();
        assert_eq!(
            ids_by_workspace(&before),
            vec![vec![vec![1], vec![2, 3], vec![4]], vec![vec![5]]]
        );

        let mut after = fresh(&[
            (5, "mail"),
            (4, "chat"),
            (3, "web"),
            (2, "web"),
            (1, "term"),
        ]);
        let placed = after.wm.restore(&snapshot, &after.config, after.now);
        after.settle();
        assert_eq!(placed, 5);
        assert_eq!(ids_by_workspace(&after), ids_by_workspace(&before));
        assert_eq!(widths(&after), widths(&before));
        assert!(after.wm.snapshot().same_layout(&snapshot));
        assert_eq!(after.focused(), Some(4));
    }

    #[test]
    fn restore_brings_back_the_recent_windows_order() {
        let mut before = arranged();
        for id in [2, 5, 1, 4] {
            before.wm.layout.activate_window(&id);
            before.settle();
        }
        let snapshot = before.wm.snapshot();
        let recent: Vec<u64> = snapshot.recent.iter().map(|k| k.id).collect();
        assert_eq!(recent[..4], [4, 1, 5, 2]);

        let mut after = fresh(&[
            (5, "mail"),
            (4, "chat"),
            (3, "web"),
            (2, "web"),
            (1, "term"),
        ]);
        // At startup the windows are adopted without being focused, so none has a stamp yet.
        after.wm.focus_history = crate::mru::FocusHistory::default();
        after.wm.restore(&snapshot, &after.config, after.now);
        after.settle();
        let mut order = [1u64, 2, 3, 4, 5];
        order.sort_by_key(|id| std::cmp::Reverse(after.wm.focus_history.stamp(*id)));
        assert_eq!(order[..4], [4, 1, 5, 2]);

        // Files written before the order was saved still load.
        let json = serde_json::to_value(&snapshot).unwrap();
        let mut old = json.as_object().unwrap().clone();
        old.remove("recent");
        let old: LayoutSnapshot = serde_json::from_value(old.into()).unwrap();
        assert!(old.recent.is_empty());
    }

    #[test]
    fn restore_matches_by_app_and_title_when_ids_changed() {
        let before = arranged();
        let mut snapshot = before.wm.snapshot();
        // The apps restarted: every window has a new id.
        for out in &mut snapshot.outputs {
            for ws in &mut out.workspaces {
                for col in &mut ws.columns {
                    for key in &mut col.windows {
                        key.id += 100;
                    }
                }
            }
        }
        let mut after = fresh(&[
            (4, "chat"),
            (1, "term"),
            (5, "mail"),
            (2, "web"),
            (3, "web"),
        ]);
        assert_eq!(after.wm.restore(&snapshot, &after.config, after.now), 5);
        after.settle();
        assert_eq!(ids_by_workspace(&after), ids_by_workspace(&before));
    }

    #[test]
    fn unknown_windows_stay_and_missing_ones_are_skipped() {
        let before = arranged();
        let snapshot = before.wm.snapshot();
        // Window 2 closed meanwhile, window 7 is new.
        let mut after = fresh(&[
            (7, "new"),
            (5, "mail"),
            (4, "chat"),
            (3, "web"),
            (1, "term"),
        ]);
        after.wm.restore(&snapshot, &after.config, after.now);
        after.settle();
        let layout = ids_by_workspace(&after);
        assert_eq!(layout[0][..3], [vec![1], vec![3], vec![4]]);
        assert!(layout[0].contains(&vec![7]));
        assert_eq!(layout[1], vec![vec![5]]);
    }

    #[test]
    fn save_and_load_round_trip() {
        let dir = std::env::temp_dir().join(format!("makiwm-session-{}", std::process::id()));
        let path = dir.join("layout.json");
        let snapshot = arranged().wm.snapshot();
        let topology = snapshot.topology();
        save(&path, &snapshot).unwrap();
        assert_eq!(load(&path, &topology, MAX_AGE), Some(snapshot.clone()));

        let mut old = snapshot.clone();
        old.saved_at -= MAX_AGE.as_secs() + 60;
        save(&path, &old).unwrap();
        assert_eq!(load(&path, &topology, MAX_AGE), None);
        // Still good when coming back to the topology after a few days.
        assert_eq!(load(&path, &topology, TOPOLOGY_MAX_AGE), Some(old));

        // A version 1 file (a bare snapshot) still loads.
        std::fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
        assert_eq!(load(&path, &topology, MAX_AGE), Some(snapshot));

        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path, &topology, MAX_AGE), None);
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// The windows on each output, by output name.
    fn windows_per_output(h: &Harness) -> Vec<(String, Vec<u64>)> {
        h.wm.snapshot()
            .outputs
            .iter()
            .map(|o| {
                let mut ids: Vec<u64> = o
                    .workspaces
                    .iter()
                    .flat_map(|ws| ws.columns.iter().flat_map(|c| &c.windows))
                    .map(|k| k.id)
                    .collect();
                ids.sort_unstable();
                (o.name.clone(), ids)
            })
            .collect()
    }

    #[test]
    fn docked_undocked_docked() {
        let dir = std::env::temp_dir().join(format!("makiwm-topology-{}", std::process::id()));
        let path = dir.join("layout.json");

        // Docked: 1 and 2 on the laptop (A), 3 and 4 on the external display (B).
        let mut h = Harness::new("", &["A", "B"]);
        h.open(1, "term");
        h.open(2, "web");
        h.run(Action::FocusMonitorRight);
        h.open(3, "chat");
        h.open(4, "mail");
        let docked = h.wm.snapshot();
        assert_eq!(docked.topology(), "A + B");
        assert_eq!(
            windows_per_output(&h),
            [("A".into(), vec![1, 2]), ("B".into(), vec![3, 4])]
        );
        save(&path, &docked).unwrap();

        // Undocking collapses everything onto A; that is saved under A alone.
        h.wm.remove_output("B");
        h.settle();
        let undocked = h.wm.snapshot();
        assert_eq!(undocked.topology(), "A");
        save(&path, &undocked).unwrap();

        // Re-docking: B comes back, and the docked layout (untouched by the undocked save)
        // puts 3 and 4 back on it.
        let b = makiwm_layout::Output::new(
            "B",
            makiwm_layout::geometry::Rectangle::new((1000, 0).into(), (1000, 800).into()),
            1.0,
        );
        h.wm.add_output(b, None);
        h.settle();
        let saved = load(&path, &topology_of(["B", "A"]), TOPOLOGY_MAX_AGE).unwrap();
        assert_eq!(saved, docked);
        h.wm.restore(&saved, &h.config, h.now);
        h.settle();
        assert_eq!(
            windows_per_output(&h),
            [("A".into(), vec![1, 2]), ("B".into(), vec![3, 4])]
        );

        // The undocked layout is still there for next time.
        assert_eq!(load(&path, "A", MAX_AGE), Some(undocked));
        std::fs::remove_dir_all(dir).unwrap();
    }
}
