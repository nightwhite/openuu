import AppKit
@testable import OpenuuPasteboard
import Testing

/// Not allowed to paste is not the same as nothing there, and macOS says neither.
@Test func nothingAfterAWhileIsTheAnswerNoWhereThePersonIsAsked() throws {
    let slowly: () -> Data? = {
        Thread.sleep(forTimeInterval: ClipPasteboard.answeredAfter + 0.05)
        return nil
    }
    #expect(throws: ClipPasteboardError.refused) { try ClipPasteboard.ask(true, slowly) }
    #expect(try ClipPasteboard.ask(false, slowly) == nil)
    #expect(try ClipPasteboard.ask(true) { nil as Data? } == nil)
    #expect(try ClipPasteboard.ask(true) { Data([1]) } == Data([1]))
}

/// Each test has a pasteboard of its own: the one the person uses is never read or written.
@MainActor
final class ClipPasteboardTests {
    private let board = NSPasteboard.withUniqueName()
    private let directory = FileManager.default.temporaryDirectory
        .appendingPathComponent("openuu-clip-\(UUID().uuidString)")

    init() throws {
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    private func finish() {
        board.releaseGlobally()
        try? FileManager.default.removeItem(at: directory)
    }

    private func copy() throws -> Clip? {
        guard let snapshot = try ClipPasteboard.snapshot(of: board) else { return nil }
        return try ClipPasteboard.store(snapshot, into: directory.appendingPathComponent(UUID().uuidString))
    }

    private func paste(_ clip: Clip) throws {
        board.clearContents()
        let count = board.changeCount
        let written = try ClipPasteboard.put(clip, loaded: ClipPasteboard.load(clip), on: board, expecting: count)
        #expect(written != nil)
    }

    @Test func textAndItsFormattingTravelTogether() throws {
        defer { finish() }
        board.clearContents()
        board.setString("标题", forType: .string)
        board.setString("<b>标题</b>", forType: .html)
        let clip = try #require(try copy())
        #expect(clip.reps.map(\.uti) == ["public.html", "public.utf8-plain-text"])
        #expect(!clip.concealed)

        board.clearContents()
        let count = board.changeCount
        try paste(clip)
        #expect(board.string(forType: .string) == "标题")
        #expect(board.string(forType: .html) == "<b>标题</b>")
        #expect(board.changeCount > count)
    }

    /// An app may name what it copies a moment before it writes it down.
    @Test func whatIsNamedAndNotWrittenYetIsNoRefusal() throws {
        defer { finish() }
        board.declareTypes([.string], owner: nil)
        #expect(try ClipPasteboard.snapshot(of: board, asking: true) == nil)
    }

    @Test func nothingIsLeftForACallerThatStoppedWaiting() throws {
        defer { finish() }
        board.clearContents()
        board.setString("late", forType: .string)
        let late = directory.appendingPathComponent("late")
        #expect(throws: (any Error).self) { try ClipPasteboard.read(of: board, into: late, by: Date() - 1) }
        #expect(!FileManager.default.fileExists(atPath: late.path))
        let inTime = directory.appendingPathComponent("in-time")
        #expect(try ClipPasteboard.read(of: board, into: inTime, by: Date() + 30) != nil)
        #expect(FileManager.default.fileExists(atPath: inTime.path))
    }

    @Test func nothingIsClearedForFilesThatAreGone() {
        defer { finish() }
        board.clearContents()
        board.setString("here", forType: .string)
        let gone = Clip(files: [directory.appendingPathComponent("gone").path])
        let count = board.changeCount
        #expect(throws: (any Error).self) {
            try ClipPasteboard.put(gone, loaded: [], on: board, expecting: count)
        }
        #expect(board.string(forType: .string) == "here")
    }

