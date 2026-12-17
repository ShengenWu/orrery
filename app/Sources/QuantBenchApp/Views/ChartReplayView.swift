import SwiftUI

struct ChartReplayView: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        VSplitView {
            // Full-bleed TradingView K-line canvas with floating Liquid Glass control island on top
            ZStack(alignment: .top) {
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
                .frame(minHeight: 400)

                // Floating Liquid Glass Control Bar over K-line chart (refraction over live chart)
                GlassEffectContainer(spacing: 10) {
                    HStack(spacing: 10) {
                        HStack(spacing: 8) {
                            if let ds = appState.currentDataset {
                                Picker("标的", selection: $appState.selectedSymbol) {
                                    ForEach(ds.symbols, id: \.self) { sym in
                                        Text(sym).tag(sym)
                                    }
                                }
                                .labelsHidden()
                                .frame(width: 88)
                            }

                            Divider().frame(height: 16)

                            Picker("策略买卖点", selection: Binding(
                                get: { appState.selectedRunId ?? "" },
                                set: { appState.selectedRunId = $0.isEmpty ? nil : $0 }
                            )) {
                                Text("无策略").tag("")
                                ForEach(appState.runs) { run in
                                    Text(run.strategyName).tag(run.runId)
                                }
                            }
                            .labelsHidden()
                            .frame(width: 190)

                            Divider().frame(height: 16)

                            Picker("副图因子", selection: Binding(
                                get: { appState.chartFactorId ?? "" },
                                set: { appState.chartFactorId = $0.isEmpty ? nil : $0 }
                            )) {
                                Text("无副图").tag("")
                                ForEach(appState.factors) { f in
                                    Text(f.id).tag(f.id)
                                }
                            }
                            .labelsHidden()
                            .frame(width: 145)
                        }
                        .padding(.horizontal, 12)
                        .padding(.vertical, 6)
                        .glassEffect(.regular, in: .capsule)

                        HStack(spacing: 4) {
                            rangeButton("1Y", years: 1)
                            rangeButton("3Y", years: 3)
                            rangeButton("ALL", years: nil)
                        }
                        .padding(.horizontal, 6)
                        .padding(.vertical, 4)
                        .glassEffect(.regular, in: .capsule)
                    }
                }
                .padding(.top, 12)
                .onChange(of: appState.selectedSymbol) { _, _ in Task { await appState.loadChart() } }
                .onChange(of: appState.selectedRunId) { _, _ in Task { await appState.loadChart() } }
                .onChange(of: appState.chartFactorId) { _, _ in Task { await appState.loadChart() } }
            }

            // Trade ledger synchronized with K-line markers (content layer)
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("逐笔交易记录（点击任意行自动定位 K 线）")
                        .font(.caption.weight(.semibold))
                        .foregroundStyle(.secondary)
                    Spacer()
                    if let b = appState.chartBundle {
                        Text("\(b.symbol) · \(b.candles.count) bars · \(b.trades.count) trades")
                            .font(.caption.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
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
            .frame(minHeight: 160, idealHeight: 205)
        }
    }

    private func rangeButton(_ title: String, years: Int?) -> some View {
        Button(title) {
            guard let candles = appState.chartBundle?.candles,
                  let lastStr = candles.last?.time,
                  let firstStr = candles.first?.time else { return }
            if let years, let lastDate = ISO8601DateFormatter.yyyyMMdd.date(from: lastStr),
               let fromDate = Calendar.current.date(byAdding: .year, value: -years, to: lastDate) {
                appState.chartFocusRange = [ISO8601DateFormatter.yyyyMMdd.string(from: fromDate), lastStr]
            } else {
                appState.chartFocusRange = [firstStr, lastStr]
            }
        }
        .buttonStyle(.borderless)
        .font(.caption.monospacedDigit().weight(.medium))
        .padding(.horizontal, 6)
        .padding(.vertical, 3)
    }
}
