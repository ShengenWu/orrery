import SwiftUI
@testable import QuantBenchApp

/// One page's sidebar beside its detail at fixed widths. `NavigationSplitView` needs a window to lay out its columns.
struct PageHarness: View {
    let tab: SidebarTab
    var sidebarWidth = ContentView.sidebarIdealWidth
    var quantilePointer: NativeChart.Pointer?
    @State var library = ClassicFactorLibrary()
    @State private var dataState = DataPageState()

    var body: some View {
        HStack(spacing: 0) {
            Group {
                switch tab {
                case .factors: FactorsSidebar(classicLibrary: library)
                case .strategies: StrategiesSidebar()
                case .data: DataSidebar(state: dataState)
                case .chart: Color.clear
                }
            }
            .frame(width: tab == .chart ? 0 : sidebarWidth)
            ProposalFillLayout {
                switch tab {
                case .factors: FactorsView(classicLibrary: library, quantilePointer: quantilePointer)
                case .strategies: StrategiesView()
                case .data: DataView(state: dataState)
                case .chart: ChartReplayView(includesWebChart: false)
                }
            }
        }
    }
}
