import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
@Suite
struct ResizableSidebarTests {
    @Test func clampsSavedAndDraggedWidths() {
        let page = ResizableSidebarPage.factors
        #expect(page.clampedWidth(100) == 220)
        #expect(page.clampedWidth(320) == 320)
        #expect(page.clampedWidth(500) == 420)
        #expect(page.clampedWidth(.nan) == page.defaultWidth)
    }

    @Test func usesIndependentPersistenceKeysAndKeepsExistingDefaults() {
        let pages = ResizableSidebarPage.allCases
        #expect(pages.map(\.widthKey) == ["sidebarWidth.factors", "sidebarWidth.strategies", "sidebarWidth.data"])
        #expect(pages.map(\.defaultWidth) == [280, 300, 280])
    }

    @Test func minimumWindowWithWidestSidebarSelectsTheTwoRowScope() async throws {
        let available = ContentView.minimumWindowWidth - ContentView.contentLeading
            - CGFloat(ResizableSidebarPage.widthRange.upperBound) - ResizableSidebarPage.dividerWidth
            - 2 * FactorsView.detailHorizontalPadding
        #expect(available == 600)
        let frames = try await HorizonTests().scopeFrames(width: available + 2 * FactorsView.detailHorizontalPadding
            + ResizableSidebarPage.widthRange.upperBound + ResizableSidebarPage.dividerWidth,
            sidebar: ResizableSidebarPage.widthRange.upperBound)
        #expect(frames.window.minY >= frames.viewport.maxY)
    }

    @Test(arguments: [220.0, 420.0])
    func detailTracksEveryProposedWidth(_ sidebarWidth: Double) async {
        let preferences = InMemoryTestPreferences(values: [ResizableSidebarPage.factors.widthKey: sidebarWidth])
        var detailFrame: CGRect?
        let controller = NSHostingController(rootView: ResizableSidebar(.factors) {
            Color.clear
        } detail: {
            Color.clear.onGeometryChange(for: CGRect.self) { $0.frame(in: .global) } action: { detailFrame = $0 }
        }
        .defaultAppStorage(preferences))

        for width: CGFloat in [1092, 1180, 1092] {
            controller.view.setFrameSize(CGSize(width: width, height: 740))
            controller.view.layoutSubtreeIfNeeded()
            await Task.yield()
            #expect(detailFrame?.minX == CGFloat(sidebarWidth) + ResizableSidebarPage.dividerWidth)
            #expect(detailFrame?.maxX == width)
        }
        #expect(controller.view.window == nil)
    }

    @Test func translatesMicrostructureAndOffersItWhenCreatingFactors() {
        #expect(FactorCategory.name("microstructure") == "微观结构")
        #expect(FactorCategory.presets.contains { $0.key == "microstructure" })
        #expect(FactorCategory.name("ExternalCategory") == "ExternalCategory")
    }
}
