import SwiftUI

struct ChartReplayView: View {
    @EnvironmentObject var appState: AppState
    @State private var range: RangeChoice = .all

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
                    bundle: appState.chartBundle,
                    focusRange: appState.chartFocusRange,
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
                    }
                )
            }
            .frame(minHeight: 360, idealHeight: 520)

            tradesTable
                .frame(minHeight: 140, idealHeight: 220)
        }
        .onChange(of: appState.selectedSymbol) { _, _ in Task { await appState.loadChart() } }
        .onChange(of: appState.selectedRunId) { _, _ in Task { await appState.loadChart() } }
        .onChange(of: appState.chartFactorId) { _, _ in Task { await appState.loadChart() } }
        .onChange(of: range) { _, r in apply(r) }
    }

    private var controls: some View {
        HStack(spacing: 14) {
            Picker("标的", selection: $appState.selectedSymbol) {
                ForEach(appState.currentDataset?.symbols ?? [], id: \.self) { sym in
                    Text(sym).tag(sym)
                }
            }
            .fixedSize()

            Picker("叠加策略", selection: $appState.selectedRunId) {
                Text("不叠加").tag(String?.none)
                Divider()
                ForEach(appState.runs) { run in
                    Text(run.strategyName).tag(Optional(run.runId))
                }
            }
            .frame(maxWidth: 300)
            .help("在 K 线上标出该策略对当前标的的买卖点")

            Picker("副图因子", selection: $appState.chartFactorId) {
                Text("无").tag(String?.none)
                Divider()
                ForEach(appState.factors) { f in
                    Text(f.name).tag(Optional(f.id))
                }
            }
            .frame(maxWidth: 240)
            .help("在 K 线下方显示该因子在当前标的上的取值")

            Spacer()

            Picker("区间", selection: $range) {
                ForEach(RangeChoice.allCases) { Text($0.rawValue).tag($0) }
            }
            .pickerStyle(.segmented)
            .labelsHidden()
            .fixedSize()
        }
    }

    private var tradesTable: some View {
        VStack(alignment: .leading, spacing: 0) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text("交易记录").font(.headline)
                if let b = appState.chartBundle {
                    Text("\(b.symbol) · \(b.trades.count) 笔 · 点选一行可在 K 线中定位")
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                Spacer()
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)

            if let trades = appState.chartBundle?.trades, !trades.isEmpty {
                Table(trades, selection: tradeSelection) {
                    TableColumn("日期") { tr in Text(tr.date).monospacedDigit() }
                        .width(min: 86, ideal: 90)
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
                Text(appState.selectedRunId == nil ? "选择一个策略后，这里会列出它在该标的上的交易。" : "该策略在当前标的上没有交易。")
                    .font(.callout)
                    .foregroundStyle(.secondary)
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
            appState.chartFocusRange = [QB.dateParser.string(from: fromDate), lastStr]
        } else {
            appState.chartFocusRange = [firstStr, lastStr]
        }
    }
}
