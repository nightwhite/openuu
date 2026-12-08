import CryptoKit
import Foundation
import LocalAuthentication
#if canImport(OpenuuIOSCore)
import OpenuuIOSCore
#endif
import Security

public enum DeviceKeyStoreError: Error, LocalizedError {
    case secureEnclaveUnavailable
    case authenticationCanceled
    case authenticationFailed
    case invalidNonce
    case keychainAccessControlUnavailable
    case keychainFailure(OSStatus)

    public var errorDescription: String? {
        switch self {
        case .secureEnclaveUnavailable:
            return "当前设备不支持硬件安全区密钥（Secure Enclave）"
        case .authenticationCanceled:
            return "已取消身份验证"
        case .authenticationFailed:
            return "身份验证未通过，无法使用本机设备密钥"
        case .invalidNonce:
            return "挑战数据无效"
        case .keychainAccessControlUnavailable:
            return "无法创建钥匙串访问保护策略，已取消保存账户主密钥"
        case .keychainFailure(let status):
            return "钥匙串读写失败（\(status)）"
        }
    }
}

public final class DeviceKeyStore {
    private static let keyAccount = "dev.openuu.device.se.p256"
    private static let deviceIdAccount = "dev.openuu.device.id"
    private static let masterSeedAccount = "dev.openuu.account.master_seed"
    private static let sessionTokenAccount = "dev.openuu.account.session_token"
    private static let pinPrefix = "dev.openuu.hostpin."

    public init() {}

