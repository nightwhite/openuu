import AppKit
import AVFoundation
import CoreMedia
import Foundation
import LocalAuthentication
import OpenuuMacCore

@MainActor
public final class NativeH264DisplayView: NSView {
    public let displayLayer = AVSampleBufferDisplayLayer()

    public override init(frame frameRect: NSRect) {
        super.init(frame: frameRect)
        wantsLayer = true
        layer?.backgroundColor = CGColor(red: 0.071, green: 0.082, blue: 0.122, alpha: 1.0)
        displayLayer.videoGravity = .resizeAspect
        layer?.addSublayer(displayLayer)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) {
        fatalError("init(coder:) has not been implemented")
    }

    public override func layout() {
        super.layout()
        displayLayer.frame = bounds
    }

    public func enqueue(_ sampleBuffer: CMSampleBuffer) {
        if displayLayer.status == .failed {
            displayLayer.flush()
        }
        displayLayer.sampleBufferRenderer.enqueue(sampleBuffer)
    }
}

@MainActor
public final class ShortcutInterceptor {
    private var monitor: Any?
    public var passthroughEnabled = true

    public init() {}

    public func start(
        viewerWindow: NSWindow,
        onForwardedKey: @escaping @MainActor (UInt16, UInt64, Bool) -> Void
    ) {
        stop()
        monitor = NSEvent.addLocalMonitorForEvents(matching: [.keyDown, .keyUp]) { [weak self, weak viewerWindow] event in
            guard let self, let viewerWindow else { return event }
            let cmdHeld = event.modifierFlags.contains(.command)
            let isKey = viewerWindow.isKeyWindow
            if ShortcutPassthroughFilter.shouldForwardSystemShortcut(
                keyCode: event.keyCode,
                commandHeld: cmdHeld,
                viewerIsKeyWindow: isKey,
                passthroughEnabled: self.passthroughEnabled
            ) {
                let down = event.type == .keyDown
                onForwardedKey(event.keyCode, UInt64(event.modifierFlags.rawValue), down)
                return nil
            }
            return event
        }
    }

    public func stop() {
        if let monitor {
            NSEvent.removeMonitor(monitor)
            self.monitor = nil
        }
    }
}

public enum MacOwnerBiometrics {
    public static func authorize(reason: String) async -> Bool {
        let ctx = LAContext()
        var err: NSError?
        guard ctx.canEvaluatePolicy(.deviceOwnerAuthentication, error: &err) else {
            return false
        }
        return await withCheckedContinuation { cont in
            ctx.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { ok, _ in
                cont.resume(returning: ok)
            }
        }
    }
}
