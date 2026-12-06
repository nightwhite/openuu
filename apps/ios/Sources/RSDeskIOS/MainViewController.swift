@preconcurrency import AVFoundation
import NativeShell
#if canImport(RSDeskIOSCore)
import RSDeskIOSCore
#endif
import UIKit

@MainActor
public final class MainViewController: UIViewController {
    private let app = NshAppView()
    private let keyStore = DeviceKeyStore()
    private let webRtc = WebRtcClient()
    private let imeField = UITextField()
    private var pendingQrReply: NshHostReply?

    public override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = UIColor(red: 0.071, green: 0.082, blue: 0.122, alpha: 1.0)

        webRtc.delegate = self

        imeField.isHidden = true
        imeField.autocorrectionType = .default
        imeField.returnKeyType = .send
        imeField.delegate = self
        imeField.addTarget(self, action: #selector(imeEditingChanged), for: .editingChanged)
        view.addSubview(imeField)

        app.translatesAutoresizingMaskIntoConstraints = false
        app.params = [
            "platform": UIDevice.current.userInterfaceIdiom == .pad ? "ipad_os" : "ios",
            "widthPt": Double(view.bounds.width),
            "heightPt": Double(view.bounds.height),
            "scale": Double(UIScreen.main.scale),
        ]
        app.register(component: "rsdesk.video") { context in
            RSDeskVideoView(context: context)
        }
        registerHostHandlers()

        view.addSubview(app)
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

    private func registerHostHandlers() {
        app.handle("rsdesk.createWalletSecret") { _ in
            ["secret": RSDeskWalletCodec.createSecret()]
        }

        app.handle("rsdesk.importWalletSecret") { data in
            guard let dict = data as? [String: Any],
                  let secret = dict["secret"] as? String else {
                throw RSDeskWalletError.invalidSecret
            }
            let pubkey = try RSDeskWalletCodec.importSecret(secret)
            return ["pubkeyB64": pubkey]
        }

        app.handle("rsdesk.parsePairingQr") { data in
            guard let dict = data as? [String: Any],
                  let uri = dict["uri"] as? String else {
                throw RSDeskPairingUriError.invalidUri
            }
            let p = try RSDeskPairingUriParser.parse(uri)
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

        app.handle("rsdesk.listOnlineHosts") { data in
            guard let dict = data as? [String: Any],
                  let sigStr = dict["signalUrl"] as? String,
                  let sigUrl = URL(string: sigStr) else {
                throw NSError(domain: "RSDesk", code: 1, userInfo: [NSLocalizedDescriptionKey: "信令地址无效"])
            }
            return try await WebRtcClient.fetchOnlineHosts(signalURL: sigUrl)
        }

        app.handle("rsdesk.pair") { [weak self] data in
            guard let self,
                  let dict = data as? [String: Any],
                  let sigStr = dict["signalUrl"] as? String,
                  let sigUrl = URL(string: sigStr),
                  let code = dict["code"] as? String else {
                throw NSError(domain: "RSDesk", code: 1, userInfo: [NSLocalizedDescriptionKey: "配对参数无效"])
            }
            var hostId = (dict["hostId"] as? String ?? "").trimmingCharacters(in: .whitespacesAndNewlines)
            var hostName = dict["hostName"] as? String ?? hostId
            if hostId.isEmpty {
                let hosts = try await WebRtcClient.fetchOnlineHosts(signalURL: sigUrl)
                guard let first = hosts.first, let firstId = first["host_id"] as? String else {
                    throw NSError(domain: "RSDesk", code: 2, userInfo: [NSLocalizedDescriptionKey: "未在牵线服务器上找到在线的 Mac"])
                }
                hostId = firstId
                hostName = first["host_name"] as? String ?? firstId
            }
            let devId = try self.keyStore.persistentDeviceId()
            let devPubB64 = try await self.keyStore.ensurePublicKeySpkiBase64(reason: "验证本机身份以配对 Mac")
            let devName = dict["deviceName"] as? String ?? UIDevice.current.name
            var res = try await WebRtcClient.pair(
                signalURL: sigUrl,
                hostId: hostId,
                deviceId: devId,
                deviceName: devName,
                devicePubkeySpkiB64: devPubB64,
                code6Digit: code
            )
            res["hostName"] = hostName
            if let hostPkB64 = res["hostPubkeyB64"] as? String, !hostPkB64.isEmpty {
                try self.keyStore.savePinnedHost(hostId: hostId, pubkeyBase64: hostPkB64)
            }
            return res
        }

        app.handle("rsdesk.biometricSign") { [weak self] data in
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

        app.handle("rsdesk.pinHost") { [weak self] data, reply in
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

        app.handle("rsdesk.scanQr") { [weak self] _, reply in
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

        app.handle("rsdesk.attachSession") { [weak self] data, reply in
            guard let self,
                  let dict = data as? [String: Any],
                  let signalStr = dict["signalUrl"] as? String,
                  let signalURL = URL(string: signalStr),
                  let hostId = dict["hostId"] as? String,
                  let streamId = dict["streamId"] as? String else {
                reply.reject("连接参数无效")
                return
            }
            let devId = (try? self.keyStore.persistentDeviceId()) ?? (dict["deviceId"] as? String ?? "ios-device")
            let hostPkB64 = self.keyStore.pinnedHostPubkey(hostId: hostId) ?? (dict["hostPubkeyB64"] as? String ?? "")
            let vpJson = dict["viewportJson"] as? String ?? "{}"
            self.webRtc.connect(
                signalURL: signalURL,
                hostId: hostId,
                deviceId: devId,
                hostPubkeyB64: hostPkB64,
                streamId: streamId,
                viewportJson: vpJson,
                keyStore: self.keyStore
            )
            reply.resolve(["ok": true])
        }

        app.handle("rsdesk.sendControl") { [weak self] data, reply in
            if let dict = data as? [String: Any] {
                self?.webRtc.sendControl(dict)
            }
            reply.resolve(["ok": true])
        }

        app.handle("rsdesk.sendPointer") { [weak self] data, _ in
            if let dict = data as? [String: Any] {
                self?.webRtc.sendPointer(dict)
            }
        }

        app.handle("rsdesk.disconnectSession") { [weak self] _, reply in
            self?.webRtc.disconnect()
            reply.resolve(["ok": true])
        }

        app.handle("rsdesk.focusIme") { [weak self] data, reply in
            let focused = (data as? [String: Any])?["focused"] as? Bool ?? true
            if focused {
                self?.imeField.becomeFirstResponder()
            } else {
                self?.imeField.resignFirstResponder()
            }
            reply.resolve(["focused": focused])
        }
    }
}

extension MainViewController: WebRtcClientDelegate {
    public func webRtcClient(_ client: WebRtcClient, didUpdateStatus json: [String: Any]) {
        app.send("sessionStatus", json)
    }

    public func webRtcClient(_ client: WebRtcClient, didReceiveControl json: [String: Any]) {
        if json["type"] as? String == "clipboard_text",
           let text = json["text"] as? String {
            UIPasteboard.general.string = text
        }
        app.send("remoteControl", json)
    }
}

extension MainViewController: UITextFieldDelegate {
    @objc private func imeEditingChanged() {
        guard imeField.markedTextRange == nil,
              let text = imeField.text,
              !text.isEmpty else {
            return
        }
        commitUtf8Chunks(text)
        imeField.text = ""
    }

    public func textFieldShouldReturn(_ textField: UITextField) -> Bool {
        if let text = textField.text, !text.isEmpty {
            commitUtf8Chunks(text)
            textField.text = ""
        }
        return false
    }

    private func commitUtf8Chunks(_ text: String) {
        var current = ""
        for ch in text {
            let s = String(ch)
            if current.utf8.count + s.utf8.count > IOSTextCommitBuilder.maxUtf8Bytes {
                if !current.isEmpty {
                    try? webRtc.sendTextCommit(current)
                    current = ""
                }
            }
            current.append(ch)
        }
        if !current.isEmpty {
            try? webRtc.sendTextCommit(current)
        }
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
        guard let obj = metadataObjects.first as? AVMetadataMachineReadableCodeObject,
              let val = obj.stringValue,
              val.hasPrefix("rsdesk://") else {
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
