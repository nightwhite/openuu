import GameController
import UIKit
#if canImport(OpenuuIOSCore)
import OpenuuIOSCore
#endif

private func hardwareModifierBits(_ flags: UIKeyModifierFlags) -> Int {
    var bits = 0
    if flags.contains(.shift) { bits |= MacHardwareKeys.shift }
    if flags.contains(.control) { bits |= MacHardwareKeys.control }
    if flags.contains(.alternate) { bits |= MacHardwareKeys.option }
    if flags.contains(.command) { bits |= MacHardwareKeys.command }
    return bits
}

/// UIKit, not the remote Mac, owns selection and marked text. Only committed
/// text crosses the connection. A field belongs to exactly one video surface,
/// and shows on it only while an input method composes.
@MainActor
final class RemoteKeyboardField: UITextField, UITextFieldDelegate {
    var onText: ((String) -> Void)?
    var onKey: ((UInt16, UInt64) -> Void)?
    var onEnd: (() -> Void)?
    private var accepting = false
    private var repeating: Task<Void, Error>?
    private var repeatLedger = HardwareRepeatLedger()
    private var place: (x: NSLayoutConstraint, y: NSLayoutConstraint)?
    /// What a Mac needs and the keyboard on screen does not have. A real keyboard does.
    private lazy var keys: UIView = makeKeys()

