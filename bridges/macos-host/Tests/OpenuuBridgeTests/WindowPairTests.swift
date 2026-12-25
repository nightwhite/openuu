import CoreGraphics
import Foundation
import os
import Testing
@testable import OpenuuBridgeCore
@testable import OpenuuSystem

@Suite struct WindowPairTests {
    private let first = PairWindowSpec(pid: 10, windowID: 12, width: 500, height: 800)
    private let second = PairWindowSpec(pid: 10, windowID: 13, width: 600, height: 400)

    @Test func requiresExactlyTwoDistinctWindowsAndExplicitDisplay() throws {
        let pair = try WindowPair(displayID: 7, windows: [first, second])
        #expect(pair.windows == [first, second])
        for id: UInt32? in [nil, 0] {
            #expect(throws: WindowPairError.unavailableVirtualDisplay) {
                try WindowPair(displayID: id, windows: [first, second])
            }
        }
        let invalid = PairWindowSpec(pid: 0, windowID: 14, width: 1, height: 1)
        let empty = PairWindowSpec(pid: 10, windowID: 15, width: -1, height: 0)
        for specs in [[], [first], [first, first], [first, second, second], [invalid, first], [first, empty]] {
            #expect(throws: WindowPairError.invalidWindowPair) {
                try WindowPair(displayID: 7, windows: specs)
            }
        }
    }

    @Test func targetAndFocusRequireBothIdentifiers() throws {
        let pair = try WindowPair(displayID: 7, windows: [first, second])
        #expect(try pair.target(pid: 10, windowID: 13) == second)
        #expect(!first.matches(pid: 10, windowID: second.windowID))
        #expect(!first.matches(pid: nil, windowID: first.windowID))
        #expect(throws: WindowPairError.inactiveTarget) { try pair.target(pid: 11, windowID: 12) }
        #expect(throws: WindowPairError.inactiveTarget) { try pair.target(pid: 10, windowID: 14) }
    }

    @Test @MainActor func unownedDisplayAndInactiveInputFailBeforeSystemAccess() async {
        // The display registry is empty. Both requests must fail before any screen or AX lookup.
        let session = MediaSession(
            displays: VirtualDisplayManager(helperURL: URL(fileURLWithPath: "/unused")),
            windows: AXWindowManager(), injector: InputInjector(),
            onVideoFrame: { _, _, _ in Issue.record("unexpected frame") },
            onAudioPcm: { _, _ in Issue.record("unexpected audio") },
            onError: { _ in Issue.record("unexpected media callback") }
        )
        await #expect(throws: WindowPairError.unavailableVirtualDisplay) {
            try await session.startWindowPair(displayID: 7, windows: [first, second])
        }
        #expect(session.pairDisplayID == nil)
        #expect(!session.desktopCaptureActive)
        await #expect(throws: WindowPairError.inactiveTarget) {
            try await session.pairInput(pid: first.pid, windowID: first.windowID, action: .text("组字"))
        }
    }

    @Test func clipsLogicalSizeAndUsesAcceptedHiDPIBounds() throws {
        let workspace = CGRect(x: -550, y: -200, width: 550, height: 720)
        #expect(first.placement(in: workspace) == CGRect(x: -550, y: -200, width: 500, height: 720))
        #expect(second.placement(in: workspace) == CGRect(x: -550, y: -200, width: 550, height: 400))
        let actual = CGRect(x: -550, y: -200, width: 517, height: 703)
        let retina = try WindowPair.pixels(for: actual, scale: 2)
        #expect(retina.width == 1034 && retina.height == 1406)
        let normal = try WindowPair.pixels(for: actual, scale: 1)
        #expect(normal.width == 516 && normal.height == 702)
        #expect(throws: WindowPairError.invalidCaptureSize) { try WindowPair.pixels(for: actual, scale: .infinity) }
        #expect(throws: WindowPairError.invalidCaptureSize) { try WindowPair.pixels(for: .zero, scale: 2) }
    }

    @Test func mapsNormalizedTapsInsideActualFrame() throws {
        let frame = CGRect(x: -600, y: 24, width: 500, height: 700)
        #expect(try WindowPair.point(x: 0, y: 0, in: frame) == frame.origin)
        #expect(try WindowPair.point(x: 0.5, y: 0.5, in: frame) == CGPoint(x: -350, y: 374))
        #expect(try WindowPair.point(x: 1, y: 1, in: frame) == CGPoint(x: -101, y: 723))
        for x in [-0.01, 1.01, Double.nan, Double.infinity] {
            #expect(throws: WindowPairError.invalidAction) { try WindowPair.point(x: x, y: 0, in: frame) }
        }
    }

    @Test func decodesOnlyCompleteActions() throws {
        func decode(_ json: String) throws -> PairAction {
            try JSONDecoder().decode(PairAction.self, from: Data(json.utf8))
        }
        #expect(try decode(#"{"type":"tap","x":0.1,"y":1,"button":"right"}"#) == .tap(x: 0.1, y: 1, button: .right))
        #expect(try decode(#"{"type":"key","key_code":36,"modifiers":1048576}"#) == .key(code: 36, modifiers: 1048576))
        #expect(try decode(#"{"type":"text","text":"组字"}"#) == .text("组字"))
        #expect(try decode(#"{"type":"scroll","dx":-1.5,"dy":4}"#) == .scroll(dx: -1.5, dy: 4))
        for bad in [#"{"type":"tap","x":1.2,"y":0,"button":"left"}"#,
                    #"{"type":"tap","x":0,"y":0,"button":"middle"}"#,
                    #"{"type":"text"}"#, #"{"type":"markedText","text":"拼"}"#,
                    #"{"type":"key","keyCode":36,"modifiers":0}"#,
                    #"{"type":"key","key_code":65536,"modifiers":0}"#, #"{"type":"scroll","dx":1}"#] {
            #expect(throws: (any Error).self) { try decode(bad) }
        }
    }

    @Test func bothIDRsRequiredAndLateFramesCannotEscape() throws {
        let gate = MediaDelivery(pair: true)
        let idr = Data([0, 0, 0, 1, 0x67])
        let delta = Data([0, 0, 0, 1, 0x41])
        let recorded = OSAllocatedUnfairLock(initialState: [String]())
        var events: [String] { recorded.withLock { $0 } }
        func frame(_ track: MediaDelivery.Track, _ data: Data) {
            gate.video(track, data: data) { recorded.withLock { $0.append(track.rawValue) } }
        }
        frame(.primary, idr)
        frame(.primary, idr)
        frame(.secondary, delta)
        #expect(try !gate.activateIfReady())
        frame(.secondary, idr)
        #expect(try gate.activateIfReady())
        frame(.primary, delta)
        #expect(events.isEmpty)
        frame(.primary, idr)
        frame(.secondary, idr)
        gate.close()
        frame(.primary, idr)
        frame(.secondary, delta)
        #expect(!gate.isActive)
        #expect(events == ["video_frame", "video_frame_secondary"])
    }

    @Test func failureBeforeReadyAndRetiredDesktopAreSilent() throws {
        let gate = MediaDelivery(pair: true)
        gate.close(error: WindowPairError.invalidCaptureSize) { Issue.record("reported before readiness") }
        #expect(throws: WindowPairError.invalidCaptureSize) { try gate.activateIfReady() }
        let desktop = MediaDelivery(pair: false)
        #expect(desktop.isActive)
        desktop.close()
        desktop.sendIfActive { Issue.record("late audio") }
        desktop.video(.primary, data: Data([1])) { Issue.record("late desktop video") }
    }
}
