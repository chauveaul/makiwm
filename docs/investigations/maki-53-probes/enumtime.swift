// Times what makiwm's `enumerate_all_windows` does on the main thread on every Space change:
// for each regular app, AXWindows (0.25 s timeout), then per window the classify/inspect calls.
import AppKit

@_silgen_name("_AXUIElementGetWindow")
func _AXUIElementGetWindow(_ el: AXUIElement, _ wid: UnsafeMutablePointer<CGWindowID>) -> AXError

func attr(_ el: AXUIElement, _ a: String) -> CFTypeRef? {
    var v: CFTypeRef?
    return AXUIElementCopyAttributeValue(el, a as CFString, &v) == .success ? v : nil
}
func settable(_ el: AXUIElement, _ a: String) -> Bool {
    var b = DarwinBoolean(false)
    return AXUIElementIsAttributeSettable(el, a as CFString, &b) == .success && b.boolValue
}

var total = 0.0
for app in NSWorkspace.shared.runningApplications where app.activationPolicy == .regular {
    let t0 = Date()
    let el = AXUIElementCreateApplication(app.processIdentifier)
    AXUIElementSetMessagingTimeout(el, 0.25)
    let wins = (attr(el, "AXWindows") as? [AXUIElement]) ?? []
    for w in wins {
        AXUIElementSetMessagingTimeout(w, 0.5)
        var wid: CGWindowID = 0
        _ = attr(w, "AXRole"); _ = _AXUIElementGetWindow(w, &wid)
        _ = attr(w, "AXSubrole"); _ = settable(w, "AXPosition"); _ = settable(w, "AXSize")
        _ = attr(w, "AXFullScreenButton"); _ = attr(w, "AXPosition"); _ = attr(w, "AXSize")
        _ = attr(w, "AXTitle"); _ = attr(w, "AXMinimized"); _ = attr(w, "AXFullScreen")
    }
    let dt = Date().timeIntervalSince(t0) * 1000
    total += dt
    print(String(format: "%7.1f ms  %2d win  %@", dt, wins.count, app.localizedName ?? "?"))
}
print(String(format: "total %.1f ms", total))
