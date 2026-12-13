import AppKit

// Keyboard trials use the same two images as the pointer trials, but
// ignore pointer movement so background traffic cannot satisfy a keypress.
let keyboard = CommandLine.arguments.contains("--keyboard")

final class ResponseWindow: NSWindow {
    override var canBecomeKey: Bool { keyboard }
    override func resignKey() {
        super.resignKey()
        if keyboard { NSApp.terminate(nil) }
    }
}

final class PointerResponse: NSView {
    private var rightSide = false
    private var pointerTracking: NSTrackingArea?
    private var changedAt: UInt64?

    override var acceptsFirstResponder: Bool { keyboard }

    override func keyDown(with event: NSEvent) {
        guard keyboard, !event.isARepeat, window?.isKeyWindow == true else { return }
        switch event.keyCode {
        case 0x7b: setSide(false)
        case 0x7c: setSide(true)
        default: break
        }
    }

    override func updateTrackingAreas() {
        super.updateTrackingAreas()
        guard !keyboard else { return }
        if let pointerTracking { removeTrackingArea(pointerTracking) }
        let area = NSTrackingArea(
            rect: bounds,
            options: [.activeAlways, .inVisibleRect, .mouseMoved, .mouseEnteredAndExited],
            owner: self,
            userInfo: nil
        )
        pointerTracking = area
        addTrackingArea(area)
    }

    override func mouseEntered(with event: NSEvent) {
        mouseMoved(with: event)
    }

    override func mouseMoved(with event: NSEvent) {
        guard !keyboard else { return }
        let position = convert(event.locationInWindow, from: nil)
        setSide(position.x >= bounds.midX)
    }

    private func setSide(_ right: Bool) {
        guard right != rightSide else { return }
        changedAt = mach_absolute_time()
        rightSide = right
        needsDisplay = true
    }

    override func draw(_ dirtyRect: NSRect) {
        let color = rightSide
            ? NSColor(srgbRed: 0.05, green: 0.82, blue: 0.14, alpha: 1)
            : NSColor(srgbRed: 0.82, green: 0.05, blue: 0.14, alpha: 1)
        color.setFill()
        dirtyRect.fill()
        if let changedAt {
            let line = "fixture right=\(rightSide) app_ticks=\(changedAt) draw_ticks=\(mach_absolute_time())\n"
            FileHandle.standardError.write(Data(line.utf8))
            self.changedAt = nil
        }
    }
}

let app = NSApplication.shared
app.setActivationPolicy(.accessory)
let rect = NSScreen.main!.frame
let window = ResponseWindow(contentRect: rect, styleMask: .borderless, backing: .buffered, defer: false)
window.level = .statusBar
window.hasShadow = false
window.collectionBehavior = [.canJoinAllSpaces, .stationary]
window.contentView = PointerResponse(frame: rect)
if keyboard {
    app.activate(ignoringOtherApps: true)
    window.makeKeyAndOrderFront(nil)
    window.makeFirstResponder(window.contentView)
    Timer.scheduledTimer(withTimeInterval: 0.02, repeats: true) { timer in
        guard app.isActive, window.isKeyWindow, window.firstResponder === window.contentView else { return }
        timer.invalidate()
        FileHandle.standardOutput.write(Data("ready\n".utf8))
    }
} else {
    window.orderFrontRegardless()
}
app.run()
