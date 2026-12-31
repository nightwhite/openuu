import Foundation
import Security

// The login passwords of paired Macs, with which this one unlocks them. They are kept in this Mac's
// Keychain and nowhere else: on this device only, never synchronised, readable only while it is
// unlocked. Reading one asks the person nothing; the caller asks before one is saved.

/// The items of the passwords, under a service of their own, so that a test can use another one.
enum UnlockKeychain {
    static let service = "dev.openuu.app.unlock"

    private static func item(_ service: String, _ account: String) -> [String: Any] {
        [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
            kSecAttrSynchronizable as String: false,
        ]
    }

    /// Keeps `secret` for `account`, in place of the one before. An empty one only forgets that.
    static func save(_ secret: String, account: String, service: String) -> Bool {
        let data = Data(secret.utf8)
        guard !data.isEmpty else { return forget(account: account, service: service) }
        let query = item(service, account)
        let updated = SecItemUpdate(query as CFDictionary, [kSecValueData as String: data] as CFDictionary)
        if updated == errSecSuccess { return true }
        guard updated == errSecItemNotFound else { return false }
        var added = query
        added[kSecValueData as String] = data
        added[kSecAttrAccessible as String] = kSecAttrAccessibleWhenUnlockedThisDeviceOnly
        return SecItemAdd(added as CFDictionary, nil) == errSecSuccess
    }

    /// What is kept for `account`, or nil when nothing is or it cannot be read now.
    static func secret(account: String, service: String) -> String? {
        var query = item(service, account)
        query[kSecReturnData as String] = true
        query[kSecMatchLimit as String] = kSecMatchLimitOne
        var found: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &found) == errSecSuccess, let data = found as? Data else {
            return nil
        }
        return String(decoding: data, as: UTF8.self)
    }

    /// Whether something is kept for `account`. Nothing is read.
    static func isSaved(account: String, service: String) -> Bool {
        SecItemCopyMatching(item(service, account) as CFDictionary, nil) == errSecSuccess
    }

    /// Forgets what is kept for `account`. True also when there was nothing.
    static func forget(account: String, service: String) -> Bool {
        let status = SecItemDelete(item(service, account) as CFDictionary)
        return status == errSecSuccess || status == errSecItemNotFound
    }

    /// Forgets every password kept under `service`, as signing out of this Mac does. Each is deleted
    /// by its own account: a delete that names no account may stop at the first item it finds.
    static func forgetAll(service: String) {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecMatchLimit as String: kSecMatchLimitAll,
            kSecReturnAttributes as String: true,
        ]
        var found: CFTypeRef?
        guard SecItemCopyMatching(query as CFDictionary, &found) == errSecSuccess,
              let items = found as? [[String: Any]] else { return }
        for item in items {
            if let account = item[kSecAttrAccount as String] as? String {
                _ = forget(account: account, service: service)
            }
        }
    }
}

/// Keeps `secret` for `account`, in place of the one before; an empty one only forgets that.
/// Returns 0, or -1 on failure.
@_cdecl("openuu_mac_keychain_set")
public func openuu_mac_keychain_set(_ account: UnsafePointer<CChar>, _ secret: UnsafePointer<CChar>) -> Int32 {
    UnlockKeychain.save(String(cString: secret), account: String(cString: account), service: UnlockKeychain.service) ? 0 : -1
}

/// Whether a password is kept for `account`. It is not read.
@_cdecl("openuu_mac_keychain_has")
public func openuu_mac_keychain_has(_ account: UnsafePointer<CChar>) -> Bool {
    UnlockKeychain.isSaved(account: String(cString: account), service: UnlockKeychain.service)
}

/// What is kept for `account`, or nil when that is nothing or cannot be read. The caller frees it
/// with `openuu_mac_string_free`.
@_cdecl("openuu_mac_keychain_get")
public func openuu_mac_keychain_get(_ account: UnsafePointer<CChar>) -> UnsafeMutablePointer<CChar>? {
    guard let secret = UnlockKeychain.secret(account: String(cString: account), service: UnlockKeychain.service) else {
        return nil
    }
    return strdup(secret)
}

/// Forgets what is kept for `account`. Returns 0, also when there was nothing, or -1 on failure.
@_cdecl("openuu_mac_keychain_delete")
public func openuu_mac_keychain_delete(_ account: UnsafePointer<CChar>) -> Int32 {
    UnlockKeychain.forget(account: String(cString: account), service: UnlockKeychain.service) ? 0 : -1
}
