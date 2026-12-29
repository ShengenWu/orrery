import Testing
@testable import QuantBenchApp

struct SidebarFoldsTests {
    private struct Item: Identifiable, Equatable { let id: Int }
    private let items = (0..<101).map(Item.init)

    private func ids(_ folds: SidebarFolds, selected: Set<Int> = [], isFiltering: Bool = false) -> [Int] {
        folds.visible(items, in: "classic/Alpha101", selected: selected, isFiltering: isFiltering).map(\.id)
    }

    @Test func groupPreviewsItsFirstItemsAndTheSelection() {
        #expect(ids(.init()) == [0, 1, 2, 3, 4])
        #expect(ids(.init(), selected: [2, 40]) == [0, 1, 2, 3, 4, 40])
    }

    @Test func expandingAndFoldingAreIndependent() {
        var folds = SidebarFolds()
        folds.toggleExpanded("classic/Alpha101")
        #expect(ids(folds).count == 101)
        folds.toggleCollapsed("classic/Alpha101")
        #expect(ids(folds, selected: [2]).isEmpty)
        folds.toggleCollapsed("classic/Alpha101")
        #expect(ids(folds).count == 101)
    }

    @Test func filteringShowsEveryMatchInAFoldedGroup() {
        var folds = SidebarFolds()
        folds.toggleCollapsed("classic/Alpha101")
        #expect(ids(folds, isFiltering: true).count == 101)
    }

    @Test func foldsSurviveStorage() {
        var folds = SidebarFolds()
        folds.toggleCollapsed("mine/动量")
        folds.toggleExpanded("mine/动量")
        folds.toggleExpanded("classic/Alpha191")
        #expect(SidebarFolds(rawValue: folds.rawValue) == folds)
        #expect(SidebarFolds(rawValue: "") == SidebarFolds())
    }
}
