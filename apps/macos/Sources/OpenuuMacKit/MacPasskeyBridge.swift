import AppKit
import AuthenticationServices
import CryptoKit
import Foundation
import LocalAuthentication
import OpenuuMacCore
import Security

public enum MacPasskeyError: Error, LocalizedError {
    case domainMismatch
    case invalidRequest
    case authorizationFailed(String)
    case keychainAccessControlUnavailable
    case keychainFailure(OSStatus)

    public var errorDescription: String? {
        switch self {
        case .domainMismatch:
            return "当前安装包未配置此服务器的通行密钥域名，请使用恢复密钥或扫码加入。"
        case .invalidRequest:
            return "通行密钥请求参数无效"
        case .authorizationFailed(let msg):
            return msg
        case .keychainAccessControlUnavailable:
            return "无法创建钥匙串访问保护策略，已取消保存账户主密钥"
        case .keychainFailure(let status):
            return "钥匙串操作失败（\(status)）"
        }
    }
}

public struct MacPasskeyRegisterOutput: Codable, Sendable {
    public let challengeId: String
    public let credentialIdB64: String
    public let clientDataJsonB64: String
    public let attestationObjectB64: String
    public let prfState: String
    public let prfOutputB64: String?
}

public struct MacPasskeyLoginOutput: Codable, Sendable {
    public let challengeId: String
    public let credentialIdB64: String
    public let clientDataJsonB64: String
    public let authenticatorDataB64: String
    public let signatureB64: String
    public let prfState: String
    public let prfOutputB64: String?
}

public enum MacKeychainVault {
    private static let service = "dev.openuu.account"
    private static let masterSeedAccount = "dev.openuu.account.master_seed"
    private static let deviceKeyAccount = "dev.openuu.account.device_seed"
    private static let sessionAccount = "dev.openuu.account.session"

    // Pre-rename (rsdesk) keychain identifiers. Upgraded installs still have the
    // master seed under these names; loadMasterSeed migrates it forward so an
    // upgrade does not strand the account behind a recovery key that may itself
    // predate the rebrand.
    private static let legacyService = "dev.rsdesk.account"
    private static let legacyMasterSeedAccount = "dev.rsdesk.account.master_seed"

    public static func saveMasterSeed(_ seed: Data, reason: String = "保存账户主密钥到钥匙串") throws {
        guard seed.count == 32 else { throw MacPasskeyError.invalidRequest }

        var accessErr: Unmanaged<CFError>?
        let context = LAContext()
        var bioErr: NSError?
        let flags: SecAccessControlCreateFlags = context.canEvaluatePolicy(
            .deviceOwnerAuthenticationWithBiometrics,
            error: &bioErr
        ) ? [.biometryCurrentSet] : [.userPresence]

        guard let access = SecAccessControlCreateWithFlags(
            kCFAllocatorDefault,
            kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
            flags,
            &accessErr
        ) else {
            throw MacPasskeyError.keychainAccessControlUnavailable
        }

        deleteItem(account: masterSeedAccount)

        let addQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: masterSeedAccount,
            kSecValueData as String: seed,
            kSecAttrAccessControl as String: access,
        ]

        let status = SecItemAdd(addQuery as CFDictionary, nil)
        guard status == errSecSuccess else {
            throw MacPasskeyError.keychainFailure(status)
        }
    }

    public static func loadMasterSeed(reason: String = "验证身份以解锁账户主密钥") throws -> Data {
        let context = LAContext()
        context.localizedReason = reason
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: masterSeedAccount,
            kSecReturnData as String: true,
            kSecUseAuthenticationContext as String: context,
        ]
        var result: AnyObject?
        let status = SecItemCopyMatching(query as CFDictionary, &result)
        if status == errSecSuccess, let data = result as? Data, data.count == 32 {
            return data
        }
        // Not found under the openuu identifier — try the rsdesk-era entry and
        // migrate it forward. Only the not-found case falls through; any other
        // failure (auth cancelled, access denied) is reported as-is.
        guard status == errSecItemNotFound else {
            throw MacPasskeyError.keychainFailure(status)
        }
        let legacyQuery: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: legacyService,
            kSecAttrAccount as String: legacyMasterSeedAccount,
            kSecReturnData as String: true,
            kSecUseAuthenticationContext as String: context,
        ]
        var legacyResult: AnyObject?
        let legacyStatus = SecItemCopyMatching(legacyQuery as CFDictionary, &legacyResult)
        // Report the legacy query's own status: a cancelled or denied
        // biometric prompt is not "item not found".
        guard legacyStatus == errSecSuccess else {
            throw MacPasskeyError.keychainFailure(legacyStatus)
        }
        guard let legacyData = legacyResult as? Data, legacyData.count == 32 else {
            throw MacPasskeyError.keychainFailure(errSecDecode)
        }
        // Best-effort forward migration: a failure here must not block unlock.
        try? saveMasterSeed(legacyData, reason: "迁移账户主密钥")
        return legacyData
    }

    public static func wipeAccount() {
        for account in [masterSeedAccount, deviceKeyAccount, sessionAccount] {
            deleteItem(account: account)
        }
        // The pre-rename keychain entries must go too: loadMasterSeed falls back
        // to them, so leaving them behind would resurrect the wiped master seed
        // on the next load.
        deleteItem(service: legacyService, account: legacyMasterSeedAccount)
    }

    private static func deleteItem(account: String) {
        deleteItem(service: service, account: account)
    }

    private static func deleteItem(service: String, account: String) {
        let query: [String: Any] = [
            kSecClass as String: kSecClassGenericPassword,
            kSecAttrService as String: service,
            kSecAttrAccount as String: account,
        ]
        SecItemDelete(query as CFDictionary)
    }
}

