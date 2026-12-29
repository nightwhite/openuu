import AppKit
import OpenuuPasteboard
import XCTest

/// Each test has a pasteboard of its own: the one the person uses is never read or written.
@MainActor
final class ClipPasteboardTests: XCTestCase {
    private var board: NSPasteboard!
    private var directory: URL!

    override func setUp() async throws {
        board = NSPasteboard.withUniqueName()
        directory = FileManager.default.temporaryDirectory
            .appendingPathComponent("openuu-clip-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
    }

    override func tearDown() async throws {
        board.releaseGlobally()
        try? FileManager.default.removeItem(at: directory)
    }

    private func copy() throws -> Clip? {
        guard let snapshot = ClipPasteboard.snapshot(of: board) else { return nil }
        return try ClipPasteboard.store(snapshot, into: directory.appendingPathComponent(UUID().uuidString))
    }

    private func paste(_ clip: Clip) throws {
        board.clearContents()
        let count = board.changeCount
        let written = try ClipPasteboard.put(clip, loaded: ClipPasteboard.load(clip), on: board, expecting: count)
        XCTAssertNotNil(written)
    }

    func testTextAndItsFormattingTravelTogether() throws {
        board.clearContents()
        board.setString("标题", forType: .string)
        board.setString("<b>标题</b>", forType: .html)
        let clip = try XCTUnwrap(copy())
        XCTAssertEqual(clip.reps.map(\.uti), ["public.html", "public.utf8-plain-text"])
        XCTAssertFalse(clip.concealed)

        board.clearContents()
        let count = board.changeCount
        try paste(clip)
        XCTAssertEqual(board.string(forType: .string), "标题")
        XCTAssertEqual(board.string(forType: .html), "<b>标题</b>")
        XCTAssertGreaterThan(board.changeCount, count)
    }

    func testNothingIsLeftForACallerThatStoppedWaiting() throws {
        board.clearContents()
        board.setString("late", forType: .string)
        let late = directory.appendingPathComponent("late")
        XCTAssertThrowsError(try ClipPasteboard.read(of: board, into: late, by: Date() - 1))
        XCTAssertFalse(FileManager.default.fileExists(atPath: late.path))
        let inTime = directory.appendingPathComponent("in-time")
        XCTAssertNotNil(try ClipPasteboard.read(of: board, into: inTime, by: Date() + 30))
        XCTAssertTrue(FileManager.default.fileExists(atPath: inTime.path))
    }

    func testNothingIsClearedForFilesThatAreGone() throws {
        board.clearContents()
        board.setString("here", forType: .string)
        let gone = Clip(files: [directory.appendingPathComponent("gone").path])
        let count = board.changeCount
        XCTAssertThrowsError(try ClipPasteboard.put(gone, loaded: [], on: board, expecting: count))
        XCTAssertEqual(board.string(forType: .string), "here")
    }

    func testAPictureThatIsOnlyATiffTravelsAsPng() throws {
        let image = try XCTUnwrap(NSBitmapImageRep(
            bitmapDataPlanes: nil, pixelsWide: 4, pixelsHigh: 4, bitsPerSample: 8, samplesPerPixel: 4,
            hasAlpha: true, isPlanar: false, colorSpaceName: .deviceRGB, bytesPerRow: 0, bitsPerPixel: 0))
        board.clearContents()
        board.setData(try XCTUnwrap(image.tiffRepresentation), forType: .tiff)
        let clip = try XCTUnwrap(copy())
        XCTAssertEqual(clip.reps.map(\.uti), ["public.png"])
        let png = try Data(contentsOf: URL(fileURLWithPath: clip.reps[0].path))
        XCTAssertEqual(NSBitmapImageRep(data: png)?.pixelsWide, 4)
    }

    func testCopiedFilesGoByTheirPathsAlone() throws {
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
        XCTAssertTrue(board.writeObjects(files.map { $0 as NSURL }))
        let clip = try XCTUnwrap(copy())
        XCTAssertEqual(clip.reps, [])
        XCTAssertEqual(clip.files.map { ($0 as NSString).lastPathComponent }, ["a.txt", "子目录"])

        board.clearContents()
        try paste(clip)
        let pasted = board.readObjects(forClasses: [NSURL.self]) as? [URL]
        XCTAssertEqual(pasted?.map(\.lastPathComponent), ["a.txt", "子目录"])
    }

    func testAPasswordStaysMarkedAndAPassingCopyIsLeftAlone() throws {
        let concealed = NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType")
        board.clearContents()
        board.declareTypes([.string, concealed], owner: nil)
        board.setString("secret", forType: .string)
        board.setData(Data(), forType: concealed)
        let clip = try XCTUnwrap(copy())
        XCTAssertTrue(clip.concealed)
        board.clearContents()
        try paste(clip)
        XCTAssertNotNil(board.types?.first { $0 == concealed })

        let transient = NSPasteboard.PasteboardType("org.nspasteboard.TransientType")
        board.declareTypes([.string, transient], owner: nil)
        board.setString("for a moment", forType: .string)
        board.setData(Data(), forType: transient)
        XCTAssertNil(try copy())
        board.clearContents()
        XCTAssertNil(try copy())
    }

    func testAFileThatIsASecretStaysMarked() throws {
        let concealed = NSPasteboard.PasteboardType("org.nspasteboard.ConcealedType")
        let file = directory.appendingPathComponent("recovery.key")
        try Data("k".utf8).write(to: file)
        board.clearContents()
        XCTAssertTrue(board.writeObjects([file as NSURL]))
        board.addTypes([concealed], owner: nil)
        board.setData(Data(), forType: concealed)
        let clip = try XCTUnwrap(copy())
        XCTAssertTrue(clip.concealed)
        board.clearContents()
        try paste(clip)
        XCTAssertNotNil(board.types?.first { $0 == concealed })
        let pasted = board.readObjects(forClasses: [NSURL.self]) as? [URL]
        XCTAssertEqual(pasted?.map(\.lastPathComponent), ["recovery.key"])
    }

    func testAPasswordMarkedAsPassingStillTravels() throws {
        let marks = ["org.nspasteboard.ConcealedType", "org.nspasteboard.TransientType"]
            .map(NSPasteboard.PasteboardType.init(rawValue:))
        board.clearContents()
        board.declareTypes([.string] + marks, owner: nil)
        board.setString("secret", forType: .string)
        for mark in marks {
            board.setData(Data(), forType: mark)
        }
        XCTAssertEqual(try copy()?.concealed, true)
    }

    func testNothingIsPutOverWhatWasCopiedSince() throws {
        board.clearContents()
        board.setString("old", forType: .string)
        let clip = try XCTUnwrap(copy())
        let seen = board.changeCount
        board.clearContents()
        board.setString("copied since", forType: .string)
        XCTAssertNil(try ClipPasteboard.put(clip, loaded: ClipPasteboard.load(clip), on: board, expecting: seen))
        XCTAssertEqual(board.string(forType: .string), "copied since")
    }

    func testWhatCameFromAnotherComputerIsNotPassedOn() throws {
        let file = directory.appendingPathComponent("a.txt")
        try Data("a".utf8).write(to: file)
        for copyOne in [{ self.board.setString("from there", forType: .string) },
                        { self.board.writeObjects([file as NSURL]) }] {
            board.clearContents()
            XCTAssertTrue(copyOne())
            let there = try XCTUnwrap(copy())
            board.clearContents()
            try paste(there)
            XCTAssertNil(try copy())
            // Copying it again here makes it this computer's.
            board.clearContents()
            XCTAssertTrue(copyOne())
            XCTAssertNotNil(try copy())
        }
    }

    func testOnlyTheFormsThatAreCarriedAreEverPutOn() throws {
        let file = directory.appendingPathComponent("0")
        try Data("file:///etc/hosts".utf8).write(to: file)
        let clip = Clip(reps: [.init(uti: "public.file-url", path: file.path)])
        XCTAssertThrowsError(try paste(clip))
    }
}
