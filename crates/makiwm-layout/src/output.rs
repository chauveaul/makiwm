//! makiwm: replacement for `smithay::output::Output`.
//!
//! A cheap-clone, identity-compared handle describing a monitor. On macOS the `working_area`
//! excludes the menu bar and the Dock (niri derives it from layer-shell exclusive zones via
//! `layer_map_for_output(output).non_exclusive_zone()`).

use std::cell::RefCell;
use std::hash::{Hash, Hasher};
use std::rc::Rc;

use niri_config::OutputName;

use crate::geometry::{Logical, Physical, Point, Rectangle, Size, Transform};

/// Output scale, mirroring `smithay::output::Scale`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Scale {
    Integer(i32),
    Fractional(f64),
    Custom {
        advertised_integer: i32,
        fractional: f64,
    },
}

impl Scale {
    pub fn integer_scale(&self) -> i32 {
        match self {
            Scale::Integer(scale) => *scale,
            Scale::Fractional(scale) => scale.ceil() as i32,
            Scale::Custom {
                advertised_integer, ..
            } => *advertised_integer,
        }
    }

    pub fn fractional_scale(&self) -> f64 {
        match self {
            Scale::Integer(scale) => *scale as f64,
            Scale::Fractional(scale) => *scale,
            Scale::Custom { fractional, .. } => *fractional,
        }
    }
}

#[derive(Debug)]
struct Inner {
    name: OutputName,
    state: RefCell<State>,
}

#[derive(Debug, Clone)]
struct State {
    /// Global logical geometry of the output.
    geometry: Rectangle<i32, Logical>,
    /// Global logical working area (excludes menu bar / Dock).
    working_area: Rectangle<i32, Logical>,
    /// Optional physical mode size (used when deriving fractional logical size from physical mode,
    /// matching Wayland/smithay output semantics in tests).
    physical_size: Option<Size<i32, Physical>>,
    scale: f64,
}

/// Cheap-clone handle to an output. Equality and hashing are by identity.
#[derive(Debug, Clone)]
pub struct Output(Rc<Inner>);

impl PartialEq for Output {
    fn eq(&self, other: &Self) -> bool {
        Rc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Output {}

impl Hash for Output {
    fn hash<H: Hasher>(&self, state: &mut H) {
        (Rc::as_ptr(&self.0) as usize).hash(state);
    }
}

impl Output {
    /// Creates a new output. `geometry` is in global logical coordinates; the working area
    /// defaults to the full geometry.
    pub fn new(name: impl Into<String>, geometry: Rectangle<i32, Logical>, scale: f64) -> Self {
        Self::with_output_name(
            OutputName {
                connector: name.into(),
                make: None,
                model: None,
                serial: None,
            },
            geometry,
            scale,
        )
    }

    /// Creates a new output with full make/model/serial info for config matching.
    pub fn with_output_name(
        name: OutputName,
        geometry: Rectangle<i32, Logical>,
        scale: f64,
    ) -> Self {
        Self(Rc::new(Inner {
            name,
            state: RefCell::new(State {
                geometry,
                working_area: geometry,
                physical_size: None,
                scale,
            }),
        }))
    }

    /// Creates a new output from a physical pixel resolution and scale, mirroring Wayland/smithay
    /// outputs where logical size is `physical_size / scale`.
    pub fn from_physical_size(
        name: impl Into<String>,
        physical_size: Size<i32, Physical>,
        scale: f64,
    ) -> Self {
        let logical_size = physical_size.to_f64().to_logical(scale).to_i32_round();
        let geometry = Rectangle::from_size(logical_size);
        Self(Rc::new(Inner {
            name: OutputName {
                connector: name.into(),
                make: None,
                model: None,
                serial: None,
            },
            state: RefCell::new(State {
                geometry,
                working_area: geometry,
                physical_size: Some(physical_size),
                scale,
            }),
        }))
    }

    /// Connector-like name of this output.
    pub fn name(&self) -> String {
        self.0.name.connector.clone()
    }

    pub fn output_name(&self) -> &OutputName {
        &self.0.name
    }

    pub fn matches_name(&self, target: &str) -> bool {
        self.0.name.matches(target)
    }

    /// Global logical geometry.
    pub fn geometry(&self) -> Rectangle<i32, Logical> {
        self.0.state.borrow().geometry
    }

    pub fn current_location(&self) -> Point<i32, Logical> {
        self.geometry().loc
    }

    pub fn logical_size(&self) -> Size<f64, Logical> {
        let state = self.0.state.borrow();
        if let Some(physical) = state.physical_size {
            physical.to_f64().to_logical(state.scale)
        } else {
            state.geometry.size.to_f64()
        }
    }

    /// Global logical working area.
    pub fn working_area(&self) -> Rectangle<i32, Logical> {
        self.0.state.borrow().working_area
    }

    /// Working area relative to the output origin (what niri's `non_exclusive_zone()` returns).
    pub fn working_area_local(&self) -> Rectangle<i32, Logical> {
        let state = self.0.state.borrow();
        let mut area = state.working_area.intersection(state.geometry).unwrap_or_default();
        area.loc -= state.geometry.loc;
        area
    }

    pub fn current_scale(&self) -> Scale {
        Scale::Fractional(self.0.state.borrow().scale)
    }

    /// Always `Normal` on macOS.
    pub fn current_transform(&self) -> Transform {
        Transform::Normal
    }

    /// Updates the geometry. Call `Layout::update_output_size()` afterwards.
    pub fn set_geometry(&self, geometry: Rectangle<i32, Logical>) {
        let mut state = self.0.state.borrow_mut();
        // Keep the working area in sync if it was the full output.
        if state.working_area == state.geometry {
            state.working_area = geometry;
        }
        state.geometry = geometry;
    }

    /// Updates the working area (global coords). Call `Layout::update_output_size()` afterwards.
    pub fn set_working_area(&self, working_area: Rectangle<i32, Logical>) {
        self.0.state.borrow_mut().working_area = working_area;
    }

    /// Updates the scale. Call `Layout::update_output_size()` afterwards.
    pub fn set_scale(&self, scale: f64) {
        let mut state = self.0.state.borrow_mut();
        state.scale = scale;
        if let Some(physical) = state.physical_size {
            let new_size = physical.to_f64().to_logical(scale).to_i32_round();
            let new_geo = Rectangle::new(state.geometry.loc, new_size);
            if state.working_area == state.geometry {
                state.working_area = new_geo;
            }
            state.geometry = new_geo;
        }
    }
}
