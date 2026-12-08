import AuthenticationServices
import CryptoKit
import Foundation
#if canImport(OpenuuIOSCore)
import OpenuuIOSCore
#endif
import UIKit

public enum IOSPasskeyError: Error, LocalizedError {
    case unsupportedOS
    case domainMismatch
    case invalidRequest
    case authorizationFailed(String)

    public var errorDescription: String? {
        switch self {
        case .unsupportedOS:
            return "当前 iOS 版本不支持通行密钥，请使用恢复密钥或扫码加入。"
        case .domainMismatch:
            return "当前安装包未配置此服务器的通行密钥域名，请使用恢复密钥或扫码加入。"
        case .invalidRequest:
            return "通行密钥请求参数无效"
        case .authorizationFailed(let msg):
            return msg
        }
    }
}

@MainActor
public final class PasskeyAuthManager: NSObject, ASAuthorizationControllerDelegate, ASAuthorizationControllerPresentationContextProviding {
    private weak var anchorWindow: UIWindow?
    private var registerCont: CheckedContinuation<[String: Any], Error>?
    private var loginCont: CheckedContinuation<[String: Any], Error>?
    private var pendingRegisterChallengeId: String = ""
    private var pendingLoginChallengeId: String = ""
    private var activeController: ASAuthorizationController?

    public init(anchorWindow: UIWindow? = nil) {
        self.anchorWindow = anchorWindow
    }

    public func setAnchorWindow(_ window: UIWindow?) {
        self.anchorWindow = window
    }

    public static func compiledPasskeyDomains(bundle: Bundle = .main) -> [String] {
        var domains: [String] = []
        if let single = bundle.object(forInfoDictionaryKey: "OPENUUPasskeyDomain") as? String,
           !single.isEmpty,
           !single.contains("$(") {
            domains.append(single)
        }
        if let many = bundle.object(forInfoDictionaryKey: "OPENUUPasskeyDomains") as? [String] {
            domains.append(contentsOf: many.filter { !$0.contains("$(") })
        }
        return domains
    }

