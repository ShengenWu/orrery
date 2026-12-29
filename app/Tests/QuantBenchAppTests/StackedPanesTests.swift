import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
@Suite
struct StackedPanesTests {
    private typealias Panes = StackedPanes<EmptyView, EmptyView>

    @Test func keepsBothPanesUsable() {
        #expect(Panes.bottomHeight(220, available: 800) == 220)
        #expect(Panes.bottomHeight(40, available: 800) == Panes.minimumBottom)
        #expect(Panes.bottomHeight(700, available: 800) == 800 - Panes.gap - Panes.minimumTop)
        #expect(Panes.bottomHeight(220, available: 300) == Panes.minimumBottom)
    }

    @Test func translatesMicrostructureAndOffersItWhenCreatingFactors() {
        #expect(FactorCategory.name("microstructure") == "微观结构")
        #expect(FactorCategory.presets.contains { $0.key == "microstructure" })
        #expect(FactorCategory.name("ExternalCategory") == "ExternalCategory")
    }
}
