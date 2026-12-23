import UIKit
#if canImport(OpenuuIOSCore)
import OpenuuIOSCore
#endif

/// UIKit, not the remote Mac, owns selection and marked text. Only committed
/// text crosses the connection. A field belongs to exactly one video surface.
@MainActor
final class RemoteKeyboardField: UITextField, UITextFieldDelegate {
    var onText: ((String) -> Void)?
    var onKey: ((UInt16, UInt64) -> Void)?
    var onEnd: (() -> Void)?
    private var accepting = false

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
        if UIDevice.current.userInterfaceIdiom == .phone {
            // The software keyboard covers the phone's bottom controls, including its toggle.
            let dismiss = UIButton(type: .system)
            dismiss.setImage(UIImage(systemName: "keyboard.chevron.compact.down"), for: .normal)
            dismiss.accessibilityLabel = "收起键盘"
            dismiss.frame.size = CGSize(width: 44, height: 34)
            dismiss.addAction(UIAction { [weak self] _ in self?.cancelInput() }, for: .touchUpInside)
            rightView = dismiss
            rightViewMode = .whileEditing
        }
        addTarget(self, action: #selector(commitIfReady), for: .editingChanged)
    }

    @available(*, unavailable)
    required init?(coder: NSCoder) { fatalError() }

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

    override func resignFirstResponder() -> Bool {
        accepting = false
        text = ""
        let resigned = super.resignFirstResponder()
        if resigned { onEnd?() }
        return resigned
    }

    override func unmarkText() {
        super.unmarkText()
        // Some IMEs only remove the mark, without an editingChanged event.
        DispatchQueue.main.async { [weak self] in self?.commitIfReady() }
    }

    @objc private func commitIfReady() {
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
        guard accepting, markedTextRange == nil, presses.count == 1, let key = presses.first?.key else {
            return super.pressesBegan(presses, with: event)
        }
        let code: UInt16?
        switch key.keyCode {
        case .keyboardEscape: code = 0x35
        case .keyboardTab: code = 0x30
        case .keyboardLeftArrow: code = 0x7b
        case .keyboardRightArrow: code = 0x7c
        case .keyboardDownArrow: code = 0x7d
        case .keyboardUpArrow: code = 0x7e
        case .keyboardA: code = 0x00
        case .keyboardC: code = 0x08
        case .keyboardV: code = 0x09
        case .keyboardX: code = 0x07
        case .keyboardZ: code = 0x06
        case .keyboardS: code = 0x01
        default: code = nil
        }
        let flags = key.modifierFlags.intersection([.command, .control, .alternate, .shift])
        if let code, code >= 0x30 || !flags.intersection([.command, .control]).isEmpty {
            onKey?(code, UInt64(flags.rawValue))
        } else {
            super.pressesBegan(presses, with: event)
        }
    }
}
