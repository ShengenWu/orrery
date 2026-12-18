import SwiftUI

struct ChartReplayView: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue
    @State private var range: RangeChoice = .all
    @State private var brushMode = false

    private var priceMode: PriceColorMode {
        PriceColorMode(rawValue: priceColorRaw) ?? .greenUp
    }

    enum RangeChoice: String, CaseIterable, Identifiable {
        case oneYear = "1 年"
        case threeYears = "3 年"
        case all = "全部"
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
                guard let id, let tr = appState.chartBundle?.trades.first(where: { $0.id == id }) else { return }
                appState.focusTrade(tr)
            }
        )
    }

    var body: some View {
        VSplitView {
            VStack(spacing: 0) {
                controls
                    .padding(.horizontal, 16)
                    .padding(.vertical, 10)
                Divider()
                TradingViewChartWebView(
                    isActive: appState.selectedTab == .chart,
                    bundle: appState.chartBundle,
                    focusRange: appState.chartFocusRange,
                    selectedTradeId: appState.selectedTradeId,
                    priceMode: priceMode,
                    brushRange: appState.brushedRange,
                    brushMode: brushMode,
                    onVisibleRangeChanged: { from, to in
                        Task { @MainActor in
                            appState.visibleRange = [from, to]
                            await appState.syncUiContext()
                        }
                    },
                    onMarkerSelected: { tradeId, _ in
                        Task { @MainActor in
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
                    }
                )
            }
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
            .frame(minHeight: 360, idealHeight: 520)

            tradesTable
                .frame(minHeight: 140, idealHeight: 220)
        }
        .onChange(of: appState.selectedSymbol) { _, _ in
            appState.brushedRange = nil
            if appState.selectedTab == .chart { Task { await appState.loadChart() } }
        }
        .onChange(of: appState.selectedRunId) { _, _ in
            if appState.selectedTab == .chart { Task { await appState.loadChart() } }
        }
        .onChange(of: appState.chartFactorId) { _, _ in
            if appState.selectedTab == .chart { Task { await appState.loadChart() } }
        }
        .onChange(of: range) { _, r in apply(r) }
    }

    private var controls: some View {
        let recentBarsOnly = intraday && appState.chartBundle?.frequency != "4h"
        return HStack(spacing: 14) {
            Button {
                appState.showSymbolSearch = true
            } label: {
                HStack(spacing: 6) {
                    Text(appState.selectedSymbol).font(.body.monospaced().weight(.semibold))
                    Image(systemName: "chevron.down").font(.caption)
                }
            }
            .buttonStyle(.borderless)
            .help("换一个标的（⌘K）")

            Picker("数据源", selection: Binding(
                get: { appState.chartSourceId },
                set: { appState.chartSourceId = $0; Task { await appState.loadChart() } }
            )) {
                Text("默认（\(appState.sourceName(defaultSource))）").tag(String?.none)
                let list = appState.chartSources(forMarket: market)
                if !list.isEmpty { Divider() }
                ForEach(list) { s in
                    Text(s.name).tag(Optional(s.id))
                }
            }
            .fixedSize()

            Picker("叠加策略", selection: Binding(
                get: { overlayRuns.contains(where: { $0.runId == appState.selectedRunId }) ? appState.selectedRunId : nil },
                set: { appState.selectedRunId = $0 }
            )) {
                Text("不叠加").tag(String?.none)
                Divider()
                ForEach(overlayRuns) { run in
                    Text("\(run.strategyName) · \(appState.universeName(run.universeId))").tag(Optional(run.runId))
                }
            }
            .frame(maxWidth: 300)
            .disabled(recentBarsOnly)

            Picker("副图因子", selection: $appState.chartFactorId) {
                Text("无").tag(String?.none)
                Divider()
                ForEach(appState.factors) { f in
                    Text(f.name).tag(Optional(f.id))
                }
            }
            .frame(maxWidth: 240)
            .disabled(recentBarsOnly)

            Spacer()

            if let b = appState.brushedRange, b.count == 2 {
                HStack(spacing: 7) {
                    if appState.hasConfiguredAgentMCP || appState.agentWorking {
                        AgentGazeDot(pulseToken: appState.gazePulseToken)
                    }
                    Text("\(b[0]) – \(b[1])").monospacedDigit()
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
                .background(Color.accentColor.opacity(0.16), in: Capsule())
            }

            Toggle(isOn: $brushMode) {
                Label("框选", systemImage: "rectangle.dashed")
            }
            .toggleStyle(.button)
            .help("框选（或按住 Shift 拖动）")

            if let b = appState.chartBundle, b.isIntraday {
                FactTag(text: "\(b.frequency) · \(b.candles.count) 根")
            } else {
                Picker("区间", selection: $range) {
                    ForEach(RangeChoice.allCases) { Text($0.rawValue).tag($0) }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }
        }
    }

    private var market: String? { appState.marketOf(appState.selectedSymbol) }

    private var intraday: Bool { appState.chartBundle?.isIntraday ?? false }

    private var chartTimezone: String {
        appState.chartBundle?.timezone ?? appState.sourceTimezone(appState.chartSourceId ?? defaultSource)
    }

    /// Trades inside the selected range, or all of them.
    private var visibleTrades: [TradeRecord]? {
        guard let trades = appState.chartBundle?.trades else { return nil }
        guard let b = appState.brushedRange, b.count == 2 else { return trades }
        let timezone = chartTimezone
        return trades.filter {
            let time = intraday ? QB.formatBarTime($0.date, timezone: timezone) : $0.date
            return time >= b[0] && time <= b[1]
        }
    }

    private func clearBrush() {
        appState.brushedRange = nil
        Task { await appState.syncUiContext() }
    }

    /// Run source if overlaying a run, else the market's primary source.
    private var defaultSource: String? {
        if let src = appState.selectedRun?.sourceId, !src.isEmpty, appState.selectedRunId != nil { return src }
        return appState.primarySource(forMarket: market)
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
                if let b = appState.chartBundle {
                    let countLabel = currentIndex.map { "\($0 + 1) / \(trades.count) 笔" } ?? "\(trades.count) 笔"
                    if let total = b.totalTrades, total > b.trades.count {
                        HStack(spacing: 0) {
                            if appState.brushedRange?.count == 2 {
                                Text("\(b.symbol) · \(countLabel)")
                                Text(" · \(b.trades.count)/\(total)")
                                    .foregroundStyle(.orange)
                            } else {
                                let truncated = currentIndex.map { "\($0 + 1) / \(b.trades.count) 笔 · 共 \(total)" }
                                    ?? "\(b.trades.count) / \(total) 笔"
                                Text("\(b.symbol) · ")
                                Text(truncated)
                                    .foregroundStyle(.orange)
                            }
                        }
                        .font(.callout.monospacedDigit())
                        .foregroundStyle(.secondary)
                    } else {
                        Text("\(b.symbol) · \(countLabel)")
                            .font(.callout.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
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
                        Text(QB.formatBarTime(tr.date, timezone: timezone)).monospacedDigit()
                    }
                    .width(min: intraday ? 118 : 86, ideal: intraday ? 128 : 90)
                    TableColumn("方向") { tr in
                        Text(tr.side == "buy" ? "买入" : "卖出")
                            .foregroundStyle(tr.side == "buy" ? QB.gain : QB.loss)
                    }
                    .width(min: 40, ideal: 46)
                    TableColumn("成交价") { tr in Text(String(format: "%.2f", tr.price)).monospacedDigit() }
                        .width(min: 64, ideal: 72)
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
                        Text(tr.reason)
                            .font(.callout.monospaced())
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
        guard let candles = appState.chartBundle?.candles,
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
