@preconcurrency import AVFoundation
import CryptoKit
import GameController
import NativeShell
#if canImport(OpenuuIOSCore)
import OpenuuIOSCore
#endif
import UIKit

@MainActor
public final class MainViewController: UIViewController {
    private let app = NshAppView()
    private let keyStore = DeviceKeyStore()
    private let serviceStore = DeviceKeyStore(serviceMode: true)
    // All iPad scenes share the Keychain profile and the same controller ID on the server.
    private static var updatingService = false
    private let webRtc = WebRtcClient()
    private let passkeyManager = PasskeyAuthManager()
    private let accountCache: IOSAccountOfflineCache = {
        let base = FileManager.default.urls(for: .applicationSupportDirectory, in: .userDomainMask).first
            ?? FileManager.default.temporaryDirectory
        return IOSAccountOfflineCache(directoryURL: base.appendingPathComponent("openuu", isDirectory: true))
    }()
    private var directorySocket: URLSessionWebSocketTask?
    private var directoryGeneration: UInt64 = 0
    private var directoryReconnectTask: Task<Void, Never>?
    private var directoryBackoffSecs: UInt64 = 2
    private var directoryNeedsAuthResume = false
    private let imeField = RemoteKeyboardField()
    private var windowPair: WindowPairController?
    private var pendingQrReply: NshHostReply?
    /// The windows with a session: the screen stays on while there is one, as locking it ends the session.
    private static var awake: Set<ObjectIdentifier> = []

    private func keepAwake(_ on: Bool) {
        if on { Self.awake.insert(ObjectIdentifier(self)) } else { Self.awake.remove(ObjectIdentifier(self)) }
        UIApplication.shared.isIdleTimerDisabled = !Self.awake.isEmpty
    }

    deinit {
        NotificationCenter.default.removeObserver(self)
    }

