import AppKit
import CoreGraphics
import Foundation
import os
import RSDeskBridgeCore
import RSDeskSystem

private struct BridgeRequest: Decodable {
    let id: UInt64
    let op: String
    let displayID: UInt32?
    let name: String?
    let modes: [DisplayModeSpec]?
    let targetWidth: Int?
    let targetHeight: Int?
    let maxPixelsWide: UInt32?
    let maxPixelsHigh: UInt32?
    let pid: Int32?
    let windowID: UInt32?
    let bottomSafeInset: Double?
    let fontSteps: Int?
    let restoreWindow: WindowRestoreSpec?
    let savedMode: SavedModePayload?
    let x: Double?
    let y: Double?
    let dx: Double?
    let dy: Double?
    let precise: Bool?
    let button: BridgeMouseButton?
    let down: Bool?
    let keyCode: UInt16?
    let modifiers: UInt64?
    let text: String?
    let encodeWidth: Int?
    let encodeHeight: Int?
    let bitrateBps: Int?
}

private struct DisplayRectPayload: Encodable {
    let x: Double
    let y: Double
    let width: Double
    let height: Double
}

private struct BridgeResponse<T: Encodable>: Encodable {
    let id: UInt64
    let ok: Bool
    let data: T?
    let error: String?
}

private let stdoutLock = OSAllocatedUnfairLock()

private func writeJsonLine<T: Encodable>(_ value: T, to handle: FileHandle = .standardOutput) {
    if var data = try? JSONEncoder().encode(value) {
        data.append(0x0A)
        let line = data
        stdoutLock.withLock {
            try? handle.write(contentsOf: line)
        }
    }
}

let args = Array(CommandLine.arguments.dropFirst())

if args.contains("--check-permissions") {
    let status = SecurityAndPermissions.checkStatus()
    writeJsonLine(status)
    exit(0)
}

if args.contains("--encode-selftest") {
    do {
        let bytes = try VideoToolboxH264Encoder.runHardwareSelfTest()
        print("hardware=true codec=H264 annex_b_bytes=\(bytes)")
        exit(0)
    } catch {
        FileHandle.standardError.write(Data("selftest failed: \(error)\n".utf8))
        exit(1)
    }
}

let helperIdx = args.firstIndex(of: "--helper")
let helperPath = helperIdx.flatMap { idx in args.indices.contains(idx + 1) ? args[idx + 1] : nil }
    ?? CommandLine.arguments[0].replacingOccurrences(of: "rsdesk-bridge-host", with: "rsdesk-helper")
let helperURL = URL(fileURLWithPath: helperPath)

let vdm = await MainActor.run { VirtualDisplayManager(helperURL: helperURL) }
let axm = await MainActor.run { AXWindowManager() }
let injector = await MainActor.run { InputInjector() }
let media = MediaBridge(
    onVideoFrame: { data, ptsMicros in
        let payload: [String: String] = [
            "event": "video_frame",
            "pts_us": String(ptsMicros),
            "h264_b64": data.base64EncodedString(),
        ]
        writeJsonLine(payload)
    },
    onAudioPcm: { data, ptsMicros in
        let payload: [String: String] = [
            "event": "audio_opus",
            "pts_us": String(ptsMicros),
            "opus_b64": data.base64EncodedString(),
        ]
        writeJsonLine(payload)
    },
    onError: { err in
        let payload: [String: String] = [
            "event": "media_error",
            "error": "\(err)",
        ]
        writeJsonLine(payload)
    }
)

