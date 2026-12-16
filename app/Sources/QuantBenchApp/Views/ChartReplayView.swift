import SwiftUI

struct ChartReplayView: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        VStack(spacing: 0) {
            // Top bar for symbol / run / factor sub-series selection
            HStack(spacing: 12) {
                if let ds = appState.currentDataset {
                    Picker("标的", selection: $appState.selectedSymbol) {
                        ForEach(ds.symbols, id: \.self) { sym in
                            Text(sym).tag(sym)
                        }
                    }
                    .frame(width: 120)
                }

                Picker("策略买卖点", selection: Binding(
                    get: { appState.selectedRunId ?? "" },
                    set: { appState.selectedRunId = $0.isEmpty ? nil : $0 }
                )) {
                    Text("不叠加策略").tag("")
                    ForEach(appState.runs) { run in
                        Text(run.strategyName).tag(run.runId)
                    }
                }
                .frame(width: 240)

                Picker("副图因子", selection: Binding(
                    get: { appState.chartFactorId ?? "" },
                    set: { appState.chartFactorId = $0.isEmpty ? nil : $0 }
                )) {
                    Text("关闭副图").tag("")
                    ForEach(appState.factors) { f in
                        Text(f.id).tag(f.id)
                    }
                }
                .frame(width: 190)

                Spacer()
                if let b = appState.chartBundle {
                    Text("\(b.symbol) · \(b.candles.count) 根日线 · \(b.trades.count) 笔信号")
                        .font(.caption.monospacedDigit())
                        .foregroundStyle(.secondary)
                }
            }
            .padding(.horizontal, 16)
            .padding(.vertical, 10)
            .background(.ultraThinMaterial)
            .onChange(of: appState.selectedSymbol) { _, _ in Task { await appState.loadChart() } }
            .onChange(of: appState.selectedRunId) { _, _ in Task { await appState.loadChart() } }
            .onChange(of: appState.chartFactorId) { _, _ in Task { await appState.loadChart() } }

            VSplitView {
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
                .frame(minHeight: 380)

                // Trade ledger synchronized with K-line markers
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text("逐笔交易记录（点击任意行自动定位 K 线）")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.secondary)
                        Spacer()
                    }
                    .padding(.horizontal, 14)
                    .padding(.top, 8)

                    if let trades = appState.chartBundle?.trades, !trades.isEmpty {
                        List(trades, selection: $appState.selectedTradeId) { tr in
                            HStack(spacing: 12) {
                                Text(tr.date).font(.caption.monospacedDigit()).frame(width: 82, alignment: .leading)
                                Text(tr.side.uppercased())
                                    .font(.caption.bold())
                                    .foregroundStyle(tr.side == "buy" ? .green : .red)
                                    .frame(width: 40, alignment: .leading)
                                Text(String(format: "$%.2f", tr.price))
                                    .font(.caption.monospacedDigit())
                                    .frame(width: 72, alignment: .trailing)
                                Text(String(format: "%.0f%% → %.0f%%", tr.weightBefore * 100, tr.weightAfter * 100))
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(.secondary)
                                    .frame(width: 96, alignment: .trailing)
                                if let pnl = tr.realizedPnlPct {
                                    Text(String(format: "%+.2f%%", pnl * 100))
                                        .font(.caption.monospacedDigit().weight(.semibold))
                                        .foregroundStyle(pnl >= 0 ? .green : .red)
                                        .frame(width: 68, alignment: .trailing)
                                } else {
                                    Text("—").font(.caption).foregroundStyle(.secondary).frame(width: 68, alignment: .trailing)
                                }
                                Text(tr.reason)
                                    .font(.caption2.monospaced())
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                                Spacer()
                            }
                            .contentShape(Rectangle())
                            .onTapGesture {
                                appState.focusTrade(tr)
                            }
                            .tag(tr.id)
                        }
                        .listStyle(.inset)
                    } else {
                        Text("当前标的在所选策略下暂无买卖点。")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                            .padding(14)
                    }
                }
                .frame(minHeight: 160, idealHeight: 210)
            }
        }
    }
}
