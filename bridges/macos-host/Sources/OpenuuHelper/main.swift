import Foundation
import OpenuuBridgeCore
import OpenuuSystem

let args = Array(CommandLine.arguments.dropFirst())
guard let cmd = HelperCommand.parse(arguments: args) else {
    FileHandle.standardError.write(Data("usage: openuu-helper --set-mode <displayID> <w> <h> <hiDPI> | --restore-mode <json>\n".utf8))
    exit(2)
}

let rc = DisplayModeNative.apply(cmd)
if rc != 0 {
    NSLog("openuu-helper: display mode change failed with code \(rc)")
}
exit(rc)