@MainActor
public final class MacPasskeyBridge: NSObject, ASAuthorizationControllerDelegate, ASAuthorizationControllerPresentationContextProviding {
    private var registerCont: CheckedContinuation<MacPasskeyRegisterOutput, Error>?
    private var loginCont: CheckedContinuation<MacPasskeyLoginOutput, Error>?
    private var pendingRegisterChallengeId: String = ""
    private var pendingLoginChallengeId: String = ""
    private var activeController: ASAuthorizationController?

    public static func compiledPasskeyDomains(bundle: Bundle = .main) -> [String] {
        var domains: [String] = []
        if let single = bundle.object(forInfoDictionaryKey: "OPENUUPasskeyDomain") as? String, !single.isEmpty {
            domains.append(single)
        }
        if let many = bundle.object(forInfoDictionaryKey: "OPENUUPasskeyDomains") as? [String] {
            domains.append(contentsOf: many)
        }
        if let envDomain = ProcessInfo.processInfo.environment["OPENUU_PASSKEY_DOMAIN"], !envDomain.isEmpty {
            domains.append(envDomain)
        } else if let legacyDomain = ProcessInfo.processInfo.environment["RSDESK_PASSKEY_DOMAIN"], !legacyDomain.isEmpty {
            // Same fallback convention as the Rust binaries: a launch
            // environment that still exports the pre-rename name keeps working.
            domains.append(legacyDomain)
        }
        return domains
    }