    override init(frame: CGRect) {
        super.init(frame: frame)
        delegate = self
        autocapitalizationType = .none
        autocorrectionType = .no
        smartQuotesType = .no
        smartDashesType = .no
        spellCheckingType = .no
        returnKeyType = .default
        accessibilityLabel = "远程输入，使用系统键盘"
        backgroundColor = .secondarySystemBackground
        borderStyle = .roundedRect
        setContentHuggingPriority(.required, for: .horizontal)
        setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        showComposition()
        // Undo and paste for this field, which has nothing to undo.
        inputAssistantItem.leadingBarButtonGroups = []
        inputAssistantItem.trailingBarButtonGroups = []
        addTarget(self, action: #selector(commitIfReady), for: .editingChanged)
        for name in [Notification.Name.GCKeyboardDidConnect, .GCKeyboardDidDisconnect] {
            NotificationCenter.default.addObserver(self, selector: #selector(keyboardsChanged), name: name, object: nil)
        }
        keyboardsChanged()
    }

    @objc private func keyboardsChanged() {
        inputAccessoryView = GCKeyboard.coalesced == nil ? keys : nil
        if isFirstResponder { reloadInputViews() }
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

    /// Composes on `picture`, just below where text goes, as far as `room` and the keyboard leave space.
    func compose(on picture: UIView, in room: UILayoutGuide, above keyboard: UILayoutGuide) {
        translatesAutoresizingMaskIntoConstraints = false
        let x = leadingAnchor.constraint(equalTo: picture.leadingAnchor)
        let y = topAnchor.constraint(equalTo: picture.topAnchor)
        for wish in [x, y] { wish.priority = .defaultHigh }
        place = (x, y)
        NSLayoutConstraint.activate([
            x, y,
            leadingAnchor.constraint(greaterThanOrEqualTo: room.leadingAnchor, constant: 8),
            trailingAnchor.constraint(lessThanOrEqualTo: room.trailingAnchor, constant: -8),
            bottomAnchor.constraint(lessThanOrEqualTo: keyboard.topAnchor, constant: -4),
            heightAnchor.constraint(equalToConstant: 34),
        ])
    }

    /// Text goes to this point of the picture from now on.
    func move(to point: CGPoint) {
        place?.x.constant = point.x
        place?.y.constant = point.y + 12
    }

    func beginInput() {
        accepting = true
        if !becomeFirstResponder() {
            accepting = false
            onEnd?()
        }
    }

    func textFieldDidBeginEditing(_ textField: UITextField) {
        accepting = true
    }

    func cancelInput() {
        // Resigning may cause UIKit to unmark automatically. Disarm first.
        accepting = false
        text = ""
        if isFirstResponder { _ = resignFirstResponder() }
    }

    /// What is half typed was meant for the window that is going away. Typing goes on in the next one.
    func startOver() {
        release()
        text = ""
        showComposition()
    }

    override func resignFirstResponder() -> Bool {
        accepting = false
        startOver()
        let resigned = super.resignFirstResponder()
        if resigned { onEnd?() }
        return resigned
    }

    /// Shortcuts are for the Mac. This field has nothing to cut, copy or undo.
    override func canPerformAction(_ action: Selector, withSender sender: Any?) -> Bool { false }

    private func showComposition() {
        alpha = markedTextRange == nil ? 0 : 1
        invalidateIntrinsicContentSize()
    }

    override func setMarkedText(_ markedText: String?, selectedRange: NSRange) {
        super.setMarkedText(markedText, selectedRange: selectedRange)
        showComposition()
    }

    override func unmarkText() {
        super.unmarkText()
        // Some IMEs only remove the mark, without an editingChanged event.
        DispatchQueue.main.async { [weak self] in self?.commitIfReady() }
    }

    @objc private func commitIfReady() {
        showComposition()
        guard accepting, isFirstResponder, let value = text else { return }
        let chunks = IOSTextCommitBuilder.chunks(value, marked: markedTextRange != nil)
        guard !chunks.isEmpty else { return }
        text = ""
        for chunk in chunks where accepting { onText?(chunk) }
    }

    override func deleteBackward() {
        if accepting, markedTextRange == nil, !hasText {
            onKey?(0x33, 0)
        } else {
            super.deleteBackward()
        }
    }

    func textFieldShouldReturn(_ textField: UITextField) -> Bool {
        guard accepting, markedTextRange == nil else { return false }
        if hasText { commitIfReady() } else { onKey?(0x24, 0) }
        return false
    }

    override func pressesBegan(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if accepting, markedTextRange == nil, presses.count == 1, let key = presses.first?.key {
            let flags = key.modifierFlags.intersection([.command, .control, .alternate, .shift])
            if let code = MacHardwareKeys.code(forUsage: key.keyCode.rawValue, modifiers: hardwareModifierBits(flags)) {
                return hold(code, flags, hid: key.keyCode.rawValue)
            }
        }
        super.pressesBegan(presses, with: event)
    }

    override func pressesEnded(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        if repeatLedger.ended(hids: presses.compactMap { $0.key?.keyCode.rawValue }) { release() }
        super.pressesEnded(presses, with: event)
    }

    override func pressesCancelled(_ presses: Set<UIPress>, with event: UIPressesEvent?) {
        release()
        super.pressesCancelled(presses, with: event)
    }

    /// Presses a key, and presses it again and again while it is held. A shortcut or Caps Lock only counts once.
    private func hold(_ code: UInt16, _ flags: UIKeyModifierFlags = [], hid: Int = -1) {
        release()
        onKey?(code, UInt64(flags.rawValue))
        guard MacHardwareKeys.shouldRepeat(code: code, modifiers: hardwareModifierBits(flags)) else { return }
        repeatLedger.began(hid: hid)
        repeating = Task { [weak self] in
            try await Task.sleep(nanoseconds: 400_000_000)
            // Let go just as the wait ends, it is not cancelled any more.
            while let self, self.accepting, !Task.isCancelled {
                self.onKey?(code, UInt64(flags.rawValue))
                try await Task.sleep(nanoseconds: 50_000_000)
            }
        }
    }

    private func release() {
        repeatLedger.stop()
        repeating?.cancel()
        repeating = nil
    }

    private func makeKeys() -> UIView {
        let row = UIStackView()
        row.spacing = 6
        for (title, name, code, flags) in [
            ("esc", "Esc 键", 0x35, []), ("tab", "Tab 键", 0x30, []),
            ("←", "向左", 0x7b, []), ("↓", "向下", 0x7d, []), ("↑", "向上", 0x7e, []), ("→", "向右", 0x7c, []),
            ("⌘C", "拷贝", 0x08, .command), ("⌘V", "粘贴", 0x09, .command), ("⌘X", "剪切", 0x07, .command),
            ("⌘Z", "撤销", 0x06, .command), ("⌘A", "全选", 0x00, .command), ("⌘S", "存储", 0x01, .command),
            ("⌘F", "查找", 0x03, .command), ("⌘W", "关闭窗口", 0x0d, .command),
        ] as [(String, String, UInt16, UIKeyModifierFlags)] {
            let key = makeKey(name)
            key.configuration?.title = title
            if flags.isEmpty {
                key.addAction(UIAction { [weak self] _ in self?.hold(code) }, for: .touchDown)
                key.addAction(UIAction { [weak self] _ in self?.release() }, for: [.touchUpInside, .touchUpOutside, .touchCancel])
            } else {
                key.addAction(UIAction { [weak self] _ in self?.onKey?(code, UInt64(flags.rawValue)) }, for: .touchUpInside)
            }
            row.addArrangedSubview(key)
        }
        let dismiss = makeKey("收起键盘")
        dismiss.configuration?.image = UIImage(systemName: "keyboard.chevron.compact.down")
        dismiss.addAction(UIAction { [weak self] _ in self?.cancelInput() }, for: .touchUpInside)

        let scroll = UIScrollView()
        scroll.showsHorizontalScrollIndicator = false
        let bar = UIInputView(frame: CGRect(x: 0, y: 0, width: 0, height: 56), inputViewStyle: .keyboard)
        for view in [scroll, dismiss, row] { view.translatesAutoresizingMaskIntoConstraints = false }
        scroll.addSubview(row)
        bar.addSubview(scroll)
        bar.addSubview(dismiss)
        let safe = bar.safeAreaLayoutGuide
        NSLayoutConstraint.activate([
            scroll.leadingAnchor.constraint(equalTo: safe.leadingAnchor, constant: 8),
            scroll.trailingAnchor.constraint(equalTo: dismiss.leadingAnchor, constant: -8),
            scroll.topAnchor.constraint(equalTo: bar.topAnchor, constant: 6),
            scroll.heightAnchor.constraint(equalToConstant: 44),
            row.leadingAnchor.constraint(equalTo: scroll.contentLayoutGuide.leadingAnchor),
            row.trailingAnchor.constraint(equalTo: scroll.contentLayoutGuide.trailingAnchor),
            row.topAnchor.constraint(equalTo: scroll.contentLayoutGuide.topAnchor),
            row.bottomAnchor.constraint(equalTo: scroll.contentLayoutGuide.bottomAnchor),
            row.heightAnchor.constraint(equalTo: scroll.frameLayoutGuide.heightAnchor),
            dismiss.trailingAnchor.constraint(equalTo: safe.trailingAnchor, constant: -8),
            dismiss.topAnchor.constraint(equalTo: scroll.topAnchor),
            dismiss.bottomAnchor.constraint(equalTo: scroll.bottomAnchor),
        ])
        return bar
    }

    private func makeKey(_ name: String) -> UIButton {
        // The picture can be right behind these, and it can have any color.
        var look = UIButton.Configuration.filled()
        look.baseBackgroundColor = .secondarySystemBackground
        look.baseForegroundColor = .label
        look.contentInsets = NSDirectionalEdgeInsets(top: 0, leading: 8, bottom: 0, trailing: 8)
        let key = UIButton(configuration: look)
        key.accessibilityLabel = name
        key.widthAnchor.constraint(greaterThanOrEqualToConstant: 44).isActive = true
        return key
    }
}
