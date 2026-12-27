import AppKit

/// The text being composed, drawn over the video. It never takes a click meant for the picture.
final class CompositionLabel: NSTextField {
    override func hitTest(_ point: NSPoint) -> NSView? { nil }
}

// Text is composed by this Mac's input method. Nothing reaches the other Mac until it is committed.
extension NativeH264DisplayView: @preconcurrency NSTextInputClient {
    public func insertText(_ string: Any, replacementRange: NSRange) {
        guard !discardingMarkedText else { return }
        setComposition("")
        commit(Self.plainText(string))
    }

    public func setMarkedText(_ string: Any, selectedRange: NSRange, replacementRange: NSRange) {
        guard !discardingMarkedText else { return }
        markedSelection = selectedRange
        setComposition(Self.plainText(string))
    }

    public func unmarkText() {
        guard !discardingMarkedText else { return }
        let text = markedText
        setComposition("")
        commit(text)
    }

    public func hasMarkedText() -> Bool { !markedText.isEmpty }

    public func markedRange() -> NSRange {
        NSRange(location: hasMarkedText() ? 0 : NSNotFound, length: markedText.utf16.count)
    }

    public func selectedRange() -> NSRange { hasMarkedText() ? markedSelection : NSRange() }

    public func attributedSubstring(forProposedRange range: NSRange,
                                    actualRange: NSRangePointer?) -> NSAttributedString? { nil }

    public func validAttributesForMarkedText() -> [NSAttributedString.Key] { [] }

    public func characterIndex(for point: NSPoint) -> Int { NSNotFound }

    /// Where the candidate window goes, in screen coordinates.
    public func firstRect(forCharacterRange range: NSRange, actualRange: NSRangePointer?) -> NSRect {
        let rect = convert(compositionFrame, to: nil)
        return window?.convertToScreen(rect) ?? rect
    }

    /// Sends what is still being composed, so it arrives ahead of the click or shortcut that follows.
    func commitMarkedText() {
        let text = markedText
        guard !text.isEmpty else { return }
        discardMarkedText()
        onText?(text)
    }

    func discardMarkedText() {
        guard hasMarkedText() else { return }
        setComposition("")
        // An input method told to drop its composition may still insert it.
        discardingMarkedText = true
        inputContext?.discardMarkedText()
        discardingMarkedText = false
    }

    private func commit(_ text: String) {
        if insertedByKey != nil {
            insertedByKey?.append(text)
        } else if hasInputFocus, !text.isEmpty {
            // Dictation and the character viewer insert without a key.
            onText?(text)
        }
    }

    private func setComposition(_ text: String) {
        markedText = text
        composition.attributedStringValue = NSAttributedString(string: text, attributes: [
            .font: NSFont.systemFont(ofSize: 15), .foregroundColor: NSColor.labelColor,
            .underlineStyle: NSUnderlineStyle.single.rawValue,
        ])
        composition.isHidden = text.isEmpty
        composition.frame = compositionFrame
    }

    private static func plainText(_ string: Any) -> String {
        (string as? NSAttributedString)?.string ?? string as? String ?? ""
    }
}