    public override func viewDidLoad() {
        super.viewDidLoad()
        NotificationCenter.default.addObserver(
            self,
            selector: #selector(handleAppWillEnterForeground),
            name: UIApplication.willEnterForegroundNotification,
            object: nil
        )
        view.backgroundColor = UIColor(red: 0.071, green: 0.082, blue: 0.122, alpha: 1.0)

        webRtc.delegate = self

        webRtc.onDisconnect = { [weak self] in
            self?.imeField.cancelInput()
            self?.windowPair?.finish(error: "远程连接已结束")
        }
        imeField.onText = { [weak self] text in
            guard let self, self.windowPair == nil else { return }
            try? self.webRtc.sendTextCommit(text)
        }
        imeField.onKey = { [weak self] code, mods in
            guard let self, self.windowPair == nil else { return }
            for state in ["down", "up"] {
                self.webRtc.sendControl(["type": "key_event", "key_code": code, "modifiers": mods, "action": state])
            }
        }
        imeField.onEnd = { [weak self] in
            self?.imeField.isHidden = true
            self?.app.send("imeDismissed", ["focused": false])
        }

        app.translatesAutoresizingMaskIntoConstraints = false
        app.params = [
            "platform": UIDevice.current.userInterfaceIdiom == .pad ? "ipad_os" : "ios",
            "widthPt": Double(view.bounds.width),
            "heightPt": Double(view.bounds.height),
            "scale": Double(UIScreen.main.scale),
        ]
        app.register(component: "openuu.video") { [weak self] context in
            let video = OpenuuVideoView(context: context)
            video.onPicture = { streamId, size in
                self?.app.send("videoSize", ["streamId": streamId, "width": Double(size.width), "height": Double(size.height)])
            }
            video.onScroll = { delta, leaving in
                var scroll = ["dx": Double(delta.x), "dy": Double(delta.y)]
                if let leaving { scroll.merge(["vx": Double(leaving.x), "vy": Double(leaving.y)]) { $1 } }
                self?.app.send("pictureScroll", scroll)
            }
            video.onMouse = { at, button in
                var mouse: [String: Any] = ["x": Double(at.x), "y": Double(at.y)]
                if let button { mouse.merge(["button": button.right ? "right" : "left", "down": button.down]) { $1 } }
                self?.app.send("pictureMouse", mouse)
            }
            return video
        }
        registerHostHandlers()
        for name in [Notification.Name.GCKeyboardDidConnect, .GCKeyboardDidDisconnect] {
            NotificationCenter.default.addObserver(self, selector: #selector(keyboardsChanged), name: name, object: nil)
        }
        keyboardsChanged()
        NotificationCenter.default.addObserver(
            self, selector: #selector(startWithDigits(_:)), name: UITextField.textDidBeginEditingNotification, object: nil
        )

        view.addSubview(app)
        imeField.isHidden = true
        view.addSubview(imeField)
        imeField.compose(on: view, in: view.safeAreaLayoutGuide, above: view.keyboardLayoutGuide)
        NSLayoutConstraint.activate([
            app.topAnchor.constraint(equalTo: view.topAnchor),
            app.leadingAnchor.constraint(equalTo: view.leadingAnchor),
            app.trailingAnchor.constraint(equalTo: view.trailingAnchor),
            app.bottomAnchor.constraint(equalTo: view.bottomAnchor),
        ])

        if let bundleURL = Bundle.main.url(forResource: "bundle", withExtension: "nshc", subdirectory: "nsh") {
            try? app.loadBundle(at: bundleURL)
        }
    }

    public func open(_ url: URL) {
        app.openURL(url)
    }

    /// A new field has the focus before it has its keyboard type, and keeps the letters until it is asked again.
    @objc private func startWithDigits(_ notification: Notification) {
        guard let field = notification.object as? UITextField else { return }
        DispatchQueue.main.async {
            guard field.isFirstResponder, field.keyboardType == .numberPad else { return }
            // An iPad has no number pad and shows the letters for one. This type shows the page with the digits.
            if UIDevice.current.userInterfaceIdiom == .pad { field.keyboardType = .asciiCapableNumberPad }
            field.reloadInputViews()
        }
    }

    @objc private func keyboardsChanged() {
        app.send("hardwareKeyboard", ["attached": GCKeyboard.coalesced != nil])
    }

    public override func viewWillTransition(to size: CGSize, with coordinator: UIViewControllerTransitionCoordinator) {
        super.viewWillTransition(to: size, with: coordinator)
        coordinator.animate(alongsideTransition: nil) { [weak self] _ in
            guard let self else { return }
            self.app.send("viewportChanged", [
                "platform": UIDevice.current.userInterfaceIdiom == .pad ? "ipad_os" : "ios",
                "widthPt": Double(size.width),
                "heightPt": Double(size.height),
                "scale": Double(UIScreen.main.scale),
            ])
        }
    }

    public override var preferredStatusBarStyle: UIStatusBarStyle { NshAppView.preferredStatusBarStyle }
    public override var prefersStatusBarHidden: Bool { NshAppView.prefersStatusBarHidden }
    public override var preferredStatusBarUpdateAnimation: UIStatusBarAnimation {
        NshAppView.preferredStatusBarUpdateAnimation
    }
    public override var supportedInterfaceOrientations: UIInterfaceOrientationMask {
        NshAppView.supportedInterfaceOrientations ?? super.supportedInterfaceOrientations
    }

    private func registerServiceHandlers() {
        app.handle("openuu.serviceSettings") { [weak self] _ in
            guard let self else { throw IOSServiceError.unavailable }
            return IOSServiceProfile.settings(try self.serviceStore.loadServiceProfile())
        }

        app.handle("openuu.pairedHostStatus") { [weak self] data in
            guard let self, let hostId = (data as? [String: Any])?["hostId"] as? String, !hostId.isEmpty,
                  let profile = try? self.serviceStore.loadServiceProfile() else {
                return IOSPairedHostStatus.unknown.rawValue
            }
            return await WebRtcClient.pairedHostStatus(hostId, profile: profile).rawValue
        }

        app.handle("openuu.configureService") { [weak self] data in
            guard let self, let input = data as? [String: Any], let url = input["serverUrl"] as? String else {
                throw IOSServiceError.invalidAddress
            }
            guard let key = input["serviceKey"] as? String else { throw IOSServiceError.invalidKey }
            let service = try IOSService(serverUrl: url, serviceKey: key)
            guard !Self.updatingService else { throw IOSServiceError.busy }
            Self.updatingService = true
            defer { Self.updatingService = false }
            try await WebRtcClient.validateService(service)
            let previous: IOSServiceProfile?
            do {
                previous = try self.serviceStore.loadServiceProfile()
            } catch IOSServiceError.mismatch {
                // Explicit, verified reconfiguration can replace an unreadable profile, never reuse its pins.
                previous = nil
            }
            let deviceId = try self.serviceStore.persistentDeviceId()
            let profile = IOSServiceProfile(service: service, deviceId: deviceId, previous: previous)
            try self.serviceStore.saveServiceProfile(profile)
            if previous?.service != service {
                self.webRtc.forgetPrepared()
                if self.webRtc.usesService { self.webRtc.disconnect() }
            }
            return IOSServiceProfile.settings(profile)
        }

        app.handle("openuu.pairByCode") { [weak self] data in
            guard let self, let code = (data as? [String: Any])?["code"] as? String, IOSService.isValidCode(code) else {
                throw IOSServiceError.invalidCode
            }
            guard !Self.updatingService else { throw IOSServiceError.busy }
            Self.updatingService = true
            defer { Self.updatingService = false }
            guard var profile = try self.serviceStore.loadServiceProfile() else { throw IOSServiceError.unconfigured }
            let target = try await WebRtcClient.resolve(code, service: profile.service)
            // Check the existing pin before sending a code. Only persist this copy after approval.
            try profile.pin(target)
            let result = try await WebRtcClient.pair(
                signalURL: profile.service.signalURL, target: target, deviceId: profile.deviceId,
                deviceName: UIDevice.current.name, keyStore: self.serviceStore, code: code, service: profile.service
            )
            try self.serviceStore.saveServiceProfile(profile)
            return result
        }
    }

    private func registerHostHandlers() {
        registerServiceHandlers()
        app.handle("openuu.createWalletSecret") { _ in
            ["secret": OpenuuWalletCodec.createSecret()]
        }

        app.handle("openuu.importWalletSecret") { data in
            guard let dict = data as? [String: Any],
                  let secret = dict["secret"] as? String else {
                throw OpenuuWalletError.invalidSecret
            }
            let pubkey = try OpenuuWalletCodec.importSecret(secret)
            return ["pubkeyB64": pubkey]
        }

        app.handle("openuu.parsePairingQr") { data in
            guard let dict = data as? [String: Any],
                  let uri = dict["uri"] as? String else {
                throw OpenuuPairingUriError.invalidUri
            }
            let p = try OpenuuPairingUriParser.parse(uri)
            return [
                "host_id": p.hostId,
                "host_name": p.hostName,
                "signal_url": p.signalUrl,
                "code_6digit": p.code6Digit,
                "host_pubkey_b64": p.hostPubkeyB64,
                "fingerprint": p.fingerprint,
                "expires_at_unix": p.expiresAtUnix,
            ]
        }

        app.handle("openuu.listOnlineHosts") { [weak self] data in
            guard let dict = data as? [String: Any],
                  let sigStr = dict["signalUrl"] as? String,
                  let sigUrl = OpenuuSignalURLMapper.wsURL(from: sigStr) else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "信令地址无效"])
            }
            let hosts = try await WebRtcClient.fetchOnlineHosts(signalURL: sigUrl)
            self?.warmConnection(signalURL: sigUrl, hosts: hosts)
            return hosts
        }

        app.handle("openuu.pair") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let sigStr = dict["signalUrl"] as? String,
                  let sigUrl = OpenuuSignalURLMapper.wsURL(from: sigStr),
                  let code = dict["code"] as? String, IOSService.isValidCode(code, digits: 6) else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "配对参数无效"])
            }
            let hostId = (dict["hostId"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            let target: IOSPairTarget
            if let expected = dict["hostPubkeyB64"] as? String, !expected.isEmpty {
                target = try IOSPairTarget(presence: [
                    "host_id": hostId, "host_name": dict["hostName"] as? String ?? hostId, "host_pubkey_b64": expected,
                ])
            } else {
                let hosts = try await WebRtcClient.fetchOnlineHosts(signalURL: sigUrl)
                target = try IOSPairTarget.legacyTarget(in: hosts, hostId: hostId)
            }
            if let pin = self.keyStore.pinnedHostPubkey(hostId: target.hostId), pin != target.hostPubkeyB64 {
                throw IOSServiceError.mismatch
            }
            let result = try await WebRtcClient.pair(
                signalURL: sigUrl, target: target, deviceId: self.keyStore.persistentDeviceId(),
                deviceName: dict["deviceName"] as? String ?? UIDevice.current.name, keyStore: self.keyStore, code: code
            )
            try self.keyStore.savePinnedHost(hostId: target.hostId, pubkeyBase64: target.hostPubkeyB64)
            return result
        }

        app.handle("openuu.biometricSign") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let nonceB64 = dict["nonceB64"] as? String else {
                throw DeviceKeyStoreError.invalidNonce
            }
            let devId: String
            if let provided = dict["deviceId"] as? String {
                devId = provided
            } else {
                devId = try self.keyStore.persistentDeviceId()
            }
            let signed = try await self.keyStore.signChallenge(
                deviceId: devId,
                nonceBase64: nonceB64,
                reason: "验证本机身份以连接 Mac"
            )
            return [
                "pubkeySpkiB64": signed.pubkeySpkiB64,
                "signatureB64": signed.signatureB64,
            ]
        }

        app.handle("openuu.pinHost") { [weak self] data, reply in
            guard let self,
                  let dict = data as? [String: Any],
                  let hostId = dict["hostId"] as? String,
                  let pubkey = dict["hostPubkeyB64"] as? String else {
                reply.reject("参数无效")
                return
            }
            do {
                try self.keyStore.savePinnedHost(hostId: hostId, pubkeyBase64: pubkey)
                reply.resolve(["ok": true])
            } catch {
                reply.reject(error.localizedDescription)
            }
        }

        app.handle("openuu.scanQr") { [weak self] _, reply in
            guard let self else {
                reply.reject("视图已释放")
                return
            }
            self.pendingQrReply = reply
            let scanner = QrScannerViewController()
            scanner.onResult = { [weak self] uri in
                self?.pendingQrReply?.resolve(["uri": uri])
                self?.pendingQrReply = nil
            }
            scanner.onCancel = { [weak self] reason in
                self?.pendingQrReply?.reject(reason)
                self?.pendingQrReply = nil
            }
            self.present(scanner, animated: true)
        }

        app.handle("openuu.attachSession") { [weak self] data, reply in
            guard let self,
                  let dict = data as? [String: Any],
                  let hostId = dict["hostId"] as? String,
                  let streamId = dict["streamId"] as? String else {
                reply.reject("连接参数无效")
                return
            }
            let signalStr = dict["signalUrl"] as? String ?? ""
            let vpJson = dict["viewportJson"] as? String ?? "{}"
            if signalStr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                guard self.webRtc.updateViewport(hostId: hostId, streamId: streamId, viewportJson: vpJson) else {
                    reply.reject("视口更新参数无效或会话已结束")
                    return
                }
                reply.resolve(["ok": true])
                return
            }
            guard let signalURL = OpenuuSignalURLMapper.wsURL(from: signalStr) else {
                reply.reject("连接参数无效")
                return
            }
            do {
                try self.connect(signalURL: signalURL, hostId: hostId, streamId: streamId, viewport: vpJson, input: dict)
                reply.resolve(["ok": true])
            } catch {
                reply.reject(error.localizedDescription)
            }
        }

        app.handle("openuu.passkey.capability") { data in
            let dict = data as? [String: Any] ?? [:]
            let serverRpId = dict["serverRpId"] as? String ?? ""
            return PasskeyAuthManager.capability(serverRpId: serverRpId)
        }

        app.handle("openuu.passkey.register") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let rpId = dict["rpId"] as? String else {
                throw IOSPasskeyError.invalidRequest
            }
            self.passkeyManager.setAnchorWindow(self.view.window)
            let challengeId: String
            let challenge: Data
            let userId: Data
            if let cid = dict["challengeId"] as? String, !cid.isEmpty,
               let chStr = dict["challengeB64Url"] as? String,
               let ch = IOSBase64UrlCodec.decode(chStr) {
                challengeId = cid
                challenge = ch
                userId = (dict["userIdB64Url"] as? String).flatMap { IOSBase64UrlCodec.decode($0) }
                    ?? Data(UUID().uuidString.utf8)
            } else if let sigStr = dict["signalUrl"] as? String,
                      let startURL = OpenuuSignalURLMapper.httpURL(from: sigStr, path: "/v2/auth/passkey/register/start") {
                var req = URLRequest(url: startURL)
                req.httpMethod = "POST"
                req.setValue("application/json", forHTTPHeaderField: "Content-Type")
                req.httpBody = Data("{}".utf8)
                let (respData, resp) = try await URLSession.shared.data(for: req)
                guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode),
                      let parsed = try? IOSPasskeyStartChallengeParser.parseRegisterStart(respData) else {
                    throw IOSPasskeyError.authorizationFailed("无法获取服务器通行密钥注册挑战")
                }
                challengeId = parsed.challengeId
                challenge = parsed.challenge
                userId = parsed.userId
            } else {
                throw IOSPasskeyError.invalidRequest
            }
            let prfEval = (dict["prfEvalFirstB64"] as? String).flatMap { IOSBase64UrlCodec.decode($0) }
                ?? IOSMasterVaultCrypto.webauthnPrfEvalFirst
            let label = dict["label"] as? String ?? UIDevice.current.name
            return try await self.passkeyManager.register(
                challengeId: challengeId,
                rpId: rpId,
                challenge: challenge,
                userId: userId,
                userName: label,
                prfEvalFirst: prfEval
            )
        }

        app.handle("openuu.passkey.login") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let rpId = dict["rpId"] as? String else {
                throw IOSPasskeyError.invalidRequest
            }
            self.passkeyManager.setAnchorWindow(self.view.window)
            let challengeId: String
            let challenge: Data
            if let cid = dict["challengeId"] as? String, !cid.isEmpty,
               let chStr = dict["challengeB64Url"] as? String,
               let ch = IOSBase64UrlCodec.decode(chStr) {
                challengeId = cid
                challenge = ch
            } else if let sigStr = dict["signalUrl"] as? String,
                      let startURL = OpenuuSignalURLMapper.httpURL(from: sigStr, path: "/v2/auth/passkey/login/start") {
                var req = URLRequest(url: startURL)
                req.httpMethod = "POST"
                req.setValue("application/json", forHTTPHeaderField: "Content-Type")
                req.httpBody = Data("{}".utf8)
                let (respData, resp) = try await URLSession.shared.data(for: req)
                guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode),
                      let parsed = try? IOSPasskeyStartChallengeParser.parseLoginStart(respData) else {
                    throw IOSPasskeyError.authorizationFailed("无法获取服务器通行密钥登录挑战")
                }
                challengeId = parsed.challengeId
                challenge = parsed.challenge
            } else {
                throw IOSPasskeyError.invalidRequest
            }
            let credId = (dict["credentialIdB64"] as? String).flatMap { IOSBase64UrlCodec.decode($0) }
            let prfEval = (dict["prfEvalFirstB64"] as? String).flatMap { IOSBase64UrlCodec.decode($0) }
                ?? IOSMasterVaultCrypto.webauthnPrfEvalFirst
            return try await self.passkeyManager.login(
                challengeId: challengeId,
                rpId: rpId,
                challenge: challenge,
                credentialId: credId,
                prfEvalFirst: prfEval
            )
        }

        app.handle("openuu.account.loadLocalState") { [weak self] _ in
            guard let self, let snap = self.accountCache.load() else {
                return ["signedIn": false, "state": NSNull()]
            }
            return ["signedIn": true, "state": self.snapshotToStateDict(snap)]
        }

        app.handle("openuu.account.probeServer") { data in
            guard let dict = data as? [String: Any],
                  let sigStr = dict["signalUrl"] as? String,
                  let wsURL = OpenuuSignalURLMapper.wsURL(from: sigStr),
                  let infoURL = OpenuuSignalURLMapper.httpURL(from: wsURL, path: "/v2/server-info") else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "服务器地址无效"])
            }
            let (respData, resp) = try await URLSession.shared.data(from: infoURL)
            guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode),
                  let json = try JSONSerialization.jsonObject(with: respData) as? [String: Any] else {
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "无法连接同步服务器"])
            }
            return [
                "protocolVersion": json["protocol_version"] as? Int ?? 2,
                "passkeyEnabled": json["passkey_enabled"] as? Bool ?? false,
                "rpId": json["rp_id"] as Any,
                "prfEvalFirstB64": json["prf_eval_first_b64"] as? String
                    ?? IOSMasterVaultCrypto.webauthnPrfEvalFirst.base64EncodedString(),
                "allowLegacyMode": json["allow_legacy_mode"] as? Bool ?? false,
                "signalUrl": wsURL.absoluteString,
            ]
        }

        app.handle("openuu.account.registerWithRecoveryKey") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let signalUrl = dict["signalUrl"] as? String else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "缺少服务器地址"])
            }
            let deviceName = (dict["deviceName"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let effectiveName = (deviceName?.isEmpty == false) ? deviceName! : UIDevice.current.name
            let existingSecret = (dict["recoverySecretOpt"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? ""
            let master = existingSecret.isEmpty
                ? try IOSMasterIdentity.generate()
                : try IOSMasterIdentity(walletSecret: existingSecret)
            let ownerToken = try await self.iosRecoveryAuth(
                signalUrl: signalUrl,
                master: master,
                createIfMissing: true
            )
            let snap = try await self.iosEnrollAndPersistDevice(
                signalUrl: signalUrl,
                ownerBearerToken: ownerToken,
                master: master,
                displayName: effectiveName
            )
            return [
                "recoverySecret": master.walletSecret,
                "state": self.snapshotToStateDict(snap),
            ]
        }

        app.handle("openuu.account.loginWithRecoveryKey") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let signalUrl = dict["signalUrl"] as? String,
                  let recoverySecret = dict["recoverySecret"] as? String else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "恢复密钥登录参数无效"])
            }
            let deviceName = (dict["deviceName"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let effectiveName = (deviceName?.isEmpty == false) ? deviceName! : UIDevice.current.name
            let master = try IOSMasterIdentity(walletSecret: recoverySecret)
            let ownerToken = try await self.iosRecoveryAuth(
                signalUrl: signalUrl,
                master: master,
                createIfMissing: false
            )
            let snap = try await self.iosEnrollAndPersistDevice(
                signalUrl: signalUrl,
                ownerBearerToken: ownerToken,
                master: master,
                displayName: effectiveName
            )
            return ["state": self.snapshotToStateDict(snap)]
        }

        app.handle("openuu.account.completePasskeyRegister") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let signalUrl = dict["signalUrl"] as? String,
                  let challengeId = dict["challengeId"] as? String, !challengeId.isEmpty,
                  let credIdRawStr = dict["credentialIdB64"] as? String,
                  let credIdBytes = IOSBase64UrlCodec.decode(credIdRawStr), !credIdBytes.isEmpty,
                  let clientDataJsonB64 = dict["clientDataJsonB64"] as? String,
                  let attestationObjectB64 = dict["attestationObjectB64"] as? String,
                  let finishURL = OpenuuSignalURLMapper.httpURL(from: signalUrl, path: "/v2/auth/passkey/register/finish") else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "通行密钥注册提交参数无效"])
            }
            let credIdB64Url = IOSBase64UrlCodec.encodeNoPad(credIdBytes)
            let deviceName = (dict["deviceName"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let effectiveName = (deviceName?.isEmpty == false) ? deviceName! : UIDevice.current.name
            let label = (dict["label"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines) ?? "iOS 通行密钥"

            let master: IOSMasterIdentity
            if let existingSecret = dict["recoverySecret"] as? String, !existingSecret.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty {
                master = try IOSMasterIdentity(walletSecret: existingSecret)
            } else if self.accountCache.load() != nil {
                let existingSeed = try await self.keyStore.loadMasterSeed(reason: "验证身份以绑定新通行密钥")
                master = try IOSMasterIdentity(seed: existingSeed)
            } else {
                master = try IOSMasterIdentity.generate()
            }

            var supportsPrf = dict["supportsPrf"] as? Bool ?? false
            var vaultObj: [String: Any]?
            if let prfB64 = dict["prfOutputB64"] as? String, !prfB64.isEmpty,
               let prfBytes = IOSBase64UrlCodec.decode(prfB64), prfBytes.count == 32 {
                let vault = try IOSMasterVaultCrypto.seal(
                    masterSeed: master.seed,
                    ownerPubkey: master.publicKeyRaw,
                    credId: credIdBytes,
                    prfOutputFirst: prfBytes
                )
                vaultObj = [
                    "version": Int(vault.version),
                    "hkdf_salt_b64": vault.hkdfSaltB64,
                    "nonce_b64": vault.nonceB64,
                    "ciphertext_b64": vault.ciphertextB64,
                ]
                supportsPrf = true
            }

            let ownerSigB64 = try master.signPasskeyBind(challengeId: challengeId, credIdB64Url: credIdB64Url)
            var body: [String: Any] = [
                "challenge_id": challengeId,
                "owner_pubkey_b64": master.ownerPubkeyB64,
                "owner_sig_b64": ownerSigB64,
                "display_name": "我的账户",
                "label": label,
                "client_data_json_b64": clientDataJsonB64,
                "attestation_object_b64": attestationObjectB64,
                "supports_prf": supportsPrf,
            ]
            if let vaultObj {
                body["vault_wrap"] = vaultObj
            }

            var req = URLRequest(url: finishURL)
            req.httpMethod = "POST"
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.httpBody = try JSONSerialization.data(withJSONObject: body)
            let (respData, resp) = try await URLSession.shared.data(for: req)
            guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode),
                  let resJson = try JSONSerialization.jsonObject(with: respData) as? [String: Any],
                  let sessionToken = resJson["session_token"] as? String else {
                let txt = String(data: respData, encoding: .utf8) ?? ""
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "通行密钥注册被拒绝: \(txt)"])
            }

            let snap: IOSAccountOfflineSnapshot
            if let existing = self.accountCache.load() {
                snap = existing
            } else {
                snap = try await self.iosEnrollAndPersistDevice(
                    signalUrl: signalUrl,
                    ownerBearerToken: sessionToken,
                    master: master,
                    displayName: effectiveName
                )
            }
            return [
                "recoverySecret": master.walletSecret,
                "credIdB64": resJson["cred_id_b64"] as? String ?? credIdB64Url,
                "hasVaultWrap": resJson["has_vault_wrap"] as? Bool ?? (vaultObj != nil),
                "state": self.snapshotToStateDict(snap),
            ]
        }

        app.handle("openuu.account.completePasskeyLogin") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let signalUrl = dict["signalUrl"] as? String,
                  let challengeId = dict["challengeId"] as? String,
                  let credIdB64 = dict["credentialIdB64"] as? String,
                  let clientDataJsonB64 = dict["clientDataJsonB64"] as? String,
                  let authenticatorDataB64 = dict["authenticatorDataB64"] as? String,
                  let signatureB64 = dict["signatureB64"] as? String,
                  let finishURL = OpenuuSignalURLMapper.httpURL(from: signalUrl, path: "/v2/auth/passkey/login/finish") else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "通行密钥登录参数无效"])
            }
            let deviceName = (dict["deviceName"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let effectiveName = (deviceName?.isEmpty == false) ? deviceName! : UIDevice.current.name

            var req = URLRequest(url: finishURL)
            req.httpMethod = "POST"
            req.setValue("application/json", forHTTPHeaderField: "Content-Type")
            req.httpBody = try JSONSerialization.data(withJSONObject: [
                "challenge_id": challengeId,
                "credential_id_b64": credIdB64,
                "client_data_json_b64": clientDataJsonB64,
                "authenticator_data_b64": authenticatorDataB64,
                "signature_b64": signatureB64,
            ])
            let (respData, resp) = try await URLSession.shared.data(for: req)
            guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode),
                  let resJson = try JSONSerialization.jsonObject(with: respData) as? [String: Any],
                  let sessionToken = resJson["session_token"] as? String,
                  let ownerPkB64 = resJson["owner_pubkey_b64"] as? String else {
                let txt = String(data: respData, encoding: .utf8) ?? ""
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "通行密钥登录失败: \(txt)"])
            }
            let ownerId = resJson["owner_id"] as? String ?? ""
            let returnedCredId = resJson["cred_id_b64"] as? String ?? credIdB64

            if let prfB64 = dict["prfOutputB64"] as? String, !prfB64.isEmpty,
               let prfBytes = IOSBase64UrlCodec.decode(prfB64), prfBytes.count == 32,
               let vaultDict = resJson["vault_wrap"] as? [String: Any],
               let vaultData = try? JSONSerialization.data(withJSONObject: vaultDict),
               let vault = try? JSONDecoder().decode(IOSEncryptedMasterVault.self, from: vaultData),
               let ownerPkRaw = Data(base64Encoded: ownerPkB64),
               let credRaw = IOSBase64UrlCodec.decode(returnedCredId) {
                let seed = try IOSMasterVaultCrypto.open(
                    vault: vault,
                    ownerPubkey: ownerPkRaw,
                    credId: credRaw,
                    prfOutputFirst: prfBytes
                )
                let master = try IOSMasterIdentity(seed: seed)
                let snap = try await self.iosEnrollAndPersistDevice(
                    signalUrl: signalUrl,
                    ownerBearerToken: sessionToken,
                    master: master,
                    displayName: effectiveName
                )
                return [
                    "needsRecoveryUnlock": false,
                    "state": self.snapshotToStateDict(snap),
                ]
            }

            return [
                "needsRecoveryUnlock": true,
                "ownerId": ownerId,
                "ownerPubkeyB64": ownerPkB64,
            ]
        }

        app.handle("openuu.account.createQrEnrollment") { [weak self] _ in
            guard let self,
                  let snap = self.accountCache.load(),
                  let slotURL = OpenuuSignalURLMapper.httpURL(from: snap.signalUrl, path: "/v2/enroll-qr/slot") else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "当前未登录账户"])
            }
            let seed = try await self.keyStore.loadMasterSeed(reason: "验证身份以生成新设备加入二维码")
            let ephemKey = Curve25519.KeyAgreement.PrivateKey()
            let envelope = try IOSQrEnrollmentCrypto.seal(
                masterSeed: seed,
                receiverX25519PublicKey: ephemKey.publicKey.rawRepresentation
            )
            let reqBody = try JSONSerialization.data(withJSONObject: ["envelope": envelope])
            let (respData, http) = try await self.iosAuthorizedData(snap: snap) { token in
                var req = URLRequest(url: slotURL)
                req.httpMethod = "POST"
                req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                req.setValue("application/json", forHTTPHeaderField: "Content-Type")
                req.httpBody = reqBody
                return req
            }
            guard (200..<300).contains(http.statusCode),
                  let resJson = try JSONSerialization.jsonObject(with: respData) as? [String: Any],
                  let slotId = resJson["slot_id"] as? String else {
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "创建扫码会话失败"])
            }
            let expiresAt = (resJson["expires_at"] as? NSNumber)?.int64Value ?? (Int64(Date().timeIntervalSince1970) + 120)
            let normalizedSignal = OpenuuSignalURLMapper.wsURL(from: snap.signalUrl)?.absoluteString ?? snap.signalUrl
            let qrUri = IOSQrEnrollmentCrypto.buildUri(
                signalUrl: normalizedSignal,
                slotId: slotId,
                ephemeralSecret: ephemKey.rawRepresentation
            )
            return [
                "qrUri": qrUri,
                "slotId": slotId,
                "expiresAt": expiresAt,
            ]
        }

        app.handle("openuu.account.joinViaQr") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let qrUri = dict["qrUri"] as? String else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "无效的加入二维码"])
            }
            let deviceName = (dict["deviceName"] as? String)?.trimmingCharacters(in: .whitespacesAndNewlines)
            let effectiveName = (deviceName?.isEmpty == false) ? deviceName! : UIDevice.current.name
            let parsed = try IOSQrEnrollmentCrypto.parseUri(qrUri)
            guard let takeURL = OpenuuSignalURLMapper.httpURL(from: parsed.signalUrl, path: "/v2/enroll-qr/slot/\(parsed.slotId)") else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "二维码服务器地址无效"])
            }
            let (respData, resp) = try await URLSession.shared.data(from: takeURL)
            guard let http = resp as? HTTPURLResponse, (200..<300).contains(http.statusCode),
                  let resJson = try JSONSerialization.jsonObject(with: respData) as? [String: Any],
                  let envDict = resJson["envelope"] as? [String: Any] else {
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "二维码已过期或已被使用"])
            }
            let seed = try IOSQrEnrollmentCrypto.open(
                envelopeDict: envDict,
                receiverX25519SecretKey: parsed.ephemeralSecret
            )
            let master = try IOSMasterIdentity(seed: seed)
            let ownerToken = try await self.iosRecoveryAuth(
                signalUrl: parsed.signalUrl,
                master: master,
                createIfMissing: false
            )
            let snap = try await self.iosEnrollAndPersistDevice(
                signalUrl: parsed.signalUrl,
                ownerBearerToken: ownerToken,
                master: master,
                displayName: effectiveName
            )
            return ["state": self.snapshotToStateDict(snap)]
        }

        app.handle("openuu.account.revokeDevice") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let targetDeviceId = dict["deviceId"] as? String, !targetDeviceId.isEmpty,
                  let snap = self.accountCache.load(),
                  let startURL = OpenuuSignalURLMapper.httpURL(from: snap.signalUrl, path: "/v2/devices/\(targetDeviceId)/revoke/start"),
                  let finishURL = OpenuuSignalURLMapper.httpURL(from: snap.signalUrl, path: "/v2/devices/\(targetDeviceId)/revoke/finish") else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "移除设备参数无效"])
            }
            let seed = try await self.keyStore.loadMasterSeed(reason: "验证身份以永久移除设备")
            let master = try IOSMasterIdentity(seed: seed)
            let startBody = try JSONSerialization.data(withJSONObject: ["known_seq": snap.maxRevocationSeq])
            let (startData, startHttp) = try await self.iosAuthorizedData(snap: snap) { token in
                var startReq = URLRequest(url: startURL)
                startReq.httpMethod = "POST"
                startReq.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                startReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
                startReq.httpBody = startBody
                return startReq
            }
            guard (200..<300).contains(startHttp.statusCode),
                  let startJson = try JSONSerialization.jsonObject(with: startData) as? [String: Any],
                  var nextSeq = (startJson["next_seq"] as? NSNumber)?.uint64Value else {
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "无法开始移除设备"])
            }
            var maxSeq = snap.maxRevocationSeq
            var revokedSet = Set(snap.revokedDeviceIds)
            if let missingRaw = startJson["missing_events"] {
                guard let missingArr = missingRaw as? [[String: Any]] else {
                    throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "服务器返回的撤销增量格式无效"])
                }
                for item in missingArr {
                    let verified = try IOSRevocationEventVerifier.verify(
                        eventDict: item,
                        expectedOwnerPubkeyB64: master.ownerPubkeyB64
                    )
                    revokedSet.insert(verified.revokedDeviceId)
                    maxSeq = max(maxSeq, verified.seq)
                }
            }

            var appliedSeq: UInt64?
            for attempt in 0..<2 {
                let evDict = try master.signRevocationEventDict(
                    seq: nextSeq,
                    revokedDeviceId: targetDeviceId,
                    revokedAtUnix: Int64(Date().timeIntervalSince1970)
                )
                let finBody = try JSONSerialization.data(withJSONObject: ["event": evDict])
                let (finData, finHttp) = try await self.iosAuthorizedData(snap: snap) { token in
                    var finReq = URLRequest(url: finishURL)
                    finReq.httpMethod = "POST"
                    finReq.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                    finReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
                    finReq.httpBody = finBody
                    return finReq
                }
                if (200..<300).contains(finHttp.statusCode) {
                    appliedSeq = nextSeq
                    break
                }
                if finHttp.statusCode == 409 && attempt == 0 {
                    guard let conflict = try JSONSerialization.jsonObject(with: finData) as? [String: Any],
                          let missingArr = conflict["missing_events"] as? [[String: Any]],
                          let retrySeq = (conflict["next_seq"] as? NSNumber)?.uint64Value else {
                        throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "服务器返回的撤销增量格式无效"])
                    }
                    for item in missingArr {
                        let verified = try IOSRevocationEventVerifier.verify(
                            eventDict: item,
                            expectedOwnerPubkeyB64: master.ownerPubkeyB64
                        )
                        revokedSet.insert(verified.revokedDeviceId)
                        maxSeq = max(maxSeq, verified.seq)
                    }
                    nextSeq = retrySeq
                    continue
                }
                let txt = String(data: finData, encoding: .utf8) ?? ""
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "移除设备失败: \(txt)"])
            }

            guard let finalSeq = appliedSeq else {
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "移除设备冲突重试失败"])
            }
            revokedSet.insert(targetDeviceId)
            maxSeq = max(maxSeq, finalSeq)
            if targetDeviceId == snap.deviceId {
                if self.accountCache.load()?.deviceId == snap.deviceId {
                    self.handleSelfRevoked()
                }
            } else if let latest = self.accountCache.load(), latest.deviceId == snap.deviceId {
                let mergedRevoked = Set(latest.revokedDeviceIds).union(revokedSet)
                let mergedSeq = max(latest.maxRevocationSeq, maxSeq)
                let latestToken = self.keyStore.loadSessionToken() ?? latest.sessionToken
                let updated = IOSAccountOfflineSnapshot(
                    ownerId: latest.ownerId,
                    ownerShortId: latest.ownerShortId,
                    ownerPubkeyB64: latest.ownerPubkeyB64,
                    deviceId: latest.deviceId,
                    displayName: latest.displayName,
                    signalUrl: latest.signalUrl,
                    certVersion: latest.certVersion,
                    deviceCertJson: latest.deviceCertJson,
                    sessionToken: latestToken,
                    maxRevocationSeq: mergedSeq,
                    cachedDevices: latest.cachedDevices.filter { !mergedRevoked.contains($0.deviceId) },
                    revokedDeviceIds: Array(mergedRevoked)
                )
                try? self.accountCache.save(updated)
            }
            return [
                "ok": true,
                "seq": finalSeq,
                "revokedDeviceId": targetDeviceId,
            ]
        }

        app.handle("openuu.account.unlockVaultWithPrf") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let credIdB64 = dict["credIdB64"] as? String,
                  let credId = IOSBase64UrlCodec.decode(credIdB64),
                  let prfB64 = dict["prfOutputB64"] as? String,
                  let prfOut = IOSBase64UrlCodec.decode(prfB64),
                  let vaultJson = dict["vaultJson"] as? String,
                  let vaultData = vaultJson.data(using: .utf8),
                  let snap = self.accountCache.load(),
                  let ownerPk = Data(base64Encoded: snap.ownerPubkeyB64) else {
                throw IOSMasterVaultCryptoError.decryptFailed
            }
            let vault = try JSONDecoder().decode(IOSEncryptedMasterVault.self, from: vaultData)
            let seed = try IOSMasterVaultCrypto.open(
                vault: vault,
                ownerPubkey: ownerPk,
                credId: credId,
                prfOutputFirst: prfOut
            )
            try self.keyStore.saveMasterSeed(seed)
            return ["unlocked": true]
        }

        app.handle("openuu.account.exportRecoverySecret") { [weak self] _ in
            guard let self else {
                throw DeviceKeyStoreError.authenticationFailed
            }
            let seed = try await self.keyStore.loadMasterSeed(reason: "验证面容或密码以查看账户恢复密钥")
            let master = try IOSMasterIdentity(seed: seed)
            return ["recoverySecret": master.walletSecret]
        }

        app.handle("openuu.account.verifyHostCert") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let certJson = dict["deviceCertJson"] as? String,
                  let expectedDeviceId = dict["expectedDeviceId"] as? String,
                  !expectedDeviceId.isEmpty,
                  let snap = self.accountCache.load() else {
                throw IOSMasterVaultCryptoError.decryptFailed
            }
            let hostPkB64 = try IOSDeviceCertVerifier.verifyAndExtractHostPubkey(
                deviceCertJson: certJson,
                expectedOwnerPubkeyB64: snap.ownerPubkeyB64,
                expectedDeviceId: expectedDeviceId,
                revokedDeviceIds: Set(snap.revokedDeviceIds)
            )
            return ["hostPubkeyB64": hostPkB64]
        }

        app.handle("openuu.account.renameDevice") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let deviceId = dict["deviceId"] as? String,
                  let newName = dict["newName"] as? String,
                  let snap = self.accountCache.load(),
                  let url = OpenuuSignalURLMapper.httpURL(from: snap.signalUrl, path: "/v2/devices/\(deviceId)") else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "修改设备名称参数无效"])
            }
            let reqBody = try JSONSerialization.data(withJSONObject: ["display_name": newName])
            let (_, http) = try await self.iosAuthorizedData(snap: snap) { token in
                var req = URLRequest(url: url)
                req.httpMethod = "PATCH"
                req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                req.setValue("application/json", forHTTPHeaderField: "Content-Type")
                req.httpBody = reqBody
                return req
            }
            guard (200..<300).contains(http.statusCode) else {
                throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "保存设备备注名失败"])
            }
            return ["deviceId": deviceId, "displayName": newName]
        }

        app.handle("openuu.account.listPasskeys") { [weak self] _ in
            guard let self,
                  let snap = self.accountCache.load(),
                  let url = OpenuuSignalURLMapper.httpURL(from: snap.signalUrl, path: "/v2/account/passkeys") else {
                return ["passkeys": []]
            }
            let seed = try await self.keyStore.loadMasterSeed(reason: "验证身份以查看账户通行密钥")
            let master = try IOSMasterIdentity(seed: seed)
            let (respData, http) = try await self.iosAuthorizedData(snap: snap) { token in
                let ts = Int64(Date().timeIntervalSince1970)
                let ownerSig = try master.signPasskeyAdmin(action: "list", target: "", timestampUnix: ts)
                var req = URLRequest(url: url)
                req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                // The header names are wire identifiers: they keep their
                // pre-rename spelling so a pre-rename server can read them
                // (the server accepts both spellings).
                req.setValue(String(ts), forHTTPHeaderField: "X-rsdesk-Timestamp")
                req.setValue(ownerSig, forHTTPHeaderField: "X-rsdesk-Owner-Sig")
                return req
            }
            guard (200..<300).contains(http.statusCode),
                  let obj = try JSONSerialization.jsonObject(with: respData) as? [String: Any] else {
                return ["passkeys": []]
            }
            return obj
        }

        app.handle("openuu.account.deletePasskey") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let credIdB64 = dict["credIdB64"] as? String,
                  let snap = self.accountCache.load(),
                  let encoded = credIdB64.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed),
                  let url = OpenuuSignalURLMapper.httpURL(from: snap.signalUrl, path: "/v2/account/passkeys/\(encoded)") else {
                return ["deleted": false]
            }
            let seed = try await self.keyStore.loadMasterSeed(reason: "验证身份以删除账户通行密钥")
            let master = try IOSMasterIdentity(seed: seed)
            let (_, http) = try await self.iosAuthorizedData(snap: snap) { token in
                let ts = Int64(Date().timeIntervalSince1970)
                let ownerSig = try master.signPasskeyAdmin(action: "delete", target: credIdB64, timestampUnix: ts)
                var req = URLRequest(url: url)
                req.httpMethod = "DELETE"
                req.setValue("Bearer \(token)", forHTTPHeaderField: "Authorization")
                // The header names are wire identifiers: they keep their
                // pre-rename spelling so a pre-rename server can read them
                // (the server accepts both spellings).
                req.setValue(String(ts), forHTTPHeaderField: "X-rsdesk-Timestamp")
                req.setValue(ownerSig, forHTTPHeaderField: "X-rsdesk-Owner-Sig")
                return req
            }
            let ok = (200..<300).contains(http.statusCode)
            return ["deleted": ok]
        }

        app.handle("openuu.account.signOut") { [weak self] _ in
            guard let self else { return ["ok": true] }
            self.stopAccountDirectoryStream()
            if !self.webRtc.usesService { self.webRtc.disconnect() }
            self.webRtc.forgetPrepared()
            self.keyStore.wipeAllAccountMaterial(cache: self.accountCache)
            return ["ok": true]
        }

        app.handle("openuu.account.connectDirectory") { [weak self] _, reply in
            self?.startAccountDirectoryStream()
            reply.resolve(["ok": true])
        }

        app.handle("openuu.account.disconnectDirectory") { [weak self] _, reply in
            self?.stopAccountDirectoryStream()
            reply.resolve(["ok": true])
        }

        app.handle("openuu.openWindowPair") { [weak self] data in
            // The list these were chosen from is still on its way out, and only one thing can be presented.
            for _ in 0..<40 where self?.presentedViewController != nil { try await Task.sleep(nanoseconds: 50_000_000) }
            guard let self, UIDevice.current.userInterfaceIdiom == .pad, self.windowPair == nil,
                  self.presentedViewController == nil,
                  let dict = data as? [String: Any], let stream = dict["streamId"] as? String,
                  !stream.isEmpty, self.webRtc.activeStreamId == stream,
                  let targets = dict["windows"] as? [[String: Any]],
                  let pair = WindowPairController(client: self.webRtc, targets: targets) else {
                throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "请选择同一次连接里的两个窗口"])
            }
            guard self.webRtc.supportsWindowPair else {
                throw NSError(domain: "openuu", code: 1, userInfo: [
                    NSLocalizedDescriptionKey: "那台 Mac 上的 OpenUU 版本太旧，不能并排打开。更新后再试。",
                ])
            }
            self.imeField.cancelInput()
            self.windowPair = pair
            pair.onFinish = { [weak self] in
                self?.windowPair = nil
                self?.app.send("windowPairClosed")
            }
            let error = await withCheckedContinuation { opened in pair.open(from: self) { opened.resume(returning: $0) } }
            if let error { throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: error]) }
            return ["ok": true]
        }

        app.handle("openuu.sendControl") { [weak self] data, reply in
            guard let self, self.windowPair == nil, let dict = data as? [String: Any] else {
                reply.reject("控制连接不可用")
                return
            }
            if ["switch_window", "restore_physical_display", "launch_app"].contains(dict["type"] as? String ?? "") {
                // The keyboard on screen makes room for the new window. A real one is not in the way.
                if GCKeyboard.coalesced == nil { self.imeField.cancelInput() } else { self.imeField.startOver() }
            }
            guard self.webRtc.sendControl(dict) else {
                reply.reject("控制连接不可用")
                return
            }
            reply.resolve(["ok": true])
        }

        app.handle("openuu.sendPointer") { [weak self] data, _ in
            if let self, self.windowPair == nil, let dict = data as? [String: Any] {
                self.webRtc.sendPointer(dict)
            }
        }

        app.handle("openuu.disconnectSession") { [weak self] _, reply in
            self?.webRtc.disconnect()
            reply.resolve(["ok": true])
        }

        // The page knows when a session is up or on its way, also between two tries.
        app.handle("openuu.keepAwake") { [weak self] data, _ in
            self?.keepAwake((data as? [String: Any])?["on"] as? Bool == true)
        }

        app.handle("openuu.focusIme") { [weak self] data, reply in
            let focused = (data as? [String: Any])?["focused"] as? Bool ?? true
            if let self, focused, self.windowPair == nil {
                self.imeField.isHidden = false
                self.imeField.beginInput()
            } else {
                self?.imeField.cancelInput()
            }
            reply.resolve(["focused": self?.imeField.isFirstResponder == true])
        }

        app.handle("openuu.placeIme") { [weak self] data, _ in
            guard let self, let point = data as? [String: Any], let x = point["x"] as? Double, let y = point["y"] as? Double else { return }
            self.imeField.move(to: CGPoint(x: x, y: y))
        }
    }

    /// The list of Macs is on the screen: the signaling socket is opened and the connection nodes of each listed Mac are
    /// asked for now, so that a tap finds both ready. Only what needs no prompt is used, and a failure shows nothing.
    private func warmConnection(signalURL: URL, hosts: [[String: Any]]) {
        let hostIds = hosts.compactMap { $0["host_id"] as? String }
        if let profile = (try? serviceStore.loadServiceProfile()) ?? nil, profile.service.signalURL == signalURL {
            webRtc.warmSignaling(signalURL: signalURL, service: profile.service)
            webRtc.prefetchConnectionNodes(signalURL: signalURL, hostIds: hostIds, deviceId: profile.deviceId,
                                           sessionToken: nil, service: profile.service)
        } else if let snap = accountCache.load(), OpenuuSignalURLMapper.wsURL(from: snap.signalUrl) == signalURL {
            let token = keyStore.loadSessionToken() ?? snap.sessionToken
            webRtc.warmSignaling(signalURL: signalURL, service: nil)
            webRtc.prefetchConnectionNodes(signalURL: signalURL, hostIds: hostIds, deviceId: snap.deviceId,
                                           sessionToken: token.isEmpty ? nil : token, service: nil)
        } else if let deviceId = try? keyStore.persistentDeviceId() {
            webRtc.warmSignaling(signalURL: signalURL, service: nil)
            webRtc.prefetchConnectionNodes(signalURL: signalURL, hostIds: hostIds, deviceId: deviceId,
                                           sessionToken: nil, service: nil)
        }
    }

    private func connect(signalURL: URL, hostId: String, streamId: String, viewport: String, input: [String: Any]) throws {
        let suppliedKey = input["hostPubkeyB64"] as? String ?? ""
        let suppliedId = input["deviceId"] as? String ?? ""
        let resume = input["resume"] as? Bool == true
        if let cert = input["deviceCertJson"] as? String, !cert.isEmpty {
            guard let snap = accountCache.load(), snap.deviceId == suppliedId, snap.deviceCertJson == cert,
                  OpenuuSignalURLMapper.wsURL(from: snap.signalUrl) == signalURL,
                  let host = snap.cachedDevices.first(where: { $0.deviceId == hostId }) else {
                throw IOSServiceError.mismatch
            }
            let pin = try IOSDeviceCertVerifier.verifyAndExtractHostPubkey(
                deviceCertJson: host.deviceCertJson, expectedOwnerPubkeyB64: snap.ownerPubkeyB64,
                expectedDeviceId: hostId, revokedDeviceIds: Set(snap.revokedDeviceIds)
            )
            guard pin == suppliedKey else { throw IOSServiceError.mismatch }
            webRtc.connect(
                signalURL: signalURL, hostId: hostId, deviceId: snap.deviceId, hostPubkeyB64: pin,
                streamId: streamId, viewportJson: viewport, resume: resume, keyStore: keyStore,
                sessionToken: keyStore.loadSessionToken() ?? snap.sessionToken,
                deviceCertJson: snap.deviceCertJson, knownRevocationSeq: snap.maxRevocationSeq,
                refreshSessionToken: { [weak self] in
                    guard let self else { throw DeviceKeyStoreError.authenticationFailed }
                    return try await self.iosRefreshDeviceSessionToken(signalUrl: snap.signalUrl, deviceId: snap.deviceId)
                }
            )
            return
        }

        if let profile = try serviceStore.loadServiceProfile(),
           profile.service.signalURL == signalURL || profile.hosts.contains(where: { $0.hostId == hostId }) {
            guard let raw = input["signalUrl"] as? String, try serviceStore.persistentDeviceId() == suppliedId else {
                throw IOSServiceError.mismatch
            }
            let target = try profile.trustedHost(signalUrl: raw, hostId: hostId, hostPubkeyB64: suppliedKey, deviceId: suppliedId)
            webRtc.connect(
                signalURL: profile.service.signalURL, hostId: target.hostId, deviceId: profile.deviceId,
                hostPubkeyB64: target.hostPubkeyB64, streamId: streamId, viewportJson: viewport,
                resume: resume, keyStore: serviceStore, service: profile.service
            )
            return
        }

        guard let pin = keyStore.pinnedHostPubkey(hostId: hostId), suppliedKey.isEmpty || pin == suppliedKey else {
            throw IOSServiceError.mismatch
        }
        let deviceId = try keyStore.persistentDeviceId()
        webRtc.connect(signalURL: signalURL, hostId: hostId, deviceId: deviceId, hostPubkeyB64: pin,
                       streamId: streamId, viewportJson: viewport, resume: resume, keyStore: keyStore)
    }

    private func snapshotToStateDict(_ snap: IOSAccountOfflineSnapshot) -> [String: Any] {
        let mappedDevices: [[String: Any]] = snap.cachedDevices.map { d in
            var item: [String: Any] = [
                "deviceId": d.deviceId,
                "displayName": d.displayName,
                "platform": d.platform,
                "canBeControlled": d.canBeControlled,
                "canControl": d.canControl,
                "sharingEnabled": d.sharingEnabled,
                "certVersion": Int(d.certVersion),
                "deviceCertJson": d.deviceCertJson,
                "online": d.online,
                "lastSeenAt": d.lastSeenAt,
                "isCurrentDevice": d.isCurrentDevice,
            ]
            if let hpk = d.hostPubkeyB64 {
                item["hostPubkeyB64"] = hpk
            }
            return item
        }
        return [
            "ownerId": snap.ownerId,
            "ownerShortId": snap.ownerShortId,
            "ownerPubkeyB64": snap.ownerPubkeyB64,
            "displayName": snap.displayName,
            "deviceId": snap.deviceId,
            "signalUrl": snap.signalUrl,
            "certVersion": Int(snap.certVersion),
            "deviceCertJson": snap.deviceCertJson,
            "sharingEnabled": false,
            "canBeControlled": false,
            "maxRevocationSeq": snap.maxRevocationSeq,
            "cachedDevices": mappedDevices,
            "revokedDeviceIds": snap.revokedDeviceIds,
        ]
    }

    private func iosRecoveryAuth(
        signalUrl: String,
        master: IOSMasterIdentity,
        createIfMissing: Bool
    ) async throws -> String {
        guard let chURL = OpenuuSignalURLMapper.httpURL(from: signalUrl, path: "/v2/auth/recovery/challenge"),
              let verifyURL = OpenuuSignalURLMapper.httpURL(from: signalUrl, path: "/v2/auth/recovery/verify") else {
            throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "服务器地址无效"])
        }
        var chReq = URLRequest(url: chURL)
        chReq.httpMethod = "POST"
        chReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
        chReq.httpBody = try JSONSerialization.data(withJSONObject: ["owner_pubkey_b64": master.ownerPubkeyB64])
        let (chData, chResp) = try await URLSession.shared.data(for: chReq)
        guard let chHttp = chResp as? HTTPURLResponse, (200..<300).contains(chHttp.statusCode),
              let chJson = try JSONSerialization.jsonObject(with: chData) as? [String: Any],
              let challengeId = chJson["challenge_id"] as? String,
              let challengeB64 = chJson["challenge_b64"] as? String,
              let challengeBytes = Data(base64Encoded: challengeB64) else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "获取账户认证挑战失败"])
        }
        let sigB64 = try master.sign(challengeBytes).base64EncodedString()
        var vReq = URLRequest(url: verifyURL)
        vReq.httpMethod = "POST"
        vReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
        vReq.httpBody = try JSONSerialization.data(withJSONObject: [
            "challenge_id": challengeId,
            "owner_pubkey_b64": master.ownerPubkeyB64,
            "signature_b64": sigB64,
            "create_if_missing": createIfMissing,
            "display_name": "我的账户",
        ])
        let (vData, vResp) = try await URLSession.shared.data(for: vReq)
        guard let vHttp = vResp as? HTTPURLResponse, (200..<300).contains(vHttp.statusCode),
              let vJson = try JSONSerialization.jsonObject(with: vData) as? [String: Any],
              let token = vJson["session_token"] as? String else {
            let txt = String(data: vData, encoding: .utf8) ?? ""
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "账户验证失败: \(txt)"])
        }
        return token
    }

    private func iosFetchDeviceSessionToken(
        signalUrl: String,
        deviceId: String,
        persistForExistingSnapshot: Bool = true
    ) async throws -> String {
        guard let chURL = OpenuuSignalURLMapper.httpURL(from: signalUrl, path: "/v2/auth/device/challenge"),
              let verifyURL = OpenuuSignalURLMapper.httpURL(from: signalUrl, path: "/v2/auth/device/verify") else {
            throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "服务器地址无效"])
        }
        var chReq = URLRequest(url: chURL)
        chReq.httpMethod = "POST"
        chReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
        chReq.httpBody = try JSONSerialization.data(withJSONObject: [
            "device_id": deviceId,
            "actor": "controller",
        ])
        let (chData, chResp) = try await URLSession.shared.data(for: chReq)
        guard let chHttp = chResp as? HTTPURLResponse else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "获取设备认证挑战失败"])
        }
        if chHttp.statusCode == 403,
           (String(data: chData, encoding: .utf8) ?? "").contains("device_revoked") {
            if accountCache.load()?.deviceId == deviceId {
                handleSelfRevoked()
            }
            throw NSError(domain: "openuu", code: 403, userInfo: [NSLocalizedDescriptionKey: "此设备已被撤销"])
        }
        guard (200..<300).contains(chHttp.statusCode),
              let chJson = try JSONSerialization.jsonObject(with: chData) as? [String: Any],
              let challengeId = chJson["challenge_id"] as? String,
              let nonceB64 = chJson["nonce_b64"] as? String,
              let nonceBytes = Data(base64Encoded: nonceB64) else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "获取设备认证挑战失败"])
        }
        let sigB64 = try await keyStore.signRawNonce(nonce: nonceBytes, reason: "验证本机设备身份以同步设备列表")
        var vReq = URLRequest(url: verifyURL)
        vReq.httpMethod = "POST"
        vReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
        vReq.httpBody = try JSONSerialization.data(withJSONObject: [
            "challenge_id": challengeId,
            "device_id": deviceId,
            "actor": "controller",
            "signature_b64": sigB64,
        ])
        let (vData, vResp) = try await URLSession.shared.data(for: vReq)
        guard let vHttp = vResp as? HTTPURLResponse else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "设备会话认证失败"])
        }
        if vHttp.statusCode == 403,
           (String(data: vData, encoding: .utf8) ?? "").contains("device_revoked") {
            if accountCache.load()?.deviceId == deviceId {
                handleSelfRevoked()
            }
            throw NSError(domain: "openuu", code: 403, userInfo: [NSLocalizedDescriptionKey: "此设备已被撤销"])
        }
        guard (200..<300).contains(vHttp.statusCode),
              let vJson = try JSONSerialization.jsonObject(with: vData) as? [String: Any],
              let token = vJson["session_token"] as? String else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "设备会话认证失败"])
        }
        if !persistForExistingSnapshot {
            return token
        }
        guard let cur = accountCache.load(), cur.deviceId == deviceId else {
            throw NSError(domain: "openuu", code: 409, userInfo: [NSLocalizedDescriptionKey: "账户状态已变更，请重新操作"])
        }
        try keyStore.saveSessionToken(token)
        let updated = IOSAccountOfflineSnapshot(
            ownerId: cur.ownerId,
            ownerShortId: cur.ownerShortId,
            ownerPubkeyB64: cur.ownerPubkeyB64,
            deviceId: cur.deviceId,
            displayName: cur.displayName,
            signalUrl: cur.signalUrl,
            certVersion: cur.certVersion,
            deviceCertJson: cur.deviceCertJson,
            sessionToken: token,
            maxRevocationSeq: cur.maxRevocationSeq,
            cachedDevices: cur.cachedDevices,
            revokedDeviceIds: cur.revokedDeviceIds
        )
        try? accountCache.save(updated)
        return token
    }

    private func iosClearCachedSessionToken(forDeviceId expectedDeviceId: String) {
        guard let cur = accountCache.load(), cur.deviceId == expectedDeviceId else { return }
        keyStore.clearSessionToken()
        if !cur.sessionToken.isEmpty {
            let updated = IOSAccountOfflineSnapshot(
                ownerId: cur.ownerId,
                ownerShortId: cur.ownerShortId,
                ownerPubkeyB64: cur.ownerPubkeyB64,
                deviceId: cur.deviceId,
                displayName: cur.displayName,
                signalUrl: cur.signalUrl,
                certVersion: cur.certVersion,
                deviceCertJson: cur.deviceCertJson,
                sessionToken: "",
                maxRevocationSeq: cur.maxRevocationSeq,
                cachedDevices: cur.cachedDevices,
                revokedDeviceIds: cur.revokedDeviceIds
            )
            try? accountCache.save(updated)
        }
    }

    private func iosRefreshDeviceSessionToken(signalUrl: String, deviceId: String) async throws -> String {
        iosClearCachedSessionToken(forDeviceId: deviceId)
        return try await iosFetchDeviceSessionToken(signalUrl: signalUrl, deviceId: deviceId)
    }

    private func iosEnsureDeviceSessionToken(snap: IOSAccountOfflineSnapshot) async throws -> String {
        if let existing = keyStore.loadSessionToken(), !existing.isEmpty {
            return existing
        }
        if !snap.sessionToken.isEmpty {
            return snap.sessionToken
        }
        return try await iosFetchDeviceSessionToken(signalUrl: snap.signalUrl, deviceId: snap.deviceId)
    }

    private func iosAuthorizedData(
        snap: IOSAccountOfflineSnapshot,
        buildRequest: (String) throws -> URLRequest
    ) async throws -> (Data, HTTPURLResponse) {
        let token = try await iosEnsureDeviceSessionToken(snap: snap)
        let req = try buildRequest(token)
        let (data, resp) = try await URLSession.shared.data(for: req)
        guard let http = resp as? HTTPURLResponse else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "网络请求失败"])
        }
        if http.statusCode != 401 {
            return (data, http)
        }
        let refreshed = try await iosRefreshDeviceSessionToken(signalUrl: snap.signalUrl, deviceId: snap.deviceId)
        let retryReq = try buildRequest(refreshed)
        let (retryData, retryResp) = try await URLSession.shared.data(for: retryReq)
        guard let retryHttp = retryResp as? HTTPURLResponse else {
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "网络请求失败"])
        }
        return (retryData, retryHttp)
    }

    private func iosEnrollAndPersistDevice(
        signalUrl: String,
        ownerBearerToken: String,
        master: IOSMasterIdentity,
        displayName: String
    ) async throws -> IOSAccountOfflineSnapshot {
        guard let wsURL = OpenuuSignalURLMapper.wsURL(from: signalUrl),
              let enrollURL = OpenuuSignalURLMapper.httpURL(from: wsURL, path: "/v2/devices/enroll") else {
            throw NSError(domain: "openuu", code: 1, userInfo: [NSLocalizedDescriptionKey: "服务器地址无效"])
        }
        let normalizedSignalUrl = wsURL.absoluteString
        let deviceId = "ios-\(UUID().uuidString.lowercased())"
        let spkiB64 = try await keyStore.ensurePublicKeySpkiBase64(reason: "验证本机身份以加入账户")
        guard let spkiDer = Data(base64Encoded: spkiB64) else {
            throw DeviceKeyStoreError.invalidNonce
        }
        let platform = (UIDevice.current.userInterfaceIdiom == .pad) ? "ipad_os" : "ios"
        let certDict = try master.signDeviceCertificateDict(
            certVersion: 1,
            deviceId: deviceId,
            devicePubkeySpkiDer: spkiDer,
            platform: platform,
            issuedAtUnix: Int64(Date().timeIntervalSince1970)
        )
        let certData = try JSONSerialization.data(withJSONObject: certDict, options: [])
        let certJson = String(data: certData, encoding: .utf8) ?? "{}"

        var enrollReq = URLRequest(url: enrollURL)
        enrollReq.httpMethod = "POST"
        enrollReq.setValue("Bearer \(ownerBearerToken)", forHTTPHeaderField: "Authorization")
        enrollReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
        enrollReq.httpBody = try JSONSerialization.data(withJSONObject: [
            "display_name": displayName,
            "device_cert": certDict,
        ])
        let (enrollData, enrollResp) = try await URLSession.shared.data(for: enrollReq)
        guard let enrollHttp = enrollResp as? HTTPURLResponse, (200..<300).contains(enrollHttp.statusCode) else {
            let txt = String(data: enrollData, encoding: .utf8) ?? ""
            throw NSError(domain: "openuu", code: 2, userInfo: [NSLocalizedDescriptionKey: "登记本机设备失败: \(txt)"])
        }

        try keyStore.saveMasterSeed(master.seed)
        let deviceToken = try await iosFetchDeviceSessionToken(
            signalUrl: normalizedSignalUrl,
            deviceId: deviceId,
            persistForExistingSnapshot: false
        )

        let snap = IOSAccountOfflineSnapshot(
            ownerId: master.ownerId,
            ownerShortId: master.ownerShortId,
            ownerPubkeyB64: master.ownerPubkeyB64,
            deviceId: deviceId,
            displayName: displayName,
            signalUrl: normalizedSignalUrl,
            certVersion: 1,
            deviceCertJson: certJson,
            sessionToken: deviceToken,
            maxRevocationSeq: 0,
            cachedDevices: [],
            revokedDeviceIds: []
        )
        try keyStore.saveSessionToken(deviceToken)
        try accountCache.save(snap)
        return snap
    }

    @objc private func handleAppWillEnterForeground() {
        guard directoryNeedsAuthResume, accountCache.load() != nil else { return }
        directoryNeedsAuthResume = false
        startAccountDirectoryStream()
    }

    private func stopAccountDirectoryStream() {
        directoryNeedsAuthResume = false
        directoryGeneration &+= 1
        directoryReconnectTask?.cancel()
        directoryReconnectTask = nil
        directorySocket?.cancel(with: .goingAway, reason: nil)
        directorySocket = nil
    }

    private func startAccountDirectoryStream() {
        stopAccountDirectoryStream()
        directoryNeedsAuthResume = false
        directoryBackoffSecs = 2
        let gen = directoryGeneration
        guard let snap = accountCache.load() else { return }
        let existingToken = keyStore.loadSessionToken() ?? snap.sessionToken
        if !existingToken.isEmpty {
            openAccountDirectorySocket(generation: gen)
        } else {
            scheduleAccountDirectoryReconnect(generation: gen, forceRefreshToken: true, immediate: true)
        }
    }

    private func openAccountDirectorySocket(generation: UInt64) {
        guard generation == directoryGeneration,
              let snap = accountCache.load(),
              let wsURL = OpenuuSignalURLMapper.wsURL(from: snap.signalUrl) else {
            return
        }
        let token = keyStore.loadSessionToken() ?? snap.sessionToken
        guard !token.isEmpty else {
            scheduleAccountDirectoryReconnect(generation: generation, forceRefreshToken: true, immediate: true)
            return
        }

        directorySocket?.cancel(with: .goingAway, reason: nil)
        var request = URLRequest(url: wsURL)
        request.setValue("1", forHTTPHeaderField: "x-openuu-windows-platform")
        let task = URLSession(configuration: .default).webSocketTask(with: request)
        directorySocket = task
        task.resume()

        let authObj: [String: Any] = [
            "type": "auth_session",
            "session_token": token,
            "device_id": snap.deviceId,
            "actor": "controller",
            "last_revocation_seq": snap.maxRevocationSeq,
        ]
        if let data = try? JSONSerialization.data(withJSONObject: authObj),
           let text = String(data: data, encoding: .utf8) {
            task.send(.string(text)) { _ in }
        }
        receiveAccountDirectoryFrame(
            task: task,
            generation: generation,
            currentDeviceId: snap.deviceId,
            expectedOwnerPubkeyB64: snap.ownerPubkeyB64
        )
    }

    private func scheduleAccountDirectoryReconnect(
        generation: UInt64,
        forceRefreshToken: Bool,
        immediate: Bool = false
    ) {
        guard generation == directoryGeneration, accountCache.load() != nil else { return }
        directoryReconnectTask?.cancel()
        let delaySecs: UInt64
        if immediate {
            delaySecs = 0
        } else {
            delaySecs = directoryBackoffSecs
            directoryBackoffSecs = min(directoryBackoffSecs * 2, 30)
        }
        directoryReconnectTask = Task { @MainActor [weak self] in
            if delaySecs > 0 {
                try? await Task.sleep(nanoseconds: delaySecs * 1_000_000_000)
            }
            guard let self,
                  !Task.isCancelled,
                  self.directoryGeneration == generation,
                  let snap = self.accountCache.load() else {
                return
            }
            if forceRefreshToken || (self.keyStore.loadSessionToken() ?? snap.sessionToken).isEmpty {
                do {
                    _ = try await self.iosRefreshDeviceSessionToken(
                        signalUrl: snap.signalUrl,
                        deviceId: snap.deviceId
                    )
                } catch {
                    switch error {
                    case DeviceKeyStoreError.authenticationCanceled, DeviceKeyStoreError.authenticationInterrupted,
                         DeviceKeyStoreError.authenticationFailed:
                        self.directoryNeedsAuthResume = true
                        self.app.send("accountEvent", [
                            "type": "connection_state",
                            "state": "auth_required",
                        ])
                        return
                    default: break
                    }
                    if self.directoryGeneration == generation, self.accountCache.load() != nil {
                        self.scheduleAccountDirectoryReconnect(generation: generation, forceRefreshToken: true)
                    }
                    return
                }
            }
            guard !Task.isCancelled, self.directoryGeneration == generation else { return }
            self.openAccountDirectorySocket(generation: generation)
        }
    }

    private func sendRevocationAck(task: URLSessionWebSocketTask, appliedSeq: UInt64) {
        let ack: [String: Any] = [
            "type": "revocation_ack",
            "applied_seq": appliedSeq,
        ]
        if let data = try? JSONSerialization.data(withJSONObject: ack),
           let text = String(data: data, encoding: .utf8) {
            task.send(.string(text)) { _ in }
        }
    }

    private func receiveAccountDirectoryFrame(
        task: URLSessionWebSocketTask,
        generation: UInt64,
        currentDeviceId: String,
        expectedOwnerPubkeyB64: String
    ) {
        task.receive { [weak self] result in
            Task { @MainActor [weak self] in
                guard let self,
                      self.directoryGeneration == generation,
                      self.directorySocket === task else { return }
                switch result {
                case .success(.string(let text)):
                    if let data = text.data(using: .utf8),
                       let json = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
                       let type = json["type"] as? String {
                        if type == "error" {
                            let code = json["code"] as? String ?? ""
                            if code == "device_revoked" {
                                if self.accountCache.load()?.deviceId == currentDeviceId {
                                    self.handleSelfRevoked()
                                }
                                return
                            }
                            if code == "unauthorized" || code == "session_expired" {
                                self.iosClearCachedSessionToken(forDeviceId: currentDeviceId)
                                task.cancel(with: .goingAway, reason: nil)
                                self.directorySocket = nil
                                self.app.send("accountEvent", [
                                    "type": "connection_state",
                                    "state": "reconnecting",
                                ])
                                self.scheduleAccountDirectoryReconnect(generation: generation, forceRefreshToken: true)
                                return
                            }
                        }
                        if type == "revocation_sync",
                           let rawEvents = json["events"] as? [[String: Any]] {
                            var verifiedRevokedIds: [String] = []
                            var maxSeq: UInt64 = 0
                            var selfRevoked = false
                            for ev in rawEvents {
                                guard let verified = try? IOSRevocationEventVerifier.verify(
                                    eventDict: ev,
                                    expectedOwnerPubkeyB64: expectedOwnerPubkeyB64
                                ) else {
                                    continue
                                }
                                if verified.revokedDeviceId == currentDeviceId {
                                    selfRevoked = true
                                }
                                verifiedRevokedIds.append(verified.revokedDeviceId)
                                maxSeq = max(maxSeq, verified.seq)
                            }
                            if !verifiedRevokedIds.isEmpty {
                                self.sendRevocationAck(task: task, appliedSeq: maxSeq)
                                if selfRevoked {
                                    if self.accountCache.load()?.deviceId == currentDeviceId {
                                        self.handleSelfRevoked()
                                    }
                                    return
                                }
                                guard let cur = self.accountCache.load(), cur.deviceId == currentDeviceId else {
                                    return
                                }
                                let removedSet = Set(verifiedRevokedIds)
                                let mergedRevoked = Array(Set(cur.revokedDeviceIds).union(removedSet))
                                let updated = IOSAccountOfflineSnapshot(
                                    ownerId: cur.ownerId,
                                    ownerShortId: cur.ownerShortId,
                                    ownerPubkeyB64: cur.ownerPubkeyB64,
                                    deviceId: cur.deviceId,
                                    displayName: cur.displayName,
                                    signalUrl: cur.signalUrl,
                                    certVersion: cur.certVersion,
                                    deviceCertJson: cur.deviceCertJson,
                                    sessionToken: cur.sessionToken,
                                    maxRevocationSeq: max(cur.maxRevocationSeq, maxSeq),
                                    cachedDevices: cur.cachedDevices.filter { !removedSet.contains($0.deviceId) },
                                    revokedDeviceIds: mergedRevoked
                                )
                                try? self.accountCache.save(updated)
                                self.app.send("accountEvent", [
                                    "type": "revocation",
                                    "revokedDeviceIds": verifiedRevokedIds,
                                    "maxRevocationSeq": updated.maxRevocationSeq,
                                ])
                            }
                        }
                        if type == "device_directory_snapshot" {
                            self.directoryBackoffSecs = 2
                            var verifiedRevokedIds: Set<String> = []
                            var verifiedMaxSeq: UInt64 = 0
                            var selfRevoked = false
                            if let revs = json["revocations"] as? [[String: Any]] {
                                for ev in revs {
                                    guard let verified = try? IOSRevocationEventVerifier.verify(
                                        eventDict: ev,
                                        expectedOwnerPubkeyB64: expectedOwnerPubkeyB64
                                    ) else {
                                        continue
                                    }
                                    verifiedRevokedIds.insert(verified.revokedDeviceId)
                                    verifiedMaxSeq = max(verifiedMaxSeq, verified.seq)
                                    if verified.revokedDeviceId == currentDeviceId {
                                        selfRevoked = true
                                    }
                                }
                            }
                            if selfRevoked {
                                self.sendRevocationAck(task: task, appliedSeq: verifiedMaxSeq)
                                if self.accountCache.load()?.deviceId == currentDeviceId {
                                    self.handleSelfRevoked()
                                }
                                return
                            }
                            guard let cur = self.accountCache.load(), cur.deviceId == currentDeviceId else {
                                return
                            }
                            let rawDevices = json["devices"] as? [[String: Any]] ?? []
                            var cachedDevices: [IOSAccountCachedDevice] = []
                            let mapped: [[String: Any]] = rawDevices.compactMap { d in
                                let devId = d["device_id"] as? String ?? ""
                                guard !devId.isEmpty, !verifiedRevokedIds.contains(devId) else { return nil }
                                let disp = d["display_name"] as? String ?? devId
                                let plat = d["platform"] as? String ?? "mac_os"
                                let canBe = d["can_be_controlled"] as? Bool ?? false
                                let canCtrl = d["can_control"] as? Bool ?? true
                                let sharing = d["sharing_enabled"] as? Bool ?? false
                                let hpk = d["host_pubkey_b64"] as? String
                                let rawCv = d["cert_version"] as? Int ?? 1
                                let cv = UInt32(clamping: max(rawCv, 1))
                                let certJson = d["device_cert_json"] as? String ?? ""
                                let online = d["online"] as? Bool ?? false
                                let lastSeen = (d["last_seen_at"] as? NSNumber)?.int64Value ?? 0
                                cachedDevices.append(IOSAccountCachedDevice(
                                    deviceId: devId,
                                    displayName: disp,
                                    platform: plat,
                                    canBeControlled: canBe,
                                    canControl: canCtrl,
                                    sharingEnabled: sharing,
                                    hostPubkeyB64: hpk,
                                    certVersion: cv,
                                    deviceCertJson: certJson,
                                    online: online,
                                    lastSeenAt: lastSeen,
                                    isCurrentDevice: devId == currentDeviceId
                                ))
                                var item: [String: Any] = [
                                    "deviceId": devId,
                                    "displayName": disp,
                                    "platform": plat,
                                    "canBeControlled": canBe,
                                    "canControl": canCtrl,
                                    "sharingEnabled": sharing,
                                    "certVersion": Int(cv),
                                    "deviceCertJson": certJson,
                                    "online": online,
                                    "lastSeenAt": lastSeen,
                                    "isCurrentDevice": devId == currentDeviceId,
                                ]
                                if let hpk {
                                    item["hostPubkeyB64"] = hpk
                                }
                                return item
                            }
                            let appliedSeq = max(verifiedMaxSeq, cur.maxRevocationSeq)
                            self.sendRevocationAck(task: task, appliedSeq: appliedSeq)
                            let updated = IOSAccountOfflineSnapshot(
                                ownerId: cur.ownerId,
                                ownerShortId: cur.ownerShortId,
                                ownerPubkeyB64: cur.ownerPubkeyB64,
                                deviceId: cur.deviceId,
                                displayName: cur.displayName,
                                signalUrl: cur.signalUrl,
                                certVersion: cur.certVersion,
                                deviceCertJson: cur.deviceCertJson,
                                sessionToken: cur.sessionToken,
                                maxRevocationSeq: appliedSeq,
                                cachedDevices: cachedDevices,
                                revokedDeviceIds: Array(Set(cur.revokedDeviceIds).union(verifiedRevokedIds))
                            )
                            try? self.accountCache.save(updated)
                            self.app.send("accountEvent", [
                                "type": "snapshot",
                                "devices": mapped,
                                "maxRevocationSeq": appliedSeq,
                            ])
                            self.app.send("accountEvent", [
                                "type": "connection_state",
                                "state": "connected",
                            ])
                        }
                        if type == "device_presence_changed" {
                            self.app.send("accountEvent", [
                                "type": "presence",
                                "deviceId": json["device_id"] as? String ?? "",
                                "online": json["online"] as? Bool ?? false,
                                "lastSeenAt": json["last_seen_at"] as? Int64 ?? 0,
                                "sharingEnabled": json["sharing_enabled"] as? Bool ?? false,
                            ])
                        }
                        if type == "device_renamed" {
                            self.app.send("accountEvent", [
                                "type": "renamed",
                                "deviceId": json["device_id"] as? String ?? "",
                                "displayName": json["display_name"] as? String ?? "",
                            ])
                        }
                    }
                    self.receiveAccountDirectoryFrame(
                        task: task,
                        generation: generation,
                        currentDeviceId: currentDeviceId,
                        expectedOwnerPubkeyB64: expectedOwnerPubkeyB64
                    )
                case .success:
                    self.receiveAccountDirectoryFrame(
                        task: task,
                        generation: generation,
                        currentDeviceId: currentDeviceId,
                        expectedOwnerPubkeyB64: expectedOwnerPubkeyB64
                    )
                case .failure:
                    self.directorySocket = nil
                    self.app.send("accountEvent", [
                        "type": "connection_state",
                        "state": "reconnecting",
                    ])
                    self.scheduleAccountDirectoryReconnect(generation: generation, forceRefreshToken: false)
                }
            }
        }
    }

    private func handleSelfRevoked() {
        stopAccountDirectoryStream()
        if !webRtc.usesService { webRtc.disconnect() }
        keyStore.wipeAllAccountMaterial(cache: accountCache)
        app.send("accountEvent", [
            "type": "revoked_self",
            "reason": "device_revoked",
        ])
    }
}

