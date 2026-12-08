import AppKit
@_silgen_name("SLSMainConnectionID") func SLSMainConnectionID() -> Int32
@_silgen_name("SLSCopyManagedDisplaySpaces") func SLSCopyManagedDisplaySpaces(_ c: Int32) -> CFArray?

let d = SLSCopyManagedDisplaySpaces(SLSMainConnectionID()) as! [[String: Any]]
for disp in d {
    print("display", disp["Display Identifier"] ?? "?", "current",
          (disp["Current Space"] as? [String: Any])?["ManagedSpaceID"] ?? "?")
    for s in (disp["Spaces"] as? [[String: Any]]) ?? [] {
        print("  space", s["ManagedSpaceID"] ?? "?", "type", s["type"] ?? "?",
              "keys", s.keys.sorted().joined(separator: ","))
    }
}

print("--- AX windows")
for app in NSWorkspace.shared.runningApplications where app.activationPolicy == .regular {
    let el = AXUIElementCreateApplication(app.processIdentifier)
    var v: CFTypeRef?
    AXUIElementCopyAttributeValue(el, "AXWindows" as CFString, &v)
    for w in (v as? [AXUIElement]) ?? [] {
        var fs: CFTypeRef?; AXUIElementCopyAttributeValue(w, "AXFullScreen" as CFString, &fs)
        var t: CFTypeRef?; AXUIElementCopyAttributeValue(w, "AXTitle" as CFString, &t)
        var m: CFTypeRef?; AXUIElementCopyAttributeValue(w, "AXMinimized" as CFString, &m)
        var sr: CFTypeRef?; AXUIElementCopyAttributeValue(w, "AXSubrole" as CFString, &sr)
        print(app.localizedName ?? "?", "hidden=\(app.isHidden)", "fullscreen=\(fs as? Bool ?? false)",
              "min=\(m as? Bool ?? false)", "subrole=\(sr as? String ?? "-")", (t as? String ?? "").prefix(40))
    }
}
