// Throwaway accessory app (not a "regular" app, so makiwm ignores it): one invisible window
// whose content view adds and removes a button every 200 ms, like a web page churning its
// accessibility tree. Prints its window number and exits after N seconds.
import AppKit

let secs = CommandLine.arguments.count > 1 ? Double(CommandLine.arguments[1])! : 8
let app = NSApplication.shared
app.setActivationPolicy(.accessory)

let win = NSWindow(contentRect: NSRect(x: 40, y: 40, width: 300, height: 200),
                   styleMask: [.titled, .resizable], backing: .buffered, defer: false)
win.title = "churn"
win.alphaValue = 0
win.ignoresMouseEvents = true
win.orderFrontRegardless()
print("pid=\(ProcessInfo.processInfo.processIdentifier) wid=\(win.windowNumber)")
fflush(stdout)

var button: NSButton?
Timer.scheduledTimer(withTimeInterval: 0.2, repeats: true) { _ in
    if let b = button {
        b.removeFromSuperview()
        button = nil
    } else {
        let b = NSButton(title: "x", target: nil, action: nil)
        b.frame = NSRect(x: 10, y: 10, width: 60, height: 30)
        win.contentView?.addSubview(b)
        button = b
    }
}
Timer.scheduledTimer(withTimeInterval: secs, repeats: false) { _ in exit(0) }
app.run()
