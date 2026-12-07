//! Saving the layout and restoring it when makiwm restarts.
//!
//! makiwm keeps the layout in memory only, so every restart (an upgrade, a crash, quitting and
//! relaunching) used to rebuild it from scratch: windows in whatever order macOS listed them, at
//! default widths. The daemon now saves a [`LayoutSnapshot`] whenever the layout changes, and on
//! startup [`Wm::restore`] moves the freshly adopted windows back to their saved workspaces,
//! columns and widths using the same layout actions a user would.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use makiwm_layout::{ColumnWidth, LayoutElement};
use niri_config::binds::Action;
use niri_config::{Config, WorkspaceReference};
use niri_ipc::{ColumnDisplay, SizeChange};
use serde::{Deserialize, Serialize};

use crate::wm::{WindowInfo, Wm};

/// Bump when the format changes incompatibly; older snapshots are then ignored.
const FORMAT_VERSION: u32 = 1;

/// Snapshots older than this are ignored: by then the windows have usually moved on.
const MAX_AGE: Duration = Duration::from_secs(24 * 60 * 60);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LayoutSnapshot {
    pub version: u32,
    /// Seconds since the Unix epoch.
    pub saved_at: u64,
    pub outputs: Vec<OutputSnapshot>,
    pub focused: Option<WindowKey>,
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
}

/// Where the snapshot lives: `~/Library/Application Support/makiwm/layout.json`.
pub fn default_path() -> Option<PathBuf> {
    let home = std::env::var_os("HOME")?;
    Some(PathBuf::from(home).join("Library/Application Support/makiwm/layout.json"))
}

/// Writes the snapshot atomically, so a crash mid-write can't leave a broken file behind.
pub fn save(path: &Path, snapshot: &LayoutSnapshot) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec_pretty(snapshot)?)?;
    std::fs::rename(&tmp, path)
}

/// Reads a snapshot worth restoring: right format version, not too old, not empty.
pub fn load(path: &Path) -> Option<LayoutSnapshot> {
    let data = std::fs::read(path).ok()?;
    let snapshot: LayoutSnapshot = match serde_json::from_slice(&data) {
        Ok(s) => s,
        Err(err) => {
            tracing::warn!("ignoring saved layout {}: {err}", path.display());
            return None;
        }
    };
    if snapshot.version != FORMAT_VERSION || snapshot.is_empty() {
        return None;
    }
    let age = unix_now().saturating_sub(snapshot.saved_at);
    if age > MAX_AGE.as_secs() {
        tracing::info!("ignoring saved layout: it is {} h old", age / 3600);
        return None;
    }
    Some(snapshot)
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
        LayoutSnapshot {
            version: FORMAT_VERSION,
            saved_at: unix_now(),
            outputs,
            focused,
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
        placed
    }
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
        save(&path, &snapshot).unwrap();
        assert_eq!(load(&path), Some(snapshot.clone()));

        let mut old = snapshot;
        old.saved_at -= MAX_AGE.as_secs() + 60;
        save(&path, &old).unwrap();
        assert_eq!(load(&path), None);

        std::fs::write(&path, "not json").unwrap();
        assert_eq!(load(&path), None);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
