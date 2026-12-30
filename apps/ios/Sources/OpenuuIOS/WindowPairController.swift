import UIKit
#if canImport(OpenuuIOSCore)
import OpenuuIOSCore
#endif

/// One controller owns the connection. A second iPad scene borrows the second
/// renderer; creating or closing that scene never starts another WebRTC peer.
@MainActor
final class WindowPairController: UIViewController {
    static let activityType = "dev.openuu.second-window"
    private let client: WebRtcClient
    private let panes: [RemotePane]
    private let stack = UIStackView()
    private let status = UILabel()
    private let split = UIButton(type: .system)
    private weak var previousVideo: OpenuuVideoView?
    private weak var secondaryScene: UIWindowScene?
    private let token = UUID().uuidString
    private var focus: PairFocus
    private var timeout: Task<Void, Never>?
    private var completion: ((String?) -> Void)?
    private enum Phase { case opening, ready, closing, finished }
    private var phase: Phase = .opening
    private var locked = false
    private var cancelOpening = false
    var onFinish: (() -> Void)?

    init?(client: WebRtcClient, targets: [[String: Any]]) {
        let panes = targets.compactMap { RemotePane(target: $0) }
        guard targets.count == 2, panes.count == 2, panes[0].id != panes[1].id else { return nil }
        self.client = client
        self.panes = panes
        focus = PairFocus(requestID: UInt64.random(in: 1...(1 << 52)), first: panes[0].id, second: panes[1].id)
        super.init(nibName: nil, bundle: nil)
        modalPresentationStyle = .overFullScreen
        for pane in panes { pane.pair = self }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .systemGroupedBackground
        let close = UIButton(type: .system)
        close.setTitle("退出并排", for: .normal)
        close.addTarget(self, action: #selector(closePair), for: .touchUpInside)
        status.font = .preferredFont(forTextStyle: .footnote)
        status.textColor = .secondaryLabel
        status.textAlignment = .center
        status.numberOfLines = 2
        status.text = "正在打开两个窗口…"
        status.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        status.setContentHuggingPriority(.init(1), for: .horizontal)
        split.setTitle("分成两个窗口", for: .normal)
        split.addTarget(self, action: #selector(separate), for: .touchUpInside)
        split.isHidden = !UIApplication.shared.supportsMultipleScenes
        split.isEnabled = false
        let bar = UIStackView(arrangedSubviews: [close, status, split])
        bar.spacing = 10
        bar.translatesAutoresizingMaskIntoConstraints = false
        stack.distribution = .fillEqually
        stack.spacing = 8
        stack.translatesAutoresizingMaskIntoConstraints = false
        view.addSubview(bar)
        view.addSubview(stack)
        let guide = view.safeAreaLayoutGuide
        NSLayoutConstraint.activate([
            bar.topAnchor.constraint(equalTo: guide.topAnchor),
            bar.heightAnchor.constraint(equalToConstant: 48),
            bar.leadingAnchor.constraint(equalTo: guide.leadingAnchor, constant: 16),
            bar.trailingAnchor.constraint(equalTo: guide.trailingAnchor, constant: -16),
            stack.topAnchor.constraint(equalTo: bar.bottomAnchor),
            stack.leadingAnchor.constraint(equalTo: guide.leadingAnchor, constant: 8),
            stack.trailingAnchor.constraint(equalTo: guide.trailingAnchor, constant: -8),
            stack.bottomAnchor.constraint(equalTo: guide.bottomAnchor, constant: -4),
        ])
        for pane in panes { embed(pane) }
    }

    override func viewWillLayoutSubviews() {
        super.viewWillLayoutSubviews()
        stack.axis = view.bounds.width >= view.bounds.height ? .horizontal : .vertical
    }

    private func embed(_ pane: RemotePane) {
        addChild(pane)
        stack.addArrangedSubview(pane.view)
        pane.didMove(toParent: self)
    }

    func open(from owner: UIViewController, completion: @escaping (String?) -> Void) {
        self.completion = completion
        armTimeout(after: 10_000_000_000)
        owner.present(self, animated: false) { [weak self] in
            guard let self, self.phase == .opening else { return }
            self.view.layoutIfNeeded()
            let targets = self.panes.map { $0.spec }
            guard self.client.sendControl(["type": "open_window_pair", "request_id": self.focus.requestID, "windows": targets]) else {
                self.finish(error: "控制连接不可用")
                return
            }
            self.armTimeout()
        }
    }

    private func armTimeout(after: UInt64 = 25_000_000_000) {
        timeout?.cancel()
        timeout = Task { [weak self] in
            do { try await Task.sleep(nanoseconds: after) } catch { return }
            guard let self else { return }
            self.abort("并排打开没有回应，已经断开。确认那台 Mac 上的 OpenUU 是新版，再重新连接。")
        }
    }

    private func abort(_ reason: String) {
        finish(error: reason)
        client.disconnect()
        client.delegate?.webRtcClient(client, didUpdateStatus: ["phase": "failed", "reason": reason])
    }

    func receive(_ json: [String: Any]) {
        guard phase != .finished else { return }
        let type = json["type"] as? String
        if type == "session_locked" {
            if let lock = IOSSessionLock.of(json) {
                locked = lock.viewOnly
                clearFocus()
                status.text = lock.viewOnly
                    ? "对方锁屏了，现在只能看"
                    : lock.lockScreen ? "那台 Mac 已锁屏，输入它的登录密码即可解锁" : "已解锁，轻点要操作的窗口"
            }
            return
        }
        guard (json["request_id"] as? NSNumber)?.uint64Value == focus.requestID else { return }
        if type == "pair_capture_stopped" {
            closePair()
            return
        }
        if type == "pair_input_rejected" {
            if (json["window_id"] as? NSNumber)?.uint32Value == focus.focused {
                clearFocus()
                status.text = "刚才的输入没有送到，请再点一次窗口"
            }
            return
        }
        guard type == "window_pair_result" else { return }
        if phase == .closing {
            guard json["opened"] as? Bool == false else { return }
            if let error = json["error"] as? String { abort(error) } else { finish(error: nil) }
            return
        }
        guard phase == .opening else { return }
        guard json["opened"] as? Bool == true, json["error"] as? String == nil else {
            finish(error: json["error"] as? String ?? "没能并排打开，请再试一次")
            return
        }
        timeout?.cancel()
        phase = .ready
        previousVideo = OpenuuVideoRegistry.shared.replaceView(for: client.activeStreamId, with: panes[0].video)
        _ = OpenuuVideoRegistry.shared.replaceView(for: client.secondaryStreamId, with: panes[1].video)
        if cancelOpening {
            closePair()
            return
        }
        split.isEnabled = true
        status.text = "轻点要操作的窗口，就能打字"
        completion?(nil)
        completion = nil
    }

    fileprivate func tap(_ pane: RemotePane, point: CGPoint, right: Bool) {
        guard phase == .ready, !locked else { return }
        if focus.focused != pane.id {
            clearFocus()
            focus.focus(pane.id)
            pane.highlight(true)
        } else if pane.keyboard.markedTextRange != nil || right {
            pane.keyboard.cancelInput()
        }
        status.text = "正在操作：\(pane.name)"
        send(pane, ["type": "tap", "x": Double(point.x), "y": Double(point.y), "button": right ? "right" : "left"])
        if !right && focus.focused == pane.id { pane.keyboard.beginInput() }
    }

    fileprivate func send(_ pane: RemotePane, _ action: [String: Any]) {
        guard phase == .ready, !locked else { return }
        guard let payload = focus.input(for: pane.id, action: action) else {
            // Only a scroll can start on a window nobody tapped, and the Mac only scrolls the one in front.
            status.text = "先轻点这个窗口，再滚动"
            return
        }
        if !client.sendControl(payload) {
            clearFocus()
            status.text = "刚才的输入没有送到，连接可能断了"
        }
    }

    func clearFocus(in scene: UIScene? = nil) {
        if let scene, let active = panes.first(where: { $0.id == focus.focused }),
           active.viewIfLoaded?.window?.windowScene !== scene { return }
        focus.focus(nil)
        for pane in panes {
            pane.keyboard.cancelInput()
            pane.highlight(false)
        }
    }

    @objc private func closePair() {
        if phase == .closing { return }
        guard phase == .ready else {
            // The host may already be moving the windows. Wait for its receipt
            // and close the same request instead of dropping the desktop peer.
            if phase == .opening {
                cancelOpening = true
                status.text = "正在取消…"
            }
            return
        }
        phase = .closing
        split.isEnabled = false
        clearFocus()
        status.text = "正在恢复 Mac 窗口…"
        hideSecondary()
        restoreRenderer()
        guard client.sendControl(["type": "close_window_pair", "request_id": focus.requestID]) else {
            abort("恢复失败，请重新连接")
            return
        }
        armTimeout()
    }

    private func restoreRenderer() {
        _ = OpenuuVideoRegistry.shared.replaceView(for: client.activeStreamId, with: previousVideo)
        _ = OpenuuVideoRegistry.shared.replaceView(for: client.secondaryStreamId, with: nil)
        previousVideo = nil
    }

    func finish(error: String?) {
        guard phase != .finished else { return }
        timeout?.cancel()
        clearFocus()
        if phase == .ready { restoreRenderer() }
        phase = .finished
        hideSecondary()
        completion?(error)
        completion = nil
        dismiss(animated: false)
        onFinish?()
    }

    @objc private func separate() {
        guard phase == .ready else { return }
        if secondaryScene != nil { hideSecondary(); return }
        let activity = NSUserActivity(activityType: Self.activityType)
        activity.userInfo = ["pair": token]
        let options = UIScene.ActivationRequestOptions()
        options.requestingScene = view.window?.windowScene
        UIApplication.shared.requestSceneSessionActivation(nil, userActivity: activity, options: options) { [weak self] _ in
            self?.status.text = "没能分成两个窗口，可以继续并排使用"
        }
    }

    func moveSecond(to scene: UIWindowScene, activity: NSUserActivity) -> UIViewController? {
        guard activity.userInfo?["pair"] as? String == token, phase == .ready, secondaryScene == nil else { return nil }
        clearFocus()
        let second = panes[1]
        second.willMove(toParent: nil)
        stack.removeArrangedSubview(second.view)
        second.view.removeFromSuperview()
        second.removeFromParent()
        secondaryScene = scene
        scene.title = second.name
        split.setTitle("合到一起", for: .normal)
        return second
    }

    func rejoin(_ scene: UIWindowScene) {
        guard secondaryScene === scene else { return }
        secondaryScene = nil
        if focus.focused == panes[1].id { clearFocus() }
        if phase == .ready { embed(panes[1]) }
        split.isEnabled = phase == .ready
        split.setTitle("分成两个窗口", for: .normal)
    }

    private func hideSecondary() {
        guard let scene = secondaryScene else { return }
        split.isEnabled = false
        // Keep the live pane in its scene until UIKit actually disconnects it.
        // If closing the session, never leave a frozen remote image on screen.
        if phase != .ready {
            for window in scene.windows where window.rootViewController === panes[1] {
                let closed = UIViewController()
                let label = UILabel()
                label.textAlignment = .center
                label.backgroundColor = .systemBackground
                label.text = "远程窗口已关闭"
                closed.view = label
                window.rootViewController = closed
            }
            secondaryScene = nil
        }
        UIApplication.shared.requestSceneSessionDestruction(scene.session, options: nil) { [weak self] _ in
            self?.split.isEnabled = true
            self?.status.text = "在 iPad 上关掉第二个窗口，就会合到一起"
        }
    }
}

@MainActor
private final class RemotePane: UIViewController {
    let id: UInt32
    let pid: Int32
    let name: String
    let video = OpenuuVideoView(frame: .zero)
    let keyboard = RemoteKeyboardField(frame: .zero)
    weak var pair: WindowPairController?
    private let label = UILabel()
    /// The part of the picture that has to stay above the keyboard, from its top.
    private lazy var seen = view.keyboardLayoutGuide.topAnchor.constraint(greaterThanOrEqualTo: video.topAnchor)

    init?(target: [String: Any]) {
        guard let id = target["window_id"] as? UInt32, id != 0,
              let pid = target["pid"] as? Int32, pid > 0, let name = target["app_name"] as? String else { return nil }
        self.id = id
        self.pid = pid
        self.name = name
        video.showsPictures = false
        super.init(nibName: nil, bundle: nil)
        title = target["title"] as? String
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    var spec: [String: Any] {
        ["pid": pid, "window_id": id, "width": min(4096, max(320, Int(video.bounds.width))),
         "height": min(4096, max(240, Int(video.bounds.height)))]
    }

    override func viewDidLoad() {
        super.viewDidLoad()
        view.backgroundColor = .secondarySystemGroupedBackground
        view.layer.cornerRadius = 12
        view.clipsToBounds = true
        label.text = name
        if let title, !title.isEmpty { label.text = "\(name) · \(title)" }
        label.font = .preferredFont(forTextStyle: .subheadline)
        label.lineBreakMode = .byTruncatingTail
        label.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        let keyboardButton = UIButton(type: .system)
        keyboardButton.setImage(UIImage(systemName: "keyboard"), for: .normal)
        keyboardButton.accessibilityLabel = "切换系统键盘"
        keyboardButton.addTarget(self, action: #selector(toggleKeyboard), for: .touchUpInside)
        keyboard.onText = { [weak self] text in
            guard let self else { return }
            self.pair?.send(self, ["type": "text", "text": text])
        }
        keyboard.onKey = { [weak self] code, flags in
            guard let self else { return }
            self.pair?.send(self, ["type": "key", "key_code": code, "modifiers": flags])
        }
        keyboard.isUserInteractionEnabled = false
        let bar = UIStackView(arrangedSubviews: [label, keyboardButton])
        bar.spacing = 6
        // The picture keeps its size. It moves up behind this when the keyboard would cover what is typed.
        let stage = UIView()
        stage.clipsToBounds = true
        for part in [bar, stage, video] { part.translatesAutoresizingMaskIntoConstraints = false }
        view.addSubview(bar)
        view.addSubview(stage)
        stage.addSubview(video)
        view.addSubview(keyboard)
        let safe = view.safeAreaLayoutGuide
        keyboard.compose(on: video, in: safe, above: view.keyboardLayoutGuide)
        // It moves no further than the keyboard reaches, and not at all when the keyboard is somewhere below this window.
        let filled = video.bottomAnchor.constraint(greaterThanOrEqualTo: view.keyboardLayoutGuide.topAnchor)
        let still = video.topAnchor.constraint(equalTo: stage.topAnchor)
        filled.priority = .init(999)
        seen.priority = .init(998)
        still.priority = .defaultHigh
        NSLayoutConstraint.activate([
            bar.leadingAnchor.constraint(equalTo: safe.leadingAnchor, constant: 10),
            bar.trailingAnchor.constraint(equalTo: safe.trailingAnchor, constant: -6),
            bar.topAnchor.constraint(equalTo: safe.topAnchor),
            bar.heightAnchor.constraint(equalToConstant: 44),
            keyboardButton.widthAnchor.constraint(equalToConstant: 44),
            stage.topAnchor.constraint(equalTo: bar.bottomAnchor),
            stage.leadingAnchor.constraint(equalTo: safe.leadingAnchor),
            stage.trailingAnchor.constraint(equalTo: safe.trailingAnchor),
            stage.bottomAnchor.constraint(equalTo: safe.bottomAnchor),
            video.leadingAnchor.constraint(equalTo: stage.leadingAnchor),
            video.trailingAnchor.constraint(equalTo: stage.trailingAnchor),
            video.heightAnchor.constraint(equalTo: stage.heightAnchor),
            video.topAnchor.constraint(lessThanOrEqualTo: stage.topAnchor),
            filled, seen, still,
        ])
        video.addGestureRecognizer(UITapGestureRecognizer(target: self, action: #selector(tap(_:))))
        let otherButton = UITapGestureRecognizer(target: self, action: #selector(tap(_:)))
        otherButton.buttonMaskRequired = .secondary
        // A finger has no buttons, and would count as any of them.
        otherButton.allowedTouchTypes = [UITouch.TouchType.indirectPointer.rawValue as NSNumber]
        video.addGestureRecognizer(otherButton)
        video.addGestureRecognizer(UILongPressGestureRecognizer(target: self, action: #selector(contextTap(_:))))
        let scroll = UIPanGestureRecognizer(target: self, action: #selector(scroll(_:)))
        // One finger scrolls, as it does on a single window.
        scroll.allowedScrollTypesMask = .all
        video.addGestureRecognizer(scroll)
    }

    func highlight(_ active: Bool) {
        view.layer.borderWidth = active ? 2 : 0
        view.layer.borderColor = UIColor.systemBlue.cgColor
        label.textColor = active ? .systemBlue : .label
        keyboard.isUserInteractionEnabled = active
    }

    @objc private func toggleKeyboard() {
        guard keyboard.isUserInteractionEnabled else { return }
        if keyboard.isFirstResponder { keyboard.cancelInput() } else { keyboard.beginInput() }
    }

    @objc private func tap(_ gesture: UITapGestureRecognizer) { point(gesture, right: gesture.buttonMaskRequired == .secondary) }
    @objc private func contextTap(_ gesture: UILongPressGestureRecognizer) {
        if gesture.state == .began { point(gesture, right: true) }
    }

    private func point(_ gesture: UIGestureRecognizer, right: Bool) {
        let at = gesture.location(in: video)
        guard let pt = PairFocus.normalized(at, view: video.bounds.size, video: video.videoSize) else { return }
        if !right {
            keyboard.move(to: at)
            // While the keyboard is open the picture does not come back down under the finger.
            seen.constant = max(at.y + 56, keyboard.isFirstResponder ? seen.constant : 0)
        }
        pair?.tap(self, point: pt, right: right)
    }

    @objc private func scroll(_ gesture: UIPanGestureRecognizer) {
        guard gesture.state == .changed else { return }
        let delta = gesture.translation(in: video)
        gesture.setTranslation(.zero, in: video)
        pair?.send(self, ["type": "scroll", "dx": Double(delta.x), "dy": Double(delta.y)])
    }
}
