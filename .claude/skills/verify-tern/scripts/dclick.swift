import CoreGraphics
import Foundation

// dclick <x> <y> [count]: `count` down/up pairs at one point, numbered 1...count
// through kCGMouseEventClickState so apps see a real double or triple click.
let args = CommandLine.arguments
let p = CGPoint(x: Double(args[1])!, y: Double(args[2])!)
let count = args.count > 3 ? Int(args[3])! : 2
for state in 1...count {
  for t in [CGEventType.leftMouseDown, .leftMouseUp] {
    let e = CGEvent(mouseEventSource: nil, mouseType: t, mouseCursorPosition: p, mouseButton: .left)!
    e.setIntegerValueField(.mouseEventClickState, value: Int64(state))
    e.post(tap: .cghidEventTap)
    usleep(40000)
  }
}