    public func persistentDeviceId() throws -> String {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.deviceIdAccount,
            kSecReturnData as String: true,
        ]
        var item: AnyObject?
        if SecItemCopyMatching(query as CFDictionary, &item) == errSecSuccess,
           let data = item as? Data,
           let existing = String(data: data, encoding: .utf8),
           !existing.isEmpty {
            return existing
        }
        let generated = "ios-" + UUID().uuidString.lowercased()
        let addQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.deviceIdAccount,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
            kSecValueData as String: Data(generated.utf8),
        ]
        let status = SecItemAdd(addQuery as CFDictionary, nil)
        guard status == errSecSuccess else {
            throw DeviceKeyStoreError.keychainFailure(status)
        }
        return generated
    }

    public func ensurePublicKeySpkiBase64(reason: String = "创建本机设备安全密钥") async throws -> String {
        let context = try await authenticatedContext(reason: reason)
        let key = try loadOrCreateKey(context: context)
        let der = try P256SpkiCodec.encodeSpkiDer(x963PublicKey: key.publicKey.x963Representation)
        return der.base64EncodedString()
    }

    public func signChallenge(deviceId: String, nonceBase64: String, reason: String) async throws -> (pubkeySpkiB64: String, signatureB64: String) {
        guard let nonce = Data(base64Encoded: nonceBase64), nonce.count == 32 else {
            throw DeviceKeyStoreError.invalidNonce
        }
        let context = try await authenticatedContext(reason: reason)
        let key = try loadOrCreateKey(context: context)
        let derPub = try P256SpkiCodec.encodeSpkiDer(x963PublicKey: key.publicKey.x963Representation)
        let transcript = OpenuuCryptoTranscript.deviceAuthPayload(deviceId: deviceId, nonce: nonce)
        let signature = try key.signature(for: transcript)
        return (derPub.base64EncodedString(), signature.derRepresentation.base64EncodedString())
    }

    public func signRawNonce(nonce: Data, reason: String) async throws -> String {
        guard nonce.count == 32 else {
            throw DeviceKeyStoreError.invalidNonce
        }
        let context = try await authenticatedContext(reason: reason)
        let key = try loadOrCreateKey(context: context)
        let signature = try key.signature(for: nonce)
        return signature.derRepresentation.base64EncodedString()
    }

    private func authenticatedContext(reason: String) async throws -> LAContext {
        let context = LAContext()
        var authErr: NSError?
        guard context.canEvaluatePolicy(.deviceOwnerAuthentication, error: &authErr) else {
            throw DeviceKeyStoreError.authenticationFailed
        }
        let evalResult: Result<Void, DeviceKeyStoreError> = await withCheckedContinuation { cont in
            context.evaluatePolicy(.deviceOwnerAuthentication, localizedReason: reason) { ok, err in
                if ok {
                    cont.resume(returning: .success(()))
                    return
                }
                if let laErr = err as? LAError {
                    switch laErr.code {
                    case .userCancel, .appCancel, .systemCancel:
                        cont.resume(returning: .failure(.authenticationCanceled))
                        return
                    default:
                        break
                    }
                }
                cont.resume(returning: .failure(.authenticationFailed))
            }
        }
        if case .failure(let authFailure) = evalResult {
            throw authFailure
        }
        return context
    }

    public func savePinnedHost(hostId: String, pubkeyBase64: String) throws {
        let account = Self.pinPrefix + hostId
        let data = Data(pubkeyBase64.utf8)
        let deleteQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(deleteQuery as CFDictionary)

        let addQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: account,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
            kSecValueData as String: data,
        ]
        let status = SecItemAdd(addQuery as CFDictionary, nil)
        guard status == errSecSuccess else {
            throw DeviceKeyStoreError.keychainFailure(status)
        }
    }

    public func pinnedHostPubkey(hostId: String) -> String? {
        let account = Self.pinPrefix + hostId
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: account,
            kSecReturnData as String: true,
        ]
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data else {
            return nil
        }
        return String(data: data, encoding: .utf8)
    }

    public func saveMasterSeed(_ seed: Data) throws {
        guard seed.count == 32 else { throw DeviceKeyStoreError.invalidNonce }
        var accessErr: Unmanaged<CFError>?
        guard let access = SecAccessControlCreateWithFlags(
            kCFAllocatorDefault,
            kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
            [.userPresence],
            &accessErr
        ) else {
            throw DeviceKeyStoreError.keychainAccessControlUnavailable
        }
        SecItemDelete([
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.masterSeedAccount,
        ] as CFDictionary)
        let addQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.masterSeedAccount,
            kSecValueData as String: seed,
            kSecAttrAccessControl as String: access,
        ]
        let status = SecItemAdd(addQuery as CFDictionary, nil)
        guard status == errSecSuccess else {
            throw DeviceKeyStoreError.keychainFailure(status)
        }
    }

    public func loadMasterSeed(reason: String = "验证身份以解锁账户主密钥") async throws -> Data {
        let context = try await authenticatedContext(reason: reason)
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.masterSeedAccount,
            kSecReturnData as String: true,
            kSecUseAuthenticationContext as String: context,
        ]
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        guard status == errSecSuccess, let data = result as? Data, data.count == 32 else {
            throw DeviceKeyStoreError.keychainFailure(status)
        }
        return data
    }

    public func saveSessionToken(_ token: String) throws {
        SecItemDelete([
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.sessionTokenAccount,
        ] as CFDictionary)
        let addQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.sessionTokenAccount,
            kSecAttrAccessible as String: kSecAttrAccessibleAfterFirstUnlockThisDeviceOnly,
            kSecValueData as String: Data(token.utf8),
        ]
        let status = SecItemAdd(addQuery as CFDictionary, nil)
        guard status == errSecSuccess else {
            throw DeviceKeyStoreError.keychainFailure(status)
        }
    }

    public func loadSessionToken() -> String? {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.sessionTokenAccount,
            kSecReturnData as String: true,
        ]
        var result: AnyObject?
        guard SecItemCopyMatching(query as CFDictionary, &result) == errSecSuccess,
              let data = result as? Data else {
            return nil
        }
        return String(data: data, encoding: .utf8)
    }

    public func clearSessionToken() {
        SecItemDelete([
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.sessionTokenAccount,
        ] as CFDictionary)
    }

    public func wipeAllAccountMaterial(cache: IOSAccountOfflineCache? = nil) {
        for account in [Self.masterSeedAccount, Self.sessionTokenAccount, Self.keyAccount, Self.deviceIdAccount] {
            SecItemDelete([
                kSecClass as String: kSecClassGenericPassword,
                kSecAttrAccount as String: account,
            ] as CFDictionary)
        }
        try? cache?.wipeAll()
    }

    private func loadOrCreateKey(context: LAContext) throws -> SecureEnclave.P256.Signing.PrivateKey {
        guard SecureEnclave.isAvailable else {
            throw DeviceKeyStoreError.secureEnclaveUnavailable
        }

        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.keyAccount,
            kSecReturnData as String: true,
        ]
        var item: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &item)
        if status == errSecSuccess, let repr = item as? Data {
            return try SecureEnclave.P256.Signing.PrivateKey(dataRepresentation: repr, authenticationContext: context)
        }
        guard status == errSecItemNotFound else {
            throw DeviceKeyStoreError.keychainFailure(status)
        }

        var accessErr: Unmanaged<CFError>?
        guard let access = SecAccessControlCreateWithFlags(
            kCFAllocatorDefault,
            kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
            [.privateKeyUsage, .userPresence],
            &accessErr
        ) else {
            throw DeviceKeyStoreError.secureEnclaveUnavailable
        }

        let created = try SecureEnclave.P256.Signing.PrivateKey(accessControl: access, authenticationContext: context)
        let saveQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.keyAccount,
            kSecAttrAccessible as String: kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
            kSecValueData as String: created.dataRepresentation,
        ]
        SecItemDelete([
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrAccount as String: Self.keyAccount,
        ] as CFDictionary)
        let saveStatus = SecItemAdd(saveQuery as CFDictionary, nil)
        guard saveStatus == errSecSuccess else {
            throw DeviceKeyStoreError.keychainFailure(saveStatus)
        }
        return created
    }
}
