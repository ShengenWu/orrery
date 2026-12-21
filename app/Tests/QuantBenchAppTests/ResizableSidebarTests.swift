import Foundation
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

    @Test func minimumWindowWithWidestSidebarSelectsTheTwoRowScope() {
        let available = ContentView.minimumWindowWidth - ContentView.contentLeading
            - CGFloat(ResizableSidebarPage.widthRange.upperBound) - ResizableSidebarPage.dividerWidth
            - 2 * FactorsView.detailHorizontalPadding
        #expect(available == 600)
        #expect(available < FactorsView.singleRowScopeMinimumWidth)
    }

    @Test func translatesMicrostructureAndOffersItWhenCreatingFactors() {
        #expect(FactorCategory.name("microstructure") == "微观结构")
        #expect(FactorCategory.presets.contains { $0.key == "microstructure" })
        #expect(FactorCategory.name("ExternalCategory") == "ExternalCategory")
    }
}
