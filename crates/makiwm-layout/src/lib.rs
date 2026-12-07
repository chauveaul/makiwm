// Ported from niri; see crates/NIRI_UPSTREAM_REV
// makiwm: headless scrollable-tiling layout engine library.

#[macro_use]
extern crate tracing;

pub mod animation;
pub mod geometry;
pub mod input;
pub mod layout;
pub mod output;
pub mod rubber_band;
pub mod utils;
pub mod window;

pub use animation::{Animation, Clock};
pub use layout::monitor::WorkspaceSwitch;
pub use layout::scrolling::{ColumnWidth, ScrollDirection};
pub use layout::workspace::WorkspaceId;
pub use layout::{
    ActivateWindow, AddWindowTarget, AnimationSnapshot, ConfigureIntent, HitType,
    InsertHintPlacement, InteractiveResizeData, Layout, LayoutElement, Options, RemovedTile,
    SizeFrac, SizingMode, TabIndicatorPlacement, WindowPlacement,
};
pub use output::{Output, Scale};
pub use utils::transaction::{Transaction, TransactionBlocker};
pub use utils::ResizeEdge;
pub use window::ResolvedWindowRules;
