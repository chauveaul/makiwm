// Probe: watch an app's AX notifications the way makiwm does (registered on the app element)
// and report which "destroyed" elements resolve to a real window id.
// Usage: axprobe <bundle-id> <seconds>
import AppKit
import ApplicationServices

@_silgen_name("_AXUIElementGetWindow")
func _AXUIElementGetWindow(_ el: AXUIElement, _ wid: UnsafeMutablePointer<CGWindowID>) -> AXError

let args = CommandLine.arguments
let bundle = args.count > 1 ? args[1] : "app.zen-browser.zen"
let secs = args.count > 2 ? Double(args[2])! : 20

print("trusted:", AXIsProcessTrusted())
guard let app = NSRunningApplication.runningApplications(withBundleIdentifier: bundle).first else {
    print("not running: \(bundle)"); exit(1)
}
let pid = app.processIdentifier
let appEl = AXUIElementCreateApplication(pid)

func str(_ el: AXUIElement, _ a: String) -> String? {
    var v: CFTypeRef?
    guard AXUIElementCopyAttributeValue(el, a as CFString, &v) == .success else { return nil }
    return v as? String
}
func wid(_ el: AXUIElement) -> CGWindowID? {
    var w: CGWindowID = 0
    return _AXUIElementGetWindow(el, &w) == .success && w != 0 ? w : nil
}

// Windows as AX sees them.
var winsRef: CFTypeRef?
AXUIElementCopyAttributeValue(appEl, "AXWindows" as CFString, &winsRef)
let wins = (winsRef as? [AXUIElement]) ?? []
var windowIds = Set<CGWindowID>()
for w in wins {
    let id = wid(w)
    if let id { windowIds.insert(id) }
    print("window wid=\(id.map(String.init) ?? "nil") role=\(str(w, "AXRole") ?? "-") subrole=\(str(w, "AXSubrole") ?? "-") title=\(str(w, "AXTitle") ?? "-")")
}

var counts: [String: Int] = [:]
var destroyedHittingWindow = 0
var destroyedTotal = 0
var titleChangedNonWindow = 0

let cb: AXObserverCallback = { _, el, notif, _ in
    let n = notif as String
    counts[n, default: 0] += 1
    let role = str(el, "AXRole")
    let id = wid(el)
    if n == "AXUIElementDestroyed" {
        destroyedTotal += 1
        if let id, windowIds.contains(id) {
            destroyedHittingWindow += 1
            if destroyedHittingWindow <= 10 {
                print("DESTROYED element role=\(role ?? "nil(gone)") -> resolves to managed window \(id)")
            }
        }
    } else if n == "AXTitleChanged", role != "AXWindow" {
        titleChangedNonWindow += 1
        if titleChangedNonWindow <= 5 {
            print("TITLECHANGED on role=\(role ?? "nil") wid=\(id.map(String.init) ?? "nil") title=\(str(el, "AXTitle") ?? "-")")
        }
    } else if n == "AXMoved" || n == "AXResized", role != "AXWindow" {
        print("\(n) on non-window role=\(role ?? "nil") wid=\(id.map(String.init) ?? "nil")")
    }
}

var obs: AXObserver?
guard AXObserverCreate(pid, cb, &obs) == .success, let obs else { print("observer failed"); exit(1) }
for n in ["AXWindowCreated", "AXUIElementDestroyed", "AXFocusedWindowChanged", "AXMainWindowChanged",
          "AXTitleChanged", "AXMoved", "AXResized"] {
    let e = AXObserverAddNotification(obs, appEl, n as CFString, nil)
    if e != .success { print("add \(n): \(e.rawValue)") }
}
CFRunLoopAddSource(CFRunLoopGetCurrent(), AXObserverGetRunLoopSource(obs), .defaultMode)
print("watching pid \(pid) for \(secs)s ...")
CFRunLoopRunInMode(.defaultMode, secs, false)
print("counts:", counts)
print("AXUIElementDestroyed total=\(destroyedTotal), resolving to a real window id=\(destroyedHittingWindow)")
print("AXTitleChanged on non-window elements=\(titleChangedNonWindow)")
