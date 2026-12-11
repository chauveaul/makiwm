//! Space bars reserve along output edges (`Request::SetExclusiveZone`), the macOS stand-in for
//! layer-shell exclusive zones. A bar such as noren tells makiwm how far it reaches into each
//! output, and windows tile in what's left, so struts no longer have to be kept in step with the
//! bar's height by hand.
//!
//! A reservation lives as long as the IPC connection that made it: when a bar quits or crashes,
//! its socket closes and the space comes back.

use std::collections::HashMap;

use crate::platform::ffi::{CGPoint, CGRect, CGSize};

/// Reserved distance from each edge of an output, in logical points.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Zone {
    pub top: f64,
    pub right: f64,
    pub bottom: f64,
    pub left: f64,
}

impl Zone {
    /// Negative or non-finite values count as zero.
    pub fn new(top: f64, right: f64, bottom: f64, left: f64) -> Self {
        let clean = |v: f64| if v.is_finite() { v.max(0.0) } else { 0.0 };
        Self {
            top: clean(top),
            right: clean(right),
            bottom: clean(bottom),
            left: clean(left),
        }
    }

    fn is_empty(&self) -> bool {
        *self == Self::default()
    }
}

/// Every client's reservations, per output name.
#[derive(Debug, Default)]
pub struct Zones {
    by_client: HashMap<u64, HashMap<String, Zone>>,
}

impl Zones {
    /// Sets `client`'s reservation on `output` (an empty zone removes it). Returns whether
    /// anything changed.
    pub fn set(&mut self, client: u64, output: &str, zone: Zone) -> bool {
        if zone.is_empty() {
            let Some(outputs) = self.by_client.get_mut(&client) else {
                return false;
            };
            let removed = outputs.remove(output).is_some();
            if outputs.is_empty() {
                self.by_client.remove(&client);
            }
            return removed;
        }
        self.by_client
            .entry(client)
            .or_default()
            .insert(output.to_string(), zone)
            != Some(zone)
    }

    /// Forgets everything `client` reserved. Returns whether it had anything.
    pub fn drop_client(&mut self, client: u64) -> bool {
        self.by_client.remove(&client).is_some()
    }

    /// The largest reservation on each edge of `output`, across clients.
    pub fn for_output(&self, output: &str) -> Zone {
        self.by_client
            .values()
            .filter_map(|m| m.get(output))
            .fold(Zone::default(), |a, z| Zone {
                top: a.top.max(z.top),
                right: a.right.max(z.right),
                bottom: a.bottom.max(z.bottom),
                left: a.left.max(z.left),
            })
    }

    /// `visible` (the output's frame minus menu bar and Dock, top-left origin) shrunk so it
    /// stays clear of the reserved space. Reservations are measured from the `frame` edges, so
    /// a bar overlapping the menu bar doesn't push windows down twice.
    pub fn work_area(&self, output: &str, frame: CGRect, visible: CGRect) -> CGRect {
        let z = self.for_output(output);
        if z.is_empty() {
            return visible;
        }
        let x0 = visible.origin.x.max(frame.origin.x + z.left);
        let y0 = visible.origin.y.max(frame.origin.y + z.top);
        let x1 = (visible.origin.x + visible.size.width)
            .min(frame.origin.x + frame.size.width - z.right);
        let y1 = (visible.origin.y + visible.size.height)
            .min(frame.origin.y + frame.size.height - z.bottom);
        CGRect {
            origin: CGPoint { x: x0, y: y0 },
            size: CGSize {
                width: (x1 - x0).max(0.0),
                height: (y1 - y0).max(0.0),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: f64, y: f64, w: f64, h: f64) -> CGRect {
        CGRect {
            origin: CGPoint { x, y },
            size: CGSize {
                width: w,
                height: h,
            },
        }
    }

    fn parts(r: CGRect) -> (f64, f64, f64, f64) {
        (r.origin.x, r.origin.y, r.size.width, r.size.height)
    }

    const FRAME: (f64, f64, f64, f64) = (0.0, 0.0, 1800.0, 1169.0);

    #[test]
    fn overlaps_the_menu_bar_instead_of_adding_to_it() {
        let mut z = Zones::default();
        let (x, y, w, h) = FRAME;
        // A notched screen with an auto-hiding menu bar: visibleFrame starts under the notch.
        let visible = rect(0.0, 38.0, 1800.0, 1131.0);
        assert!(z.set(1, "Built-in", Zone::new(46.0, 0.0, 0.0, 0.0)));
        assert_eq!(
            parts(z.work_area("Built-in", rect(x, y, w, h), visible)),
            (0.0, 46.0, 1800.0, 1123.0)
        );
        // A bar thinner than the inset changes nothing.
        z.set(1, "Built-in", Zone::new(20.0, 0.0, 0.0, 0.0));
        assert_eq!(
            parts(z.work_area("Built-in", rect(x, y, w, h), visible)),
            parts(visible)
        );
    }

    #[test]
    fn other_outputs_and_edges() {
        let mut z = Zones::default();
        // An external screen to the right, with the Dock at the bottom (60pt).
        let frame = rect(1800.0, 0.0, 2560.0, 1440.0);
        let visible = rect(1800.0, 0.0, 2560.0, 1380.0);
        z.set(1, "DELL", Zone::new(0.0, 0.0, 30.0, 40.0));
        assert_eq!(
            parts(z.work_area("DELL", frame, visible)),
            (1840.0, 0.0, 2520.0, 1380.0)
        );
        z.set(1, "DELL", Zone::new(0.0, 50.0, 80.0, 0.0));
        assert_eq!(
            parts(z.work_area("DELL", frame, visible)),
            (1800.0, 0.0, 2510.0, 1360.0)
        );
        let (x, y, w, h) = FRAME;
        assert_eq!(
            parts(z.work_area("Built-in", rect(x, y, w, h), rect(x, y, w, h))),
            FRAME
        );
    }

    #[test]
    fn largest_reservation_wins_and_leaves_with_its_client() {
        let mut z = Zones::default();
        z.set(1, "A", Zone::new(46.0, 0.0, 0.0, 0.0));
        z.set(2, "A", Zone::new(30.0, 0.0, 20.0, 0.0));
        assert_eq!(z.for_output("A"), Zone::new(46.0, 0.0, 20.0, 0.0));
        assert!(z.drop_client(1));
        assert_eq!(z.for_output("A"), Zone::new(30.0, 0.0, 20.0, 0.0));
        assert!(!z.drop_client(1));
        assert!(z.set(2, "A", Zone::default()));
        assert_eq!(z.for_output("A"), Zone::default());
        assert!(!z.set(2, "A", Zone::default()));
    }

    #[test]
    fn repeats_are_not_changes_and_bad_values_are_zero() {
        let mut z = Zones::default();
        assert!(z.set(1, "A", Zone::new(46.0, 0.0, 0.0, 0.0)));
        assert!(!z.set(1, "A", Zone::new(46.0, 0.0, 0.0, 0.0)));
        assert_eq!(
            Zone::new(-5.0, f64::NAN, f64::INFINITY, 3.0),
            Zone::new(0.0, 0.0, 0.0, 3.0)
        );
        // A zone bigger than the screen leaves an empty area, never a negative one.
        z.set(1, "A", Zone::new(2000.0, 0.0, 0.0, 0.0));
        let (x, y, w, h) = FRAME;
        let r = z.work_area("A", rect(x, y, w, h), rect(x, y, w, h));
        assert_eq!(r.size.height, 0.0);
    }
}
