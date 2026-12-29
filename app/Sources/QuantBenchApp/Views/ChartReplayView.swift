import SwiftUI

struct ChartReplayView: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue
    @AppStorage("chartIndicators.v1") private var indicatorJSON = ""
    @State private var showsIndicators = false
    @State private var focusedIndicatorID: UUID?
    @State private var range: RangeChoice = .all
    @State private var brushMode = false
    @State private var usesSingleControlRow = false
    private let includesWebChart: Bool

    static let singleRowControlsMinimumWidth: CGFloat = 1000
    static let indicatorButtonWidth: CGFloat = 112

    init(includesWebChart: Bool = true) {
        self.includesWebChart = includesWebChart
    }

    private var priceMode: PriceColorMode {
        PriceColorMode(rawValue: priceColorRaw) ?? .greenUp
    }

    private var indicatorConfig: Binding<IndicatorConfig> {
        Binding(
            get: { IndicatorConfig.load(indicatorJSON) },
            set: { if let encoded = $0.encoded() { indicatorJSON = encoded } }
        )
    }

    enum RangeChoice: String, CaseIterable, Identifiable {
        case oneYear = "1 年"
        case threeYears = "3 年"
        case all = "全部"

        var label: String {
            switch self {
            case .oneYear: return String(localized: "1 年")
            case .threeYears: return String(localized: "3 年")
            case .all: return String(localized: "全部")
            }
        }
        var id: String { rawValue }
        var years: Int? {
            switch self {
            case .oneYear: return 1
            case .threeYears: return 3
            case .all: return nil
            }
        }
    }

    private var tradeSelection: Binding<String?> {
        Binding(
            get: { appState.selectedTradeId },
            set: { id in
                guard let id, let tr = appState.replayBundle?.trades.first(where: { $0.id == id }) else { return }
                appState.focusTrade(tr)
            }
        )
    }

    var body: some View {
        VStack(spacing: 0) {
            controls
                .padding(.horizontal, 16)
                .padding(.vertical, 10)
                .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.chartControls: $0] }
            if let runTimeframe = appState.chartRunTimeframe, appState.chartTimeframe != runTimeframe {
                Text("切换周期后不显示成交标记")
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.horizontal, 16)
                    .padding(.bottom, 8)
            }
            if let bundle = appState.replayBundle,
               bundle.segmentBreak != nil || bundle.disputedRanges?.isEmpty == false {
                SegmentNotice(gap: bundle.segmentBreak,
                              showCurrent: bundle.segmentBreak == nil ? nil : { appState.showCurrentSegment() })
                    .padding(.horizontal, 16).padding(.bottom, 10)
            }
            StackedPanes {
                chartCanvas
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
                    .overlay(alignment: .topTrailing) {
                        if appState.isLoadingChart {
                            ProgressView().controlSize(.small).padding(10)
                        }
                    }
                    .overlay {
                        if let err = appState.chartError {
                            ContentUnavailableView {
                                Label("无法加载 \(appState.selectedSymbol)", systemImage: "exclamationmark.triangle")
                            } description: {
                                Text(err).textSelection(.enabled)
                            }
                            .background(.background)
                        }
                    }
                    .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.chartCanvas] = $1 }
            } bottom: {
                tradesTable
            }
        }
        .onChange(of: appState.selectedSymbol) { _, _ in
            appState.brushedRange = nil
        }
        .onChange(of: appState.chartRequest) { _, _ in
            if appState.selectedTab == .chart { Task { await appState.loadChart() } }
        }
        .onChange(of: range) { _, r in apply(r) }
        .onChange(of: appState.selectedTab) { _, tab in
            if tab != .chart { showsIndicators = false }
        }
    }

    @ViewBuilder private var chartCanvas: some View {
        if includesWebChart {
            TradingViewChartWebView(
                isActive: appState.selectedTab == .chart,
                bundle: appState.replayBundle,
                focusRange: appState.chartFocusRange,
                selectedTradeId: appState.selectedTradeId,
                priceMode: priceMode,
                brushRange: appState.brushedRange,
                brushMode: brushMode,
                indicators: indicatorConfig.wrappedValue,
                onVisibleRangeChanged: { from, to in
                    Task { @MainActor in
                        appState.visibleRange = [from, to]
                        await appState.syncUiContext()
                    }
                },
                onMarkerSelected: { tradeId, _ in
                    Task { @MainActor in
                        guard appState.replayBundle?.trades.contains(where: { $0.id == tradeId }) == true else { return }
                        appState.selectedTradeId = tradeId
                        await appState.syncUiContext()
                    }
                },
                onBrush: { r in
                    Task { @MainActor in
                        let changedToSelection = (r != nil && r != appState.brushedRange)
                        appState.brushedRange = r
                        if changedToSelection {
                            appState.gazePulseToken += 1
                        }
                        await appState.syncUiContext()
                    }
                },
                onIndicatorAction: handleIndicatorAction
            )
        } else {
            Color.clear
        }
    }

    private var controls: some View {
        let layout = usesSingleControlRow
            ? AnyLayout(HStackLayout(spacing: 14))
            : AnyLayout(VStackLayout(alignment: .leading, spacing: 8))
        return layout {
            chartSelectors
            replayControls
#if DEBUG
                .layoutProbe("chart-replay")
#endif
        }
        .frame(minWidth: 0, maxWidth: .infinity, alignment: .leading)
        .onGeometryChange(for: Bool.self) { proxy in
            proxy.size.width >= Self.singleRowControlsMinimumWidth
        } action: { fits in
            usesSingleControlRow = fits
        }
    }

    private var chartSelectors: some View {
        HStack(spacing: 14) {
            Button {
                appState.showSymbolSearch = true
            } label: {
                HStack(spacing: 6) {
                    Text(verbatim: appState.selectedSymbol).font(.body.monospaced().weight(.semibold))
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Image(systemName: "chevron.down").font(.caption)
                }
            }
            .buttonStyle(.borderless)
            .help("换一个标的（⌘K）")
            .frame(maxWidth: 150, alignment: .leading)

            Picker("数据源", selection: Binding(
                get: { appState.chartSourceId },
                set: { appState.selectChartSource($0) }
            )) {
                Text(verbatim: appState.sourceName(appState.defaultChartSourceId)).tag(String?.none)
                let list = appState.chartSources(forMarket: market)
                if !list.isEmpty { Divider() }
                ForEach(list) { s in
                    Text(verbatim: s.name).tag(Optional(s.id))
                }
            }
            .accessibilityIdentifier("chart-source")
#if DEBUG
            .layoutProbe("chart-source")
#endif
            .frame(minWidth: 0, maxWidth: 210)
            .clipped()

            if !appState.chartTimeframes.isEmpty {
                Picker("周期", selection: Binding(
                    get: { appState.chartTimeframe },
                    set: { appState.selectChartTimeframe($0) }
                )) {
                    ForEach(appState.chartTimeframes, id: \.self) { Text(verbatim: $0).monospacedDigit().tag($0) }
                }
                .frame(minWidth: 0, maxWidth: 100)
                .clipped()
            }

            Picker("叠加策略", selection: Binding(
                get: { overlayRuns.contains(where: { $0.runId == appState.selectedRunId }) ? appState.selectedRunId : nil },
                set: { appState.selectedRunId = $0 }
            )) {
                Text("不叠加").tag(String?.none)
                Divider()
                ForEach(overlayRuns) { run in
                    let label = [run.strategyName, appState.universeName(run.universeId)]
                        .joined(separator: String(localized: "，"))
                    Text(verbatim: label).tag(Optional(run.runId))
                }
            }
            .frame(minWidth: 0, maxWidth: 300)
            .clipped()

            Picker("副图因子", selection: $appState.chartFactorId) {
                Text("无").tag(String?.none)
                Divider()
                ForEach(appState.factors) { f in
                    Text(verbatim: f.name).tag(Optional(f.id))
                }
            }
            .frame(minWidth: 0, maxWidth: 240)
            .clipped()
        }
    }

    private var replayControls: some View {
        HStack(spacing: 14) {
            if let b = appState.brushedRange, b.count == 2 {
                HStack(spacing: 7) {
                    if appState.hasConfiguredAgentMCP || appState.agentWorking {
                        AgentGazeDot(pulseToken: appState.gazePulseToken)
                    }
                    Text(verbatim: "\(b[0]) – \(b[1])").monospacedDigit()
                        .lineLimit(1)
                        .truncationMode(.middle)
                    Button {
                        clearBrush()
                    } label: {
                        Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                }
                .font(.callout)
                .padding(.horizontal, 10)
                .padding(.vertical, 4)
                .frame(maxWidth: 260)
                .background(Color.accentColor.opacity(0.16), in: Capsule())
            }

            Toggle(isOn: $brushMode) {
                Label("框选", systemImage: "rectangle.dashed")
            }
            .toggleStyle(.button)
            .help("框选（或按住 Shift 拖动）")

            Button {
                focusedIndicatorID = nil
                showsIndicators.toggle()
            } label: {
                Label("指标", systemImage: "waveform.path")
                    .font(.system(size: 13))
                    .lineLimit(1)
            }
            .fixedSize(horizontal: true, vertical: false)
            .frame(maxWidth: Self.indicatorButtonWidth)
            .popover(isPresented: $showsIndicators, arrowEdge: .bottom) {
                IndicatorPanel(config: indicatorConfig, focusedID: $focusedIndicatorID)
            }

            if let b = appState.replayBundle, b.isIntraday {
                HStack(spacing: 6) {
                    FactTag(text: b.frequency, truncates: true)
                    FactTag(text: String(localized: "\(b.candles.count) 根"), truncates: true)
                }
            } else {
                Picker("区间", selection: $range) {
                    ForEach(RangeChoice.allCases) { Text($0.label).monospacedDigit().tag($0) }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .frame(minWidth: 0, maxWidth: 180)
            }
        }
    }

    private func handleIndicatorAction(_ id: UUID, _ action: IndicatorAction) {
        var config = indicatorConfig.wrappedValue
        guard config.instances.contains(where: { $0.id == id }) else { return }
        switch action {
        case .toggle:
            config.update(id) { $0.visible.toggle() }
            indicatorConfig.wrappedValue = config
        case .remove:
            config.remove(id)
            indicatorConfig.wrappedValue = config
        case .settings:
            focusedIndicatorID = id
            showsIndicators = true
        }
    }

    private var market: String? { appState.marketOf(appState.selectedSymbol) }

    private var tradeTimeframe: String {
        appState.chartRunTimeframe ?? appState.replayBundle?.frequency ?? appState.chartTimeframe
    }

    private var intraday: Bool {
        if case .intraday = QB.BarTimeStyle(timeframe: tradeTimeframe, timezone: nil) { return true }
        return false
    }

    private var chartTimezone: String {
        appState.replayBundle?.timezone ?? appState.sourceTimezone(appState.chartRequest?.sourceId)
    }

    /// Trades inside the selected range, or all of them.
    private var visibleTrades: [TradeRecord]? {
        guard let trades = appState.replayBundle?.trades else { return nil }
        guard let b = appState.brushedRange, b.count == 2 else { return trades }
        let style = QB.BarTimeStyle(timeframe: appState.replayBundle?.frequency, timezone: chartTimezone)
        return trades.filter {
            let time = QB.formatBarTime($0.date, style: style)
            return time >= b[0] && time <= b[1]
        }
    }

    private func clearBrush() {
        appState.brushedRange = nil
        Task { await appState.syncUiContext() }
    }

    /// Only runs whose universe is in this instrument's market can have traded it.
    private var overlayRuns: [BacktestRunSummary] {
        appState.runs.filter { appState.runCanHold($0, appState.selectedSymbol) }
    }

    private var tradesTable: some View {
        let trades = visibleTrades ?? []
        let timezone = chartTimezone
        let currentIndex = trades.firstIndex(where: { $0.id == appState.selectedTradeId })
        return VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .center, spacing: 8) {
                Text("交易记录").font(.headline)
                if let b = appState.replayBundle {
                    let countLabel = currentIndex.map { String(localized: "\($0 + 1) / \(trades.count) 笔") } ?? String(localized: "\(trades.count) 笔")
                    HStack(spacing: 6) {
                        Text(verbatim: b.symbol)
                        if let total = b.totalTrades, total > b.trades.count {
                            if appState.brushedRange?.count == 2 {
                                Text(verbatim: countLabel)
                                    .foregroundStyle(.secondary)
                                Text("\(b.trades.count)/\(total)")
                                    .foregroundStyle(.orange)
                            } else {
                                let truncated = currentIndex.map { String(localized: "\($0 + 1) / \(b.trades.count) 笔（共 \(total)）") }
                                    ?? String(localized: "\(b.trades.count) / \(total) 笔")
                                Text(truncated)
                                    .foregroundStyle(.orange)
                            }
                        } else {
                            Text(verbatim: countLabel)
                                .foregroundStyle(.secondary)
                        }
                    }
                    .font(.callout.monospacedDigit())
                }
                Spacer()
                if !trades.isEmpty, appState.selectedTab == .chart {
                    tradeStepButtons(trades: trades, currentIndex: currentIndex)
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 8)

            if !trades.isEmpty, appState.selectedTab == .chart {
                Table(trades, selection: tradeSelection) {
                    TableColumn("日期") { tr in
                        Text(QB.formatBarTime(tr.date, timeframe: tradeTimeframe, timezone: timezone)).monospacedDigit()
                    }
                    .width(min: intraday ? 118 : 86, ideal: intraday ? 128 : 90)
                    TableColumn("方向") { tr in
                        Text(QB.tradeDirection(tr))
                            .foregroundStyle(tr.side == "buy" ? QB.gain : QB.loss)
                    }
                    .width(min: 72, ideal: 80)
                    TableColumn("成交价") { tr in Text(String(format: "%.2f", tr.price)).monospacedDigit() }
                        .width(min: 64, ideal: 72)
                    TableColumn("数量") { tr in
                        Text(tr.quantity.map { $0.formatted(.number.precision(.fractionLength(0...6))) } ?? "—")
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    }
                    .width(min: 66, ideal: 76)
                    TableColumn("仓位变化") { tr in
                        Text(String(format: "%.0f%% → %.0f%%", tr.weightBefore * 100, tr.weightAfter * 100))
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    }
                    .width(min: 90, ideal: 100)
                    TableColumn("已实现盈亏") { tr in
                        if let pnl = tr.realizedPnlPct {
                            Text(QB.signedPct(pnl)).monospacedDigit().foregroundStyle(QB.signColor(pnl))
                        } else {
                            Text("—").foregroundStyle(.tertiary)
                        }
                    }
                    .width(min: 72, ideal: 80)
                    TableColumn("信号依据") { tr in
                        Text(QB.formatTradeReason(tr.reason))
                            .font(.callout.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .help(tr.reason)
                    }
                }
            } else {
                Text("—")
                    .font(.title3)
                    .foregroundStyle(.tertiary)
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
    }

    private func apply(_ r: RangeChoice) {
        guard let candles = appState.replayBundle?.candles,
              let lastStr = candles.last?.time,
              let firstStr = candles.first?.time else { return }
        if let years = r.years, let lastDate = QB.date(lastStr),
           let fromDate = Calendar.current.date(byAdding: .year, value: -years, to: lastDate) {
            appState.chartFocusRange = [QB.dateParser.string(from: fromDate), QB.dateParser.string(from: lastDate)]
        } else {
            appState.chartFocusRange = [firstStr, lastStr]
        }
    }

    @ViewBuilder
    private func tradeStepButtons(trades: [TradeRecord], currentIndex: Int?) -> some View {
        let prevBtn = Button {
            stepTrade(trades: trades, delta: -1)
        } label: {
            Image(systemName: "chevron.left")
                .font(.caption.weight(.semibold))
                .frame(width: 24, height: 22)
        }
        .buttonStyle(.bordered)
        .controlSize(.small)
        .help("上一笔交易（←）")

        let nextBtn = Button {
            stepTrade(trades: trades, delta: 1)
        } label: {
            Image(systemName: "chevron.right")
                .font(.caption.weight(.semibold))
                .frame(width: 24, height: 22)
        }
        .buttonStyle(.bordered)
        .controlSize(.small)
        .help("下一笔交易（→）")

        if appState.selectedTab == .chart {
            HStack(spacing: 4) {
                prevBtn.keyboardShortcut(.leftArrow, modifiers: [])
                nextBtn.keyboardShortcut(.rightArrow, modifiers: [])
            }
        } else {
            HStack(spacing: 4) {
                prevBtn
                nextBtn
            }
        }
    }

    private func stepTrade(trades: [TradeRecord], delta: Int) {
        guard !trades.isEmpty else { return }
        let nextIdx: Int
        if let cur = trades.firstIndex(where: { $0.id == appState.selectedTradeId }) {
            nextIdx = (cur + delta + trades.count) % trades.count
        } else {
            nextIdx = delta >= 0 ? 0 : trades.count - 1
        }
        appState.focusTrade(trades[nextIdx])
    }
}
