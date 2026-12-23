import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

struct CardSurfaceTests {
    @Test func formulaSurfaceIsScopedToDefinition() throws {
        let sources = Catalog.appDirectory.appendingPathComponent("Sources")
        let files = try #require(FileManager.default.enumerator(at: sources, includingPropertiesForKeys: nil))
            .compactMap { $0 as? URL }.filter { $0.pathExtension == "swift" }
        #expect(!files.isEmpty)
        let fill = ".background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))"
        for file in files {
            let source = try String(contentsOf: file, encoding: .utf8)
            #expect(!source.contains(".cardSurface()"), "Legacy surface in \(file.path)")
            let calls = source.components(separatedBy: ".formulaSurface()").count - 1
            #expect(calls == (file.lastPathComponent == "FactorsView.swift" ? 2 : 0), "Unexpected formula surface in \(file.path)")
            if file.lastPathComponent == "FactorsView.swift" {
                let definition = try #require(source.range(of: "struct FactorDefinition"))
                let chart = try #require(source.range(of: "private struct ChartCard"))
                let definitionSource = String(source[definition.lowerBound..<chart.lowerBound])
                #expect(definitionSource.components(separatedBy: ".formulaSurface()").count - 1 == 2)
                let expression = try #require(definitionSource.range(of: "if let expr = factor.source.expr"))
                let path = try #require(definitionSource.range(of: "else if let path = factor.source.path"))
                let tags = try #require(definitionSource.range(of: "FlowLayout {"))
                #expect(String(definitionSource[expression.lowerBound..<path.lowerBound]).contains(".formulaSurface()"))
                #expect(String(definitionSource[path.lowerBound..<tags.lowerBound]).contains(".formulaSurface()"))
                #expect(String(source[chart.lowerBound...]).contains(fill))
            } else if file.lastPathComponent == "Theme.swift" {
                let panel = try #require(source.range(of: "struct Panel<"))
                let panelEnd = try #require(source.range(of: "extension Panel where"))
                let metric = try #require(source.range(of: "struct MetricTile:"))
                let metricEnd = try #require(source.range(of: "struct FactTag:"))
                #expect(String(source[panel.lowerBound..<panelEnd.lowerBound]).contains(fill))
                #expect(String(source[metric.lowerBound..<metricEnd.lowerBound]).contains(fill))
            } else if file.lastPathComponent == "CompareViews.swift" {
                #expect(source.components(separatedBy: fill).count - 1 == 3)
            }
        }
    }

    @MainActor @Test func lightSurfaceHasContrastWithoutBorder() throws {
        let image = try render(card.formulaSurface(), scheme: .light, background: .white)
        let legacy = try render(card.background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous)), scheme: .light, background: .white)
        let center = try brightness(of: image, x: 100, y: 40)
        let edge = try brightness(of: image, x: 0, y: 40)
        let previous = try brightness(of: legacy, x: 100, y: 40)
        let measurement = "Light formula: center \(center), edge \(edge), quinary \(previous), difference \(previous - center)"
        print(measurement)
        #expect(center <= 0.96, Comment(rawValue: measurement))
        #expect(previous - center >= 0.015, Comment(rawValue: measurement))
        #expect(abs(edge - center) <= 1.0 / 255.0, Comment(rawValue: measurement))
    }

    @MainActor @Test func darkSurfaceMatchesThePreviousFill() throws {
        let image = try render(card.formulaSurface(), scheme: .dark, background: .black)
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

    @MainActor @Test func floatingCardAttenuatesBackdrop() throws {
        for scheme in [ColorScheme.dark, .light] {
            func contrast(backed: Bool, material: Bool = false) throws -> CGFloat {
                let stripes = HStack(spacing: 0) { Color.black; Color.white }
                let surface = card.background {
                    if material {
                        if backed { AgentCardSurface() }
                        else { RoundedRectangle(cornerRadius: 16, style: .continuous).fill(.regularMaterial) }
                    } else if backed {
                        AgentCardBacking()
                    }
                }.background(stripes)
                let image = try render(surface, scheme: scheme, background: .white)
                return try brightness(of: image, x: 150, y: 40) - brightness(of: image, x: 50, y: 40)
            }
            let bare = try contrast(backed: false)
            let backed = try contrast(backed: true)
            print("Card contrast at material input [\(scheme)] bare \(bare), backed \(backed)")
            let original = try contrast(backed: false, material: true)
            let current = try contrast(backed: true, material: true)
            print("Rendered material [\(scheme)] original \(original), backed \(current)")
            #expect(current < original * 0.8)
            #expect(bare > 0.99)
            #expect(abs(backed - (scheme == .dark ? 0.65 : 0.45)) < 0.01)
        }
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
