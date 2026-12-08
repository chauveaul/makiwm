// For every normal-layer window of a regular app: its bounds, on-screen flag and Spaces,
// next to the Spaces the displays currently show.
import AppKit

@_silgen_name("SLSMainConnectionID") func SLSMainConnectionID() -> Int32
@_silgen_name("SLSCopySpacesForWindows") func SLSCopySpacesForWindows(_ c: Int32, _ mask: Int32, _ wids: CFArray) -> CFArray?
@_silgen_name("SLSCopyManagedDisplaySpaces") func SLSCopyManagedDisplaySpaces(_ c: Int32) -> CFArray?

let conn = SLSMainConnectionID()
var current = Set<UInt64>()
var all: [UInt64] = []
if let displays = SLSCopyManagedDisplaySpaces(conn) as? [[String: Any]] {
    for d in displays {
        if let cur = d["Current Space"] as? [String: Any], let id = cur["ManagedSpaceID"] as? Int { current.insert(UInt64(id)) }
        for s in (d["Spaces"] as? [[String: Any]]) ?? [] {
            if let id = s["ManagedSpaceID"] as? Int { all.append(UInt64(id)) }
        }
    }
}
print("spaces:", all, "current:", current.sorted())

let regular = Set(NSWorkspace.shared.runningApplications.filter { $0.activationPolicy == .regular }.map { $0.processIdentifier })
let list = CGWindowListCopyWindowInfo([.optionAll], kCGNullWindowID) as! [[String: Any]]
for info in list {
    guard (info[kCGWindowLayer as String] as? Int) == 0,
          let pid = info[kCGWindowOwnerPID as String] as? Int32, regular.contains(pid),
          let wid = info[kCGWindowNumber as String] as? Int,
          let b = info[kCGWindowBounds as String] as? [String: Double],
          (b["Width"] ?? 0) >= 100, (b["Height"] ?? 0) >= 100 else { continue }
    let spaces = (SLSCopySpacesForWindows(conn, 0x7, [wid] as CFArray) as? [Int])?.map(UInt64.init) ?? []
    let onScreen = (info[kCGWindowIsOnscreen as String] as? Bool) ?? false
    let other = !spaces.isEmpty && !spaces.contains(where: current.contains)
    let name = info[kCGWindowOwnerName as String] as? String ?? "?"
    print(String(format: "%-7d %-14@ x=%6.0f y=%6.0f w=%5.0f h=%5.0f onscreen=%@ spaces=%@ %@",
                 wid, name as NSString, b["X"]!, b["Y"]!, b["Width"]!, b["Height"]!,
                 onScreen ? "Y" : "n", "\(spaces)" as NSString, other ? "<- OTHER SPACE" : ""))
}