    @Test func aPictureThatIsOnlyATiffTravelsAsPng() throws {
        defer { finish() }
        let image = try #require(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: 4, pixelsHigh: 4, bitsPerSample: 8, samplesPerPixel: 4,
            hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0))
        board.clearContents()
        board.setData(try #require(image.tiffRepresentation), forType: .tiff)
        let clip = try #require(try copy())
        #expect(clip.reps.map(\.uti) == ["public.png"])
        let png = try Data(contentsOf: URL(fileURLWithPath: clip.reps[0].path))
        #expect(NSBitmapImageRep(data: png)?.pixelsWide == 4)
    }

    @Test func copiedFilesGoByTheirPathsAlone() throws {
        defer { finish() }
        let files = try ["a.txt", "子目录"].map { name -> URL in
            let url = directory.appendingPathComponent(name)
            if name == "a.txt" {
                try Data("a".utf8).write(to: url)
            } else {
                try FileManager.default.createDirectory(at: url, withIntermediateDirectories: true)
            }
            return url
        }
        board.clearContents()
        #expect(board.writeObjects(files.map { $0 as NSURL }))
        let clip = try #require(try copy())
        #expect(clip.reps == [])
        #expect(clip.files.map { ($0 as NSString).lastPathComponent } == ["a.txt", "子目录"])

        board.clearContents()
        try paste(clip)
        let pasted = board.readObjects(forClasses: [NSURL.self]) as? [URL]
        #expect(pasted?.map(\.lastPathComponent) == ["a.txt", "子目录"])
    }

    @Test func aPasswordStaysMarkedAndAPassingCopyIsLeftAlone() throws {
        defer { finish() }
        let concealed = NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType")
        board.clearContents()
        board.declareTypes([.string, concealed], owner: nil)
        board.setString("secret", forType: .string)
        board.setData(Data(), forType: concealed)
        let clip = try #require(try copy())
        #expect(clip.concealed)
        board.clearContents()
        try paste(clip)
        #expect(board.types?.first { $0 == concealed } != nil)

        let transient = NSPasteboard.PasteboardType("org.nspasteboard.TransientType")
        board.declareTypes([.string, transient], owner: nil)
        board.setString("for a moment", forType: .string)
        board.setData(Data(), forType: transient)
        #expect(try copy() == nil)
        board.clearContents()
        #expect(try copy() == nil)
    }

    @Test func aFileThatIsASecretStaysMarked() throws {
        defer { finish() }
        let concealed = NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType")
        let file = directory.appendingPathComponent("recovery.key")
        try Data("k".utf8).write(to: file)
        board.clearContents()
        #expect(board.writeObjects([file as NSURL]))
        board.addTypes([concealed], owner: nil)
        board.setData(Data(), forType: concealed)
        let clip = try #require(try copy())
        #expect(clip.concealed)
        board.clearContents()
        try paste(clip)
        #expect(board.types?.first { $0 == concealed } != nil)
        let pasted = board.readObjects(forClasses: [NSURL.self]) as? [URL]
        #expect(pasted?.map(\.lastPathComponent) == ["recovery.key"])
    }

    @Test func aPasswordMarkedAsPassingStillTravels() throws {
        defer { finish() }
        let marks = ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType"]
            .map(NSPasteboard.PasteboardType.init(rawValue:))
        board.clearContents()
        board.declareTypes([.string] + marks, owner: nil)
        board.setString("secret", forType: .string)
        for mark in marks {
            board.setData(Data(), forType: mark)
        }
        #expect(try copy()?.concealed == true)
    }

    @Test func nothingIsPutOverWhatWasCopiedSince() throws {
        defer { finish() }
        board.clearContents()
        board.setString("old", forType: .string)
        let clip = try #require(try copy())
        let seen = board.changeCount
        board.clearContents()
        board.setString("copied since", forType: .string)
        #expect(try ClipPasteboard.put(clip, loaded: ClipPasteboard.load(clip), on: board, expecting: seen) == nil)
        #expect(board.string(forType: .string) == "copied since")
    }

    @Test func whatCameFromAnotherComputerIsNotPassedOn() throws {
        defer { finish() }
        let file = directory.appendingPathComponent("a.txt")
        try Data("a".utf8).write(to: file)
        for copyOne in [{ self.board.setString("from there", forType: .string) },
                        { self.board.writeObjects([file as NSURL]) }] {
            board.clearContents()
            #expect(copyOne())
            let there = try #require(try copy())
            board.clearContents()
            try paste(there)
            #expect(try copy() == nil)
            // Copying it again here makes it this computer's.
            board.clearContents()
            #expect(copyOne())
            #expect(try copy() != nil)
        }
    }

    @Test func aTextOnAPasteboardOfItsOwnIsStillReadWhenThePersonIsAsked() throws {
        defer { finish() }
        board.clearContents()
        #expect(board.setString("hello", forType: .string))
        let snapshot = try ClipPasteboard.snapshot(of: board, asking: true)
        #expect(snapshot?.forms.map { $0.uti } == [NSPasteboard.PasteboardType.string.rawValue])
    }

    @Test func aFileOnAPasteboardOfItsOwnIsStillReadWhenThePersonIsAsked() throws {
        defer { finish() }
        board.clearContents()
        let file = directory.appendingPathComponent("copied.txt").path
        #expect(board.writeObjects([URL(fileURLWithPath: file) as NSURL]))
        let snapshot = try ClipPasteboard.snapshot(of: board, asking: true)
        #expect(snapshot?.files == [file])
    }

    @Test func onlyTheFormsThatAreCarriedAreEverPutOn() throws {
        defer { finish() }
        let file = directory.appendingPathComponent("0")
        try Data("file:///etc/hosts".utf8).write(to: file)
        let clip = Clip(reps: [.init(uti: "public.file-url", path: file.path)])
        #expect(throws: (any Error).self) { try paste(clip) }
    }
}
