import AppKit
import Foundation
import OpenuuPasteboard

// The pasteboard of this Mac for the controller's clipboard sync, called from its own threads.

/// The pasteboard is used from one thread at a time, and never the main one, which draws the remote
/// screen: reading what another app or device only promised can take long, and so can the paste prompt.
let pasteboardQueue = DispatchQueue(label: "dev.openuu.pasteboard")

private final class Answer<Value>: @unchecked Sendable {
    var result: Result<Value, Error>?
}

/// Runs `work` on `queue` for a caller that waits `seconds`: nobody is held up for good by what
/// holds the queue, and what has not started by then is not done at all.
func onPasteboard<Value: Sendable>(
    _ queue: DispatchQueue, within seconds: Double, _ work: @escaping @Sendable () throws -> Value
) throws -> Value {
    let deadline = Date() + seconds
    let answer = Answer<Value>()
    let done = DispatchSemaphore(value: 0)
    queue.async {
        answer.result = Result {
            guard Date() < deadline else { throw ClipPasteboardError.tooLate }
            return try work()
        }
        done.signal()
    }
    guard done.wait(timeout: .now() + seconds) == .success, let result = answer.result else {
        throw ClipPasteboardError.tooLate
    }
    return try result.get()
}

/// -1 when it cannot be told now.
func clipboardCount(of name: NSPasteboard.Name, on queue: DispatchQueue = pasteboardQueue) -> Int64 {
    (try? onPasteboard(queue, within: 0.5) { Int64(NSPasteboard(name: name).changeCount) }) ?? -1
}

func clipboardRead(
    of name: NSPasteboard.Name, into directory: URL, on queue: DispatchQueue = pasteboardQueue,
    within seconds: Double = 30
) throws -> Clip? {
    let snapshot = try onPasteboard(queue, within: seconds) {
        try ClipPasteboard.snapshot(of: NSPasteboard(name: name))
    }
    guard let snapshot else { return nil }
    return try ClipPasteboard.store(snapshot, into: directory)
}

/// The change count `clip` leaves, or nil when something was copied since `expected`.
func clipboardWrite(
    _ clip: Clip, on name: NSPasteboard.Name, expecting expected: Int64,
    queue: DispatchQueue = pasteboardQueue, within seconds: Double = 30
) throws -> Int64? {
    let loaded = try ClipPasteboard.load(clip)
    let count = try onPasteboard(queue, within: seconds) {
        try ClipPasteboard.put(clip, loaded: loaded, on: NSPasteboard(name: name), expecting: Int(expected))
    }
    return count.map(Int64.init)
}

@_cdecl("openuu_mac_clipboard_count")
public func openuu_mac_clipboard_count() -> Int64 {
    clipboardCount(of: .general)
}

/// Whether macOS may ask the person before this app gets to read the pasteboard.
@_cdecl("openuu_mac_clipboard_asks")
public func openuu_mac_clipboard_asks() -> Bool {
    (try? onPasteboard(pasteboardQueue, within: 0.5) { ClipPasteboard.asks(.general) }) ?? false
}

/// What is on the pasteboard as JSON, `null` when there is nothing to sync, or nil on failure.
/// The caller frees it with `openuu_mac_string_free`.
@_cdecl("openuu_mac_clipboard_read")
public func openuu_mac_clipboard_read(_ directory: UnsafePointer<CChar>) -> UnsafeMutablePointer<CChar>? {
    let directory = URL(fileURLWithPath: String(cString: directory))
    do {
        guard let clip = try clipboardRead(of: .general, into: directory) else { return strdup("null") }
        return strdup(String(decoding: try JSONEncoder().encode(clip), as: UTF8.self))
    } catch {
        return nil
    }
}

/// Puts the clip of `json` on the pasteboard if its change count is still `expected`. Returns the
/// count it then has, 0 when something was copied since, or -1 on failure.
@_cdecl("openuu_mac_clipboard_write")
public func openuu_mac_clipboard_write(_ json: UnsafePointer<CChar>, _ expected: Int64) -> Int64 {
    do {
        let clip = try JSONDecoder().decode(Clip.self, from: Data(String(cString: json).utf8))
        return try clipboardWrite(clip, on: .general, expecting: expected) ?? 0
    } catch {
        return -1
    }
}

@_cdecl("openuu_mac_string_free")
public func openuu_mac_string_free(_ string: UnsafeMutablePointer<CChar>?) {
    free(string)
}
