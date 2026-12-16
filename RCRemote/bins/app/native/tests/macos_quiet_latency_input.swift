import AppKit
import CoreGraphics
import Foundation
import QuartzCore

final class QuietPanel: NSPanel {
    override var canBecomeKey: Bool { false }
    override var canBecomeMain: Bool { false }
}

@MainActor final class QuietScene {
    let panel: QuietPanel
    private let marker = CALayer()
    private let animation = CALayer()
    private let width: CGFloat = 320
    private let height: CGFloat = 208
    private var right = true
    private var frame = 0

    init(screen: NSScreen) {
        let visible = screen.visibleFrame
        let target = CGRect(x: visible.maxX - width - 8, y: visible.minY + 8, width: width, height: height)
        panel = QuietPanel(contentRect: target, styleMask: [.borderless, .nonactivatingPanel],
                           backing: .buffered, defer: false, screen: screen)
        panel.level = NSWindow.Level(rawValue: Int(CGWindowLevelForKey(.desktopWindow)) + 1)
        panel.ignoresMouseEvents = true
        panel.hidesOnDeactivate = false
        panel.hasShadow = false
        panel.isReleasedWhenClosed = false

        let view = NSView(frame: CGRect(x: 0, y: 0, width: width, height: height))
        let canvas = CALayer()
        view.layer = canvas
        view.wantsLayer = true
        panel.contentView = view

        canvas.backgroundColor = CGColor(gray: 0.86, alpha: 1)
        marker.frame = CGRect(x: 54, y: 60, width: 212, height: 93)
        marker.backgroundColor = CGColor(red: 0.04, green: 0.76, blue: 0.18, alpha: 1)
        animation.frame = CGRect(x: 10, y: 14, width: 31, height: 9)
        animation.backgroundColor = CGColor(red: 0.2, green: 0.3, blue: 0.7, alpha: 1)
        canvas.addSublayer(marker)
        canvas.addSublayer(animation)
        panel.orderBack(nil)
    }

    func clickThroughPixel(on screen: NSScreen) -> (Int, Int) {
        let x = panel.frame.minX + marker.frame.midX - screen.frame.minX
        let y = screen.frame.maxY - panel.frame.minY - marker.frame.midY
        return (Int(1920 * x / screen.frame.width), Int(1246 * y / screen.frame.height))
    }

    func show(right newValue: Bool) {
        guard newValue != right else { return }
        right = newValue
        let began = mach_absolute_time()
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        marker.backgroundColor = right ? CGColor(red: 0.04, green: 0.76, blue: 0.18, alpha: 1)
                                       : CGColor(red: 0.76, green: 0.05, blue: 0.11, alpha: 1)
        CATransaction.commit()
        CATransaction.flush()
        print("commit right=\(right) begin_ticks=\(began) done_ticks=\(mach_absolute_time())")
        fflush(stdout)
    }

    func step() {
        frame += 1
        CATransaction.begin()
        CATransaction.setDisableActions(true)
        var rect = animation.frame
        rect.origin.x = CGFloat(9 + (frame * 11) % 275)
        animation.frame = rect
        CATransaction.commit()
        CATransaction.flush()
    }
}

@main struct QuietFixture {
    @MainActor static func main() async {
        guard CGDisplayIsAsleep(CGMainDisplayID()) == 0,
              let screen = NSScreen.screens.first else { return }
        let app = NSApplication.shared
        app.setActivationPolicy(.accessory)
        let before = NSWorkspace.shared.frontmostApplication?.processIdentifier
        let scene = QuietScene(screen: screen)
        defer {
            print("foreground_same=\(before == NSWorkspace.shared.frontmostApplication?.processIdentifier)")
            fflush(stdout)
            scene.panel.orderOut(nil)
            scene.panel.close()
        }
        try? await Task.sleep(for: .milliseconds(220))
        let (x, y) = scene.clickThroughPixel(on: screen)
        print("ready \(scene.panel.windowNumber) \(x) \(y)")
        fflush(stdout)

        let animation = Task { @MainActor in
            while !Task.isCancelled {
                try? await Task.sleep(for: .milliseconds(17))
                if !Task.isCancelled { scene.step() }
            }
        }
        await Task.detached {
            while let line = readLine() {
                if line == "left" || line == "right" {
                    await scene.show(right: line == "right")
                }
            }
        }.value
        animation.cancel()
    }
}