extension MainViewController: WebRtcClientDelegate {
    public func webRtcClient(_ client: WebRtcClient, didUpdateStatus json: [String: Any]) {
        if let phase = json["phase"] as? String, ["failed", "ended", "switching_relay"].contains(phase) {
            resignRemoteInput()
            windowPair?.finish(error: "连接断过一次，请重新并排打开")
        }
        app.send("sessionStatus", json)
    }

    public func webRtcClient(_ client: WebRtcClient, didReceiveControl json: [String: Any]) {
        windowPair?.receive(json)
        if json["type"] as? String == "session_locked", json["locked"] as? Bool == true,
           json["controllable"] as? Bool != true {
            imeField.cancelInput()
        }
        if json["type"] as? String == "clipboard_text",
           let text = json["text"] as? String {
            UIPasteboard.general.string = text
        }
        app.send("remoteControl", json)
    }
}

extension MainViewController {
    func resignRemoteInput(in scene: UIScene? = nil) {
        imeField.cancelInput()
        windowPair?.clearFocus(in: scene)
    }

    func endRemoteSession() {
        resignRemoteInput()
        webRtc.disconnect()
        // The page of a closed window says nothing more.
        keepAwake(false)
    }
}

@MainActor
private final class QrScannerViewController: UIViewController, AVCaptureMetadataOutputObjectsDelegate {
    var onResult: ((String) -> Void)?
    var onCancel: ((String) -> Void)?
    private var captureSession: AVCaptureSession?
    private var completed = false

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .black

