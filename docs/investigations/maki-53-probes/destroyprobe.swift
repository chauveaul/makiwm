// Mirrors makiwm's observer: AXUIElementDestroyed registered on the *application* element, then
// `_AXUIElementGetWindow` on whatever element the notification carries, as
// `WindowEvent::WindowDestroyed { wid: el.window_id() }` does.
// Usage: destroyprobe <pid> <window id> <seconds>
import AppKit
import ApplicationServices

@_silgen_name("_AXUIElementGetWindow")
func _AXUIElementGetWindow(_ el: AXUIElement, _ wid: UnsafeMutablePointer<CGWindowID>) -> AXError

let pid = pid_t(CommandLine.arguments[1])!
let target = CGWindowID(CommandLine.arguments[2])!
let secs = Double(CommandLine.arguments[3])!

var total = 0
var resolvedToWindow = 0
var roles: [String: Int] = [:]

let cb: AXObserverCallback = { _, el, notif, _ in
    guard (notif as String) == "AXUIElementDestroyed" else { return }
    total += 1
    var role: CFTypeRef?
    AXUIElementCopyAttributeValue(el, "AXRole" as CFString, &role)
    roles[(role as? String) ?? "<unreadable>", default: 0] += 1
    var w: CGWindowID = 0
    if _AXUIElementGetWindow(el, &w) == .success, w == target { resolvedToWindow += 1 }
}

let appEl = AXUIElementCreateApplication(pid)
var obs: AXObserver?
guard AXObserverCreate(pid, cb, &obs) == .success, let obs else { print("observer failed"); exit(1) }
print("add:", AXObserverAddNotification(obs, appEl, "AXUIElementDestroyed" as CFString, nil).rawValue)
CFRunLoopAddSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(obs), .defaultMode)
// Touch the tree once so the app vends elements for its window contents.
var wins: CFTypeRef?
AXUIElementCopyAttributeValue(appEl, "AXWindows" as CFString, &wins)
// Walk the window's children now and then, as any assistive client (VoiceOver, Raycast,
// password managers, screen-reading tools) would, so the app vends its child elements.
func walk(_ el: AXUIElement, _ depth: Int) {
    guard depth < 6 else { return }
    var kids: CFTypeRef?
    AXUIElementCopyAttributeValue(el, "AXChildren" as CFString, &kids)
    for k in (kids as? [AXUIElement]) ?? [] { walk(k, depth + 1) }
}
Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in walk(appEl, 0) }
CFRunLoopRunInMode(.defaultMode, secs, false)
print("AXUIElementDestroyed: \(total), of which resolved to the window itself (wid \(target)): \(resolvedToWindow)")
print("roles of destroyed elements:", roles)