let decoder = JSONDecoder()
while let line = readLine(strippingNewline: true) {
    guard !line.isEmpty,
          let data = line.data(using: .utf8),
          let req = try? decoder.decode(BridgeRequest.self, from: data)
    else { continue }

    switch req.op {
    case "check_permissions":
        let status = SecurityAndPermissions.checkStatus()
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: status, error: nil))
    case "list_display_modes":
        let modes = DisplayModeNative.onlineDisplayIDs().compactMap { DisplayModeNative.currentPayload(for: $0) }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: modes, error: nil))
    case "display_bounds":
        let rect = CGDisplayBounds(DisplayIDResolver.resolve(req.displayID, mainDisplayID: CGMainDisplayID()))
        let payload = DisplayRectPayload(
            x: Double(rect.origin.x),
            y: Double(rect.origin.y),
            width: Double(rect.size.width),
            height: Double(rect.size.height)
        )
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: payload, error: nil))
    case "list_windows":
        let list = await MainActor.run { axm.listWindows(virtualDisplayID: req.displayID) }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: list, error: nil))
    case "create_virtual_display":
        do {
            let did = try await vdm.createDisplay(
                name: req.name ?? "RSDesk Virtual",
                modesDescending: req.modes ?? [],
                targetWidth: req.targetWidth ?? 540,
                targetHeight: req.targetHeight ?? 950,
                maxPixelsWide: req.maxPixelsWide ?? 2160,
                maxPixelsHigh: req.maxPixelsHigh ?? 4320
            )
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: did, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<UInt32>(id: req.id, ok: false, data: nil, error: "\(error)"))
        }
    case "reshape_virtual_display":
        let ok = await vdm.reshapeDisplay(
            req.displayID ?? 0,
            modesDescending: req.modes ?? [],
            targetWidth: req.targetWidth ?? 540,
            targetHeight: req.targetHeight ?? 950
        )
        writeJsonLine(BridgeResponse(id: req.id, ok: ok, data: ok, error: ok ? nil : "reshape failed"))
    case "retire_virtual_display":
        let ok = await vdm.retireDisplay(req.displayID ?? 0)
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: ok, error: nil))
    case "restore_display_mode":
        if let saved = req.savedMode {
            let ok = await vdm.restorePhysicalDisplayMode(saved)
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: ok, error: nil))
        } else {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "missing savedMode"))
        }
    case "move_window":
        let moveOk: Bool = await MainActor.run {
            axm.moveAndFillWindow(
                pid: req.pid ?? 0,
                windowID: req.windowID ?? 0,
                displayID: DisplayIDResolver.resolve(req.displayID, mainDisplayID: CGMainDisplayID()),
                bottomSafeInset: CGFloat(req.bottomSafeInset ?? 0),
                fontSteps: req.fontSteps ?? 0
            )
        }
        writeJsonLine(BridgeResponse(id: req.id, ok: moveOk, data: moveOk, error: moveOk ? nil : "move window failed"))
    case "undo_font":
        await MainActor.run {
            axm.sendFontDelta(pid: req.pid ?? 0, windowID: req.windowID, steps: req.fontSteps ?? 0)
        }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
    case "restore_window":
        if let spec = req.restoreWindow {
            let restoreOk: Bool = await MainActor.run { axm.restoreWindow(spec) }
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: restoreOk, error: nil))
        } else {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "missing restoreWindow"))
        }
    case "start_media":
        do {
            try await media.start(
                displayID: DisplayIDResolver.resolve(req.displayID, mainDisplayID: CGMainDisplayID()),
                encodeWidth: req.encodeWidth ?? 960,
                encodeHeight: req.encodeHeight ?? 540,
                bitrateBps: req.bitrateBps ?? 4_000_000
            )
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "\(error)"))
        }
    case "reconfigure_media":
        do {
            try await media.reconfigure(
                displayID: DisplayIDResolver.resolve(req.displayID, mainDisplayID: CGMainDisplayID()),
                encodeWidth: req.encodeWidth ?? 960,
                encodeHeight: req.encodeHeight ?? 540,
                bitrateBps: req.bitrateBps ?? 4_000_000
            )
            writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
        } catch {
            writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "\(error)"))
        }
    case "stop_media":
        await media.stop()
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
    case "inject_move":
        await MainActor.run { injector.move(to: CGPoint(x: req.x ?? 0, y: req.y ?? 0)) }
    case "inject_button":
        await MainActor.run {
            injector.mouseButton(
                req.button ?? .left,
                down: req.down ?? true,
                at: CGPoint(x: req.x ?? 0, y: req.y ?? 0)
            )
        }
    case "inject_wheel":
        await MainActor.run {
            injector.scroll(dx: req.dx ?? 0, dy: req.dy ?? 0, precise: req.precise ?? true)
        }
    case "inject_key":
        await MainActor.run {
            injector.key(keyCode: req.keyCode ?? 0, modifiers: req.modifiers ?? 0, down: req.down ?? false)
        }
    case "inject_text":
        await MainActor.run { injector.commitUnicodeText(req.text ?? "") }
    case "set_clipboard":
        let text = req.text ?? ""
        await MainActor.run {
            NSPasteboard.general.clearContents()
            NSPasteboard.general.setString(text, forType: .string)
        }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
    case "get_clipboard":
        let text = await MainActor.run { NSPasteboard.general.string(forType: .string) ?? "" }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: text, error: nil))
    case "release_all_input":
        await MainActor.run { injector.releaseAll() }
    case "release_stuck_inputs":
        await MainActor.run { injector.releaseAllModifiersAndMouseAtStartup() }
        writeJsonLine(BridgeResponse(id: req.id, ok: true, data: true, error: nil))
    default:
        writeJsonLine(BridgeResponse<Bool>(id: req.id, ok: false, data: nil, error: "unknown op"))
    }
}
