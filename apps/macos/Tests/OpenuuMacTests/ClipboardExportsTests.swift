import AppKit
import Foundation
import OpenuuPasteboard
import Testing
@testable import OpenuuMacKit

// The sync works from its own threads while the main thread draws the remote screen: it never needs it.
@MainActor @Test func theClipboardSyncNeverNeedsTheMainThread() {
    let name = NSPasteboard.Name("dev.openuu.test.\(UUID().uuidString)")
    let board = NSPasteboard(name: name)
    defer { board.releaseGlobally() }
    board.clearContents()
    board.setString("there", forType: .string)
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    defer { try? FileManager.default.removeItem(at: directory) }
    let done = DispatchSemaphore(value: 0)
    Thread.detachNewThread {
        let count = clipboardCount(of: name)
        if let clip = try? clipboardRead(of: name, into: directory) {
            _ = try? clipboardWrite(clip, on: name, expecting: count)
        }
        done.signal()
    }
    // Holds the main thread: a call that waits for it would never finish.
    #expect(done.wait(timeout: .now() + 10) == .success)
}

// The queue is held while macOS asks whether this app may paste, which nobody may answer for long.
@MainActor @Test func aHeldPasteboardQueueHoldsNothingElseUp() throws {
    let queue = DispatchQueue(label: "dev.openuu.test.pasteboard")
    let name = NSPasteboard.Name("dev.openuu.test.\(UUID().uuidString)")
    let board = NSPasteboard(name: name)
    defer { board.releaseGlobally() }
    board.clearContents()
    board.setString("here", forType: .string)
    let directory = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
    let count = Int64(board.changeCount)
    let release = DispatchSemaphore(value: 0)
    queue.async { release.wait() }

    #expect(clipboardCount(of: name, on: queue) == -1)
    #expect(throws: (any Error).self) {
        try clipboardRead(of: name, into: directory, on: queue, within: 0.2)
    }
    #expect(throws: (any Error).self) {
        try clipboardWrite(Clip(files: ["/etc/hosts"]), on: name, expecting: count, queue: queue, within: 0.2)
    }
    release.signal()
    queue.sync {}
    // What was given up on does nothing once its turn comes.
    #expect(board.string(forType: .string) == "here")
    #expect(!FileManager.default.fileExists(atPath: directory.path))
}

// The service key is copied at once or not at all: never minutes later, over what was copied since.
@MainActor @Test func aSecretIsCopiedAtOnceOrNotAtAll() {
    let queue = DispatchQueue(label: "dev.openuu.test.secret")
    let name = NSPasteboard.Name("dev.openuu.test.\(UUID().uuidString)")
    let board = NSPasteboard(name: name)
    defer { board.releaseGlobally() }
    board.clearContents()
    board.setString("here", forType: .string)
    let release = DispatchSemaphore(value: 0)
    queue.async { release.wait() }

    #expect(!copyForAMinute("secret", on: name, queue: queue))
    release.signal()
    queue.sync {}
    #expect(board.string(forType: .string) == "here")
    #expect(copyForAMinute("secret", on: name, queue: queue, keptFor: 0.2))
    #expect(board.string(forType: .string) == "secret")
    Thread.sleep(forTimeInterval: 0.5)
    queue.sync {}
    #expect(board.string(forType: .string) == nil)
}
