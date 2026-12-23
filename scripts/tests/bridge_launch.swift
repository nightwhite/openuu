import AppKit
import Foundation

// Exercise the packaged bridge's normal IPC entry point. CLI self-tests exit
// before starting AppKit, so they cannot catch a second, bouncing Dock icon.
let bridge = Process()
let executable = URL(fileURLWithPath: CommandLine.arguments[1]).resolvingSymlinksInPath()
let input = Pipe(), output = Pipe()
bridge.executableURL = executable
bridge.standardInput = input
bridge.standardOutput = output
try bridge.run()
try input.fileHandleForWriting.write(contentsOf: Data("{\"id\":1,\"op\":\"media_stats\"}\n".utf8))

let deadline = ContinuousClock.now + .seconds(8)
var ready = false
while bridge.isRunning && ContinuousClock.now < deadline {
    RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.05))
    if let app = NSRunningApplication(processIdentifier: bridge.processIdentifier),
       app.executableURL?.resolvingSymlinksInPath() == executable,
       app.isFinishedLaunching, app.activationPolicy == .accessory, !app.isActive {
        ready = true
        break
    }
}
try input.fileHandleForWriting.close()
let shutdown = ContinuousClock.now + .seconds(5)
while bridge.isRunning && ContinuousClock.now < shutdown {
    RunLoop.current.run(until: Date(timeIntervalSinceNow: 0.05))
}
guard !bridge.isRunning else {
    bridge.terminate()
    print("Bridge failed to exit on IPC EOF")
    exit(1)
}
guard ready, bridge.terminationStatus == 0 else {
    print("Bridge must finish launching as an inactive accessory and exit cleanly")
    exit(1)
}
let reply = try JSONSerialization.jsonObject(with: output.fileHandleForReading.readDataToEndOfFile())
guard let response = reply as? [String: Any], response["id"] as? Int == 1,
      response["ok"] as? Bool == true, let stats = response["data"] as? [String: Any],
      stats["capturedFrames"] as? Int == 0 else {
    print("Expected one idle media_stats reply without capturing the screen")
    exit(1)
}
print("Bridge finished launching without a Dock icon, answered IPC and exited on EOF")
