import ApplicationServices
import CoreGraphics
import Foundation
import LocalAuthentication
import Security

public struct PermissionStatus: Codable, Equatable, Sendable {
    public let screenRecording: Bool
    public let accessibility: Bool
    public let screenLocked: Bool

    public var allGrantedAndUnlocked: Bool {
        screenRecording && accessibility && !screenLocked
    }
}

public enum SecurityAndPermissions {
    private static let keychainService = "dev.openuu.host.identity"

    public static func checkStatus() -> PermissionStatus {
        let screen = CGPreflightScreenCaptureAccess()
        let ax = AXIsProcessTrusted()
        let locked = isScreenLocked()
        return PermissionStatus(screenRecording: screen, accessibility: ax, screenLocked: locked)
    }

    /// Whether a request is carried out that may be meant for the lock screen alone: the login password, and Return
    /// behind it. On a desktop the one would show and the other go to an app. A key that is down is always let go.
    public static func mayType(onlyLocked: Bool?, down: Bool?, locked: @autoclosure () -> Bool) -> Bool {
        onlyLocked != true || down == false || locked()
    }

    public static func isScreenLocked() -> Bool {
        guard let dict = CGSessionCopyCurrentDictionary() as? [String: Any] else {
            return false
        }
        return (dict["CGSSessionScreenIsLocked"] as? Bool) == true
    }

    public static func saveKeychainSeed(_ seed: Data, account: String) -> OSStatus {
        let baseQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: keychainService,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(baseQuery as CFDictionary)
        var addQuery = baseQuery
        addQuery[kSecValueData as String] = seed
        addQuery[kSecAttrAccessible as String] = kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly
        return SecItemAdd(addQuery as CFDictionary, nil)
    }

    public static func loadKeychainSeed(account: String) -> Data? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: keychainService,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
            kSecMatchLimit as String: kSecMatchLimitOne,
        ]
        var item: CFTypeRef?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        guard status == errSecSuccess else { return nil }
        return item as? Data
    }

    public static func evaluateOwnerBiometrics(reason: String) async -> Bool {
        let context = LAContext()
        var err: NSError?
        guard context.canEvaluatePolicy(.deviceOwnerAuthentication, error: &err) else {
            return false
        }
        return await withCheckedContinuation { continuation in
            context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { ok, _ in
                continuation.resume(returning: ok)
            }
        }
    }
}
