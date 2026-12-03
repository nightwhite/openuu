import Foundation
import RSDeskBridgeCore
import RSDeskSystem

let args = Array(CommandLine.arguments.dropFirst())
guard let cmd = HelperCommand.parse(arguments: args) else {
    FileHandle.standardError.write(Data("usage: rsdesk-helper --set-mode <displayID> <w> <h> <hiDPI> | --restore-mode <json>\n".utf8))
    exit(2)
}

let rc = DisplayModeNative.apply(cmd)
exit(rc)
