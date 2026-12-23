import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

struct CardSurfaceTests {
    @Test func cardSourcesUseTheSharedSurface() throws {
        let sources = Catalog.appDirectory.appendingPathComponent("Sources")
        let files = try #require(FileManager.default.enumerator(at: sources, includingPropertiesForKeys: nil))
            .compactMap { $0 as? URL }.filter { $0.pathExtension == "swift" }
        #expect(!files.isEmpty)
        for file in files {
            let source = try String(contentsOf: file, encoding: .utf8)
            #expect(!source.contains(".fill.quinary, in: RoundedRectangle(cornerRadius: 12"),
                    "Use cardSurface() in \(file.lastPathComponent)")
        }
    }

    @MainActor @Test func lightSurfaceHasContrastAndAnInnerBorder() throws {
        let image = try render(card.cardSurface(), scheme: .light, background: .white)
        let center = try brightness(of: image, x: 100, y: 40)
        let edge = try brightness(of: image, x: 0, y: 40)
        let measurement = "Light card: center \(center), 1 px inner edge \(edge)"
        print(measurement)
        #expect(center <= 0.965, Comment(rawValue: measurement))
        #expect(edge < center, Comment(rawValue: measurement))
    }

    @MainActor @Test func darkSurfaceMatchesThePreviousFill() throws {
        let image = try render(card.cardSurface(), scheme: .dark, background: .black)
        let legacy = try render(
            card.background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous)),
            scheme: .dark, background: .black
        )
        let center = try brightness(of: image, x: 100, y: 40)
        let previousCenter = try brightness(of: legacy, x: 100, y: 40)
        let difference = abs(center - previousCenter)
        let measurement = "Dark card: center \(center), previous center \(previousCenter), difference \(difference)"
        print(measurement)
        #expect(difference <= 1.0 / 255.0, Comment(rawValue: measurement))
    }

    private var card: some View {
        Color.clear.frame(width: 200, height: 80)
    }

    @MainActor private func render(_ card: some View, scheme: ColorScheme, background: Color) throws -> NSBitmapImageRep {
        let renderer = ImageRenderer(content: card.background(background).environment(\.colorScheme, scheme))
        renderer.scale = 1
        renderer.colorMode = .nonLinear
        let image = try #require(renderer.cgImage)
        #expect(image.width == 200 && image.height == 80)
        return NSBitmapImageRep(cgImage: image)
    }

    private func brightness(of image: NSBitmapImageRep, x: Int, y: Int) throws -> CGFloat {
        // Read the renderer's RGB samples directly to avoid applying the display's color profile.
        let color = try #require(image.colorAt(x: x, y: y))
        return 0.2126 * color.redComponent + 0.7152 * color.greenComponent + 0.0722 * color.blueComponent
    }
}