    public static func capability(serverRpId: String, bundle: Bundle = .main) -> [String: Any] {
        if #unavailable(iOS 16.0) {
            return [
                "supported": false,
                "prfSupported": false,
                "domainMatched": false,
                "reason": "当前 iOS 15 不支持系统通行密钥，请使用恢复密钥或扫码加入。",
            ]
        }
        let compiled = compiledPasskeyDomains(bundle: bundle)
        let matched = IOSPasskeyDomainMatcher.matches(serverRpId: serverRpId, compiledDomains: compiled)
        if !matched {
            return [
                "supported": false,
                "prfSupported": false,
                "domainMatched": false,
                "reason": "当前安装包未配置此服务器的通行密钥域名，请使用恢复密钥或扫码加入。",
            ]
        }
        if #available(iOS 18.0, *) {
            return [
                "supported": true,
                "prfSupported": true,
                "domainMatched": true,
            ]
        }
        return [
            "supported": true,
            "prfSupported": false,
            "domainMatched": true,
            "reason": "当前系统支持通行密钥验证，免密解锁需要 iOS 18 及以上或使用恢复密钥。",
        ]
    }

    public func register(
        challengeId: String,
        rpId: String,
        challenge: Data,
        userId: Data,
        userName: String,
        prfEvalFirst: Data?
    ) async throws -> [String: Any] {
        guard #available(iOS 16.0, *) else {
            throw IOSPasskeyError.unsupportedOS
        }
        guard IOSPasskeyDomainMatcher.matches(serverRpId: rpId, compiledDomains: Self.compiledPasskeyDomains()) else {
            throw IOSPasskeyError.domainMismatch
        }
        let provider = ASAuthorizationPlatformPublicKeyCredentialProvider(relyingPartyIdentifier: rpId)
        let request = provider.createCredentialRegistrationRequest(
            challenge: challenge,
            name: userName,
            userID: userId
        )
        request.userVerificationPreference = .required
        if #available(iOS 18.0, *), let evalFirst = prfEvalFirst, evalFirst.count == 32 {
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
    ) async throws -> [String: Any] {
        guard #available(iOS 16.0, *) else {
            throw IOSPasskeyError.unsupportedOS
        }
        guard IOSPasskeyDomainMatcher.matches(serverRpId: rpId, compiledDomains: Self.compiledPasskeyDomains()) else {
            throw IOSPasskeyError.domainMismatch
        }
        let provider = ASAuthorizationPlatformPublicKeyCredentialProvider(relyingPartyIdentifier: rpId)
        let request = provider.createCredentialAssertionRequest(challenge: challenge)
        request.userVerificationPreference = .required
        if let credentialId, !credentialId.isEmpty {
            request.allowedCredentials = [
                ASAuthorizationPlatformPublicKeyCredentialDescriptor(credentialID: credentialId)
            ]
        }
        if #available(iOS 18.0, *), let evalFirst = prfEvalFirst, evalFirst.count == 32 {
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
        if let anchorWindow {
            return anchorWindow
        }
        for scene in UIApplication.shared.connectedScenes {
            if let ws = scene as? UIWindowScene, let win = ws.windows.first(where: { $0.isKeyWindow }) ?? ws.windows.first {
                return win
            }
        }
        return ASPresentationAnchor()
    }

    public func authorizationController(
        controller: ASAuthorizationController,
        didCompleteWithAuthorization authorization: ASAuthorization
    ) {
        activeController = nil
        if #available(iOS 16.0, *),
           let reg = authorization.credential as? ASAuthorizationPlatformPublicKeyCredentialRegistration,
           let cont = registerCont {
            registerCont = nil
            var prfEnabled: Bool?
            var prfFirst: Data?
            if #available(iOS 18.0, *), let prfOut = reg.prf {
                prfEnabled = prfOut.isSupported
                if let sym = prfOut.first {
                    prfFirst = sym.withUnsafeBytes { Data($0) }
                }
            }
            let outcome = IOSPrfRegistrationOutcome.classify(prfEnabled: prfEnabled, prfFirst: prfFirst)
            let stateStr: String
            var payload: [String: Any] = [
                "challengeId": pendingRegisterChallengeId,
                "credentialIdB64": IOSBase64UrlCodec.encodeNoPad(reg.credentialID),
                "clientDataJsonB64": IOSBase64UrlCodec.encodeNoPad(reg.rawClientDataJSON),
                "attestationObjectB64": IOSBase64UrlCodec.encodeNoPad(reg.rawAttestationObject ?? Data()),
            ]
            switch outcome {
            case .wrappedImmediate(let data):
                stateStr = "wrapped_immediate"
                payload["prfOutputB64"] = data.base64EncodedString()
            case .needsConfirmationAssertion:
                stateStr = "needs_assertion"
            case .unsupported:
                stateStr = "unsupported"
            }
            payload["prfState"] = stateStr
            cont.resume(returning: payload)
            return
        }

        if #available(iOS 16.0, *),
           let assertion = authorization.credential as? ASAuthorizationPlatformPublicKeyCredentialAssertion,
           let cont = loginCont {
            loginCont = nil
            var prfFirst: Data?
            if #available(iOS 18.0, *), let prfOut = assertion.prf {
                prfFirst = prfOut.first.withUnsafeBytes { Data($0) }
            }
            var payload: [String: Any] = [
                "challengeId": pendingLoginChallengeId,
                "credentialIdB64": IOSBase64UrlCodec.encodeNoPad(assertion.credentialID),
                "clientDataJsonB64": IOSBase64UrlCodec.encodeNoPad(assertion.rawClientDataJSON),
                "authenticatorDataB64": IOSBase64UrlCodec.encodeNoPad(assertion.rawAuthenticatorData),
                "signatureB64": IOSBase64UrlCodec.encodeNoPad(assertion.signature),
                "prfState": (prfFirst?.count == 32) ? "wrapped_immediate" : "unsupported",
            ]
            if let prfFirst {
                payload["prfOutputB64"] = prfFirst.base64EncodedString()
            }
            cont.resume(returning: payload)
            return
        }

        if let cont = registerCont {
            registerCont = nil
            cont.resume(throwing: IOSPasskeyError.authorizationFailed("未收到通行密钥注册结果"))
        }
        if let cont = loginCont {
            loginCont = nil
            cont.resume(throwing: IOSPasskeyError.authorizationFailed("未收到通行密钥登录结果"))
        }
    }

    public func authorizationController(
        controller: ASAuthorizationController,
        didCompleteWithError error: Error
    ) {
        activeController = nil
        let wrapped = IOSPasskeyError.authorizationFailed(error.localizedDescription)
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
