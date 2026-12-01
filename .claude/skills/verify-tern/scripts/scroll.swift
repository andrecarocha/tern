// Usage: scroll <x> <y> <dy> [steps]
// Posts a trackpad-like run of pixel scroll events at a global point.
// Negative dy scrolls content up (moves toward the end of the document).
import CoreGraphics
import Foundation

let a = CommandLine.arguments
guard a.count >= 4, let x = Double(a[1]), let y = Double(a[2]), let dy = Int32(a[3]) else {
    FileHandle.standardError.write("usage: scroll x y dy [steps]\n".data(using: .utf8)!)
    exit(2)
}
let steps = a.count > 4 ? max(1, Int32(a[4]) ?? 10) : 10
let point = CGPoint(x: x, y: y)
CGEvent(mouseEventSource: nil, mouseType: .mouseMoved, mouseCursorPosition: point, mouseButton: .left)?.post(tap: .cghidEventTap)
usleep(50_000)
let per = dy / steps
for i in 0..<steps {
    let delta = i == steps - 1 ? dy - per * (steps - 1) : per
    let e = CGEvent(scrollWheelEvent2Source: nil, units: .pixel, wheelCount: 1, wheel1: delta, wheel2: 0, wheel3: 0)
    e?.location = point
    e?.post(tap: .cghidEventTap)
    usleep(16_000)
}