        let closeBtn = UIButton(type: .system)
        closeBtn.setTitle("取消", for: .normal)
        closeBtn.tintColor = .white
        closeBtn.addTarget(self, action: #selector(cancelTapped), for: .touchUpInside)
        closeBtn.translatesAutoresizingMaskIntoConstraints = false

        guard let device = AVCaptureDevice.default(for: .video),
              let input = try? AVCaptureDeviceInput(device: device) else {
            completeCancel("无法访问相机")
            return
        }
        let session = AVCaptureSession()
        guard session.canAddInput(input) else {
            completeCancel("相机输入不可用")
            return
        }
        session.addInput(input)
        let output = AVCaptureMetadataOutput()
        guard session.canAddOutput(output) else {
            completeCancel("二维码识别初始化失败")
            return
        }
        session.addOutput(output)
        output.setMetadataObjectsDelegate(self, queue: .main)
        output.metadataObjectTypes = [.qr]

        let preview = AVCaptureVideoPreviewLayer(session: session)
        preview.frame = view.bounds
        preview.videoGravity = .resizeAspectFill
        view.layer.addSublayer(preview)
        view.addSubview(closeBtn)

        NSLayoutConstraint.activate([
            closeBtn.topAnchor.constraint(equalTo: view.safeAreaLayoutGuide.topAnchor, constant: 16),
            closeBtn.trailingAnchor.constraint(equalTo: view.trailingAnchor, constant: -20),
        ])

        captureSession = session
        DispatchQueue.global(qos: .userInitiated).async {
            session.startRunning()
        }
    }

    @objc private func cancelTapped() {
        completeCancel("已取消扫码")
    }

    private func completeCancel(_ reason: String) {
        guard !completed else { return }
        completed = true
        captureSession?.stopRunning()
        dismiss(animated: true) {
            self.onCancel?(reason)
        }
    }

    nonisolated func metadataOutput(
        _ output: AVCaptureMetadataOutput,
        didOutput metadataObjects: [AVMetadataObject],
        from connection: AVCaptureConnection
    ) {
        // The URI scheme is an interchange format: the app generates the
        // pre-rename spelling, so a scanned QR must be accepted under either.
        guard let obj = metadataObjects.first as? AVMetadataMachineReadableCodeObject,
              let val = obj.stringValue,
              val.hasPrefix("openuu://") || val.hasPrefix("rsdesk://") else {
            return
        }
        Task { @MainActor in
            guard !self.completed else { return }
            self.completed = true
            self.captureSession?.stopRunning()
            self.dismiss(animated: true) {
                self.onResult?(val)
            }
        }
    }
}