    public static func capability(serverRpId: String, bundle: Bundle = .main) -> PasskeyCapabilitySnapshot {
        let compiled = compiledPasskeyDomains(bundle: bundle)
        let matched = PasskeyDomainMatcher.matches(serverRpId: serverRpId, compiledDomains: compiled)
        if !matched {
            return PasskeyCapabilitySnapshot(
                supported: false,
                prfSupported: false,
                domainMatched: false,
                reason: "当前安装包未配置此服务器的通行密钥域名，请改用恢复密钥或扫码加入。"
            )
        }
        if #available(macOS 15.0, *) {
            return PasskeyCapabilitySnapshot(
                supported: true,
                prfSupported: true,
                domainMatched: true,
                reason: nil
            )
        }
        return PasskeyCapabilitySnapshot(
            supported: true,
            prfSupported: false,
            domainMatched: true,
            reason: "当前系统版本支持通行密钥验证，免密解锁需要 macOS 15 及以上或使用恢复密钥。"
        )
    }

    public func register(
        challengeId: String,
        rpId: String,
        challenge: Data,
        userId: Data,
        userName: String,
        prfEvalFirst: Data?
    ) async throws -> MacPasskeyRegisterOutput {
        guard PasskeyDomainMatcher.matches(serverRpId: rpId, compiledDomains: Self.compiledPasskeyDomains()) else {
            throw MacPasskeyError.domainMismatch
        }
        let provider = ASAuthorizationPlatformPublicKeyCredentialProvider(relyingPartyIdentifier: rpId)
        let request = provider.createCredentialRegistrationRequest(
            challenge: challenge,
            name: userName,
            userID: userId
        )
        request.userVerificationPreference = .required
        if #available(macOS 15.0, *), let evalFirst = prfEvalFirst, evalFirst.count == 32 {
            request.prf = .inputValues(.init(saltInput1: evalFirst))
        }

        self.pendingRegisterChallengeId = challengeId
        return try await withCheckedThrowingContinuation { cont in
            self.registerCont = cont
            let controller = ASAuthorizationController(authorizationRequests: [request])
            controller.delegate = self
            controller.presentationContextProvider = self
            self.activeController = controller
            controller.performRequests()
        }
    }

    public func login(
        challengeId: String,
        rpId: String,
        challenge: Data,
        credentialId: Data?,
        prfEvalFirst: Data?
    ) async throws -> MacPasskeyLoginOutput {
        guard PasskeyDomainMatcher.matches(serverRpId: rpId, compiledDomains: Self.compiledPasskeyDomains()) else {
            throw MacPasskeyError.domainMismatch
        }
        let provider = ASAuthorizationPlatformPublicKeyCredentialProvider(relyingPartyIdentifier: rpId)
        let request = provider.createCredentialAssertionRequest(challenge: challenge)
        request.userVerificationPreference = .required
        if let credentialId, !credentialId.isEmpty {
            request.allowedCredentials = [
                ASAuthorizationPlatformPublicKeyCredentialDescriptor(credentialID: credentialId)
            ]
        }
        if #available(macOS 15.0, *), let evalFirst = prfEvalFirst, evalFirst.count == 32 {
            request.prf = .inputValues(.init(saltInput1: evalFirst))
        }

        self.pendingLoginChallengeId = challengeId
        return try await withCheckedThrowingContinuation { cont in
            self.loginCont = cont
            let controller = ASAuthorizationController(authorizationRequests: [request])
            controller.delegate = self
            controller.presentationContextProvider = self
            self.activeController = controller
            controller.performRequests()
        }
    }

    public func presentationAnchor(for controller: ASAuthorizationController) -> ASPresentationAnchor {
        NSApplication.shared.keyWindow ?? NSApplication.shared.windows.first ?? ASPresentationAnchor()
    }

    public func authorizationController(
        controller: ASAuthorizationController,
        didCompleteWithAuthorization authorization: ASAuthorization
    ) {
        activeController = nil
        if let reg = authorization.credential as? ASAuthorizationPlatformPublicKeyCredentialRegistration,
           let cont = registerCont {
            registerCont = nil
            var prfEnabled: Bool?
            var prfFirst: Data?
            if #available(macOS 15.0, *), let prfOut = reg.prf {
                prfEnabled = prfOut.isSupported
                if let sym = prfOut.first {
                    prfFirst = sym.withUnsafeBytes { Data($0) }
                }
            }
            let outcome = PrfRegistrationOutcome.classify(prfEnabled: prfEnabled, prfFirst: prfFirst)
            let stateStr: String
            let outB64: String?
            switch outcome {
            case .wrappedImmediate(let data):
                stateStr = "wrapped_immediate"
                outB64 = data.base64EncodedString()
            case .needsConfirmationAssertion:
                stateStr = "needs_assertion"
                outB64 = nil
            case .unsupported:
                stateStr = "unsupported"
                outB64 = nil
            }
            cont.resume(returning: MacPasskeyRegisterOutput(
                challengeId: pendingRegisterChallengeId,
                credentialIdB64: Base64UrlCodec.encodeNoPad(reg.credentialID),
                clientDataJsonB64: Base64UrlCodec.encodeNoPad(reg.rawClientDataJSON),
                attestationObjectB64: Base64UrlCodec.encodeNoPad(reg.rawAttestationObject ?? Data()),
                prfState: stateStr,
                prfOutputB64: outB64
            ))
            return
        }

        if let assertion = authorization.credential as? ASAuthorizationPlatformPublicKeyCredentialAssertion,
           let cont = loginCont {
            loginCont = nil
            var prfFirst: Data?
            if #available(macOS 15.0, *), let prfOut = assertion.prf {
                prfFirst = prfOut.first.withUnsafeBytes { Data($0) }
            }
            let prfState = (prfFirst?.count == 32) ? "wrapped_immediate" : "unsupported"
            cont.resume(returning: MacPasskeyLoginOutput(
                challengeId: pendingLoginChallengeId,
                credentialIdB64: Base64UrlCodec.encodeNoPad(assertion.credentialID),
                clientDataJsonB64: Base64UrlCodec.encodeNoPad(assertion.rawClientDataJSON),
                authenticatorDataB64: Base64UrlCodec.encodeNoPad(assertion.rawAuthenticatorData),
                signatureB64: Base64UrlCodec.encodeNoPad(assertion.signature),
                prfState: prfState,
                prfOutputB64: prfFirst?.base64EncodedString()
            ))
            return
        }

        if let cont = registerCont {
            registerCont = nil
            cont.resume(throwing: MacPasskeyError.authorizationFailed("未收到通行密钥注册结果"))
        }
        if let cont = loginCont {
            loginCont = nil
            cont.resume(throwing: MacPasskeyError.authorizationFailed("未收到通行密钥登录结果"))
        }
    }

    public func authorizationController(
        controller: ASAuthorizationController,
        didCompleteWithError error: Error
    ) {
        activeController = nil
        let wrapped = MacPasskeyError.authorizationFailed(error.localizedDescription)
        if let cont = registerCont {
            registerCont = nil
            cont.resume(throwing: wrapped)
        }
        if let cont = loginCont {
            loginCont = nil
            cont.resume(throwing: wrapped)
        }
    }
}
