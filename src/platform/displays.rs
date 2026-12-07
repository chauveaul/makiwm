//! Display enumeration. All rectangles are in CoreGraphics global coordinates: origin at the
//! top-left of the primary display, y growing downwards (the same space AX uses).

use objc2::MainThreadMarker;
use objc2_app_kit::NSScreen;
use objc2_foundation::{NSNumber, NSString};

use super::ffi::{CGDirectDisplayID, CGRect};

#[derive(Debug, Clone, PartialEq)]
pub struct Display {
    pub id: CGDirectDisplayID,
    pub name: String,
    /// Full display bounds.
    pub frame: CGRect,
    /// Bounds minus menu bar and Dock (NSScreen.visibleFrame).
    pub visible_frame: CGRect,
    /// Backing scale factor (2.0 on Retina).
    pub scale: f64,
    pub is_main: bool,
}

pub fn displays(mtm: MainThreadMarker) -> Vec<Display> {
    let screens = NSScreen::screens(mtm);
    let mut out = Vec::new();
    // Cocoa coordinates are relative to the bottom-left of the primary (index 0) screen.
    let primary_height = screens
        .iter()
        .next()
        .map(|s| s.frame().size.height)
        .unwrap_or(0.0);

    let to_cg = |r: objc2_foundation::NSRect| -> CGRect {
        CGRect::new(
            r.origin.x,
            primary_height - (r.origin.y + r.size.height),
            r.size.width,
            r.size.height,
        )
    };

    let main_id = unsafe { super::ffi::CGMainDisplayID() };
    for (idx, screen) in screens.iter().enumerate() {
        let desc = screen.deviceDescription();
        let key = NSString::from_str("NSScreenNumber");
        let id = desc
            .objectForKey(&key)
            .and_then(|obj| obj.downcast::<NSNumber>().ok())
            .map(|n| n.unsignedIntValue())
            .unwrap_or(idx as u32);
        let name = screen.localizedName().to_string();
        out.push(Display {
            id,
            name,
            frame: to_cg(screen.frame()),
            visible_frame: to_cg(screen.visibleFrame()),
            scale: screen.backingScaleFactor(),
            is_main: id == main_id,
        });
    }
    disambiguate_names(&mut out);
    out
}

/// Two identical monitors report the same localized name; niri needs unique output names.
fn disambiguate_names(displays: &mut [Display]) {
    let names: Vec<String> = displays.iter().map(|d| d.name.clone()).collect();
    for (i, d) in displays.iter_mut().enumerate() {
        let dupes = names.iter().filter(|n| **n == names[i]).count();
        if dupes > 1 {
            let nth = names[..i].iter().filter(|n| **n == names[i]).count() + 1;
            d.name = format!("{} ({nth})", d.name);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn duplicate_names_get_suffixes() {
        let d = |name: &str| Display {
            id: 0,
            name: name.into(),
            frame: CGRect::default(),
            visible_frame: CGRect::default(),
            scale: 1.0,
            is_main: false,
        };
        let mut v = vec![d("DELL"), d("Built-in"), d("DELL")];
        disambiguate_names(&mut v);
        assert_eq!(v[0].name, "DELL (1)");
        assert_eq!(v[1].name, "Built-in");
        assert_eq!(v[2].name, "DELL (2)");
    }
}
