import AppKit
import QuartzCore

final class MotionView: NSView {
    var dense = false
    let pattern = CALayer()
    let label = CATextLayer()

    override func makeBackingLayer() -> CALayer {
        let root = CALayer()
        root.backgroundColor = NSColor(srgbRed: 0.13, green: 0.17, blue: 0.22, alpha: 1).cgColor
        let (rows, columns, stepX, stepY) = dense ? (32, 48, 32, 28) : (4, 8, 166, 150)
        for row in 0..<rows {
            for column in 0..<columns {
                let tile = CALayer()
                tile.frame = CGRect(x: column * stepX, y: row * stepY, width: stepX - 6, height: stepY - 6)
                let hue = dense ? CGFloat((row * 53 + column * 71) % 89) / 89 : CGFloat(row * 8 + column) / 32
                tile.backgroundColor = NSColor(hue: hue, saturation: 0.5, brightness: 0.7, alpha: 1).cgColor
                pattern.addSublayer(tile)
            }
        }
        root.addSublayer(pattern)
        label.string = "RCRemote  •  Mac loopback"
        label.fontSize = 42
        label.contentsScale = 2
        label.foregroundColor = NSColor.white.cgColor
        label.frame = CGRect(x: 30, y: 40, width: 850, height: 65)
        root.addSublayer(label)
        return root
    }

    func step(_ frame: Int) {
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        pattern.position = CGPoint(x: frame % 150, y: 125 + (frame * 2) % 100)
        CATransaction.commit()
    }
}

let flag = CommandLine.arguments[1]
let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let rect = NSScreen.main!.frame
let window = NSWindow(contentRect: rect, styleMask: .borderless, backing: .buffered, defer: false)
window.level = .statusBar
window.hasShadow = false
window.ignoresMouseEvents = true
window.collectionBehavior = [.canJoinAllSpaces, .stationary]
let content = MotionView(frame: rect)
content.dense = CommandLine.arguments.dropFirst(2).contains("--dense")
content.wantsLayer = true
window.contentView = content
window.orderFrontRegardless()
var frame = 0
let timer = Timer(timeInterval: 1.0 / 60, repeats: true) { _ in
    if FileManager.default.fileExists(atPath: flag) {
        frame += 1
        content.step(frame)
    }
}
RunLoop.main.add(timer, forMode: .common)
app.run()
