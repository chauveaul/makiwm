// Does AXUIElementSetMessagingTimeout(systemWide, t) cap calls on other elements (app elements
// and elements returned from queries)? Times AXWindows on apps that don't answer.
import AppKit

func timeWindows(_ label: String) {
    for app in NSWorkspace.shared.runningApplications where app.activationPolicy == .regular {
        let el = AXUIElementCreateApplication(app.processIdentifier)
        let t0 = Date()
        var v: CFTypeRef?
        let err = AXUIElementCopyAttributeValue(el, "AXWindows" as CFString, &v)
        let ms = Date().timeIntervalSince(t0) * 1000
        if ms > 50 {
            print(String(format: "%@ %-12@ %7.1f ms err=%d", label, (app.localizedName ?? "?") as NSString, ms, err.rawValue))
        }
    }
}

let arg = CommandLine.arguments.count > 1 ? Float(CommandLine.arguments[1])! : 0
if arg > 0 {
    print("global timeout", arg, "->", AXUIElementSetMessagingTimeout(AXUIElementCreateSystemWide(), arg).rawValue)
}
timeWindows(arg > 0 ? "global" : "default")
