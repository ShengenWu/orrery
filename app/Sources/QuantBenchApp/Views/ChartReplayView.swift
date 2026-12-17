import SwiftUI

struct ChartReplayView: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        VSplitView {
            // Full-bleed TradingView K-line canvas with clean borderless Liquid Glass control island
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
                .frame(minHeight: 420)

                GlassEffectContainer(spacing: 10) {
                    HStack(spacing: 10) {
                        HStack(spacing: 12) {
                            // Borderless Symbol Menu
                            Menu {
                                ForEach(appState.currentDataset?.symbols ?? [], id: \.self) { sym in
                                    Button(sym) {
                                        appState.selectedSymbol = sym
                                    }
                                }
                            } label: {
                                HStack(spacing: 4) {
                                    Text(appState.selectedSymbol)
                                        .font(.callout.bold().monospaced())
                                    Image(systemName: "chevron.down")
                                        .font(.caption2.weight(.semibold))
                                        .foregroundStyle(.secondary)
                                }
                            }
                            .menuStyle(.borderlessButton)

                            Divider().frame(height: 14)

                            // Borderless Strategy Menu
                            Menu {
                                Button("不叠加策略") { appState.selectedRunId = nil }
                                Divider()
                                ForEach(appState.runs) { run in
                                    Button(run.strategyName) { appState.selectedRunId = run.runId }
                                }
                            } label: {
                                HStack(spacing: 4) {
                                    Image(systemName: "scope")
                                        .font(.caption)
                                        .foregroundStyle(.cyan)
                                    Text(appState.selectedRun?.strategyName ?? "无策略")
                                        .font(.caption.weight(.medium))
                                        .lineLimit(1)
                                    Image(systemName: "chevron.down")
                                        .font(.caption2.weight(.semibold))
                                        .foregroundStyle(.secondary)
                                }
                            }
                            .menuStyle(.borderlessButton)

                            Divider().frame(height: 14)

                            // Borderless Sub-series Factor Menu
                            Menu {
                                Button("关闭副图") { appState.chartFactorId = nil }
                                Divider()
                                ForEach(appState.factors) { f in
                                    Button(f.id) { appState.chartFactorId = f.id }
                                }
                            } label: {
                                HStack(spacing: 4) {
                                    Image(systemName: "function")
                                        .font(.caption)
                                        .foregroundStyle(.secondary)
                                    Text(appState.chartFactorId ?? "副图")
                                        .font(.caption.monospaced())
                                        .foregroundStyle(appState.chartFactorId == nil ? .secondary : .primary)
                                    Image(systemName: "chevron.down")
                                        .font(.caption2.weight(.semibold))
                                        .foregroundStyle(.secondary)
                                }
                            }
                            .menuStyle(.borderlessButton)
                        }
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                        .glassEffect(.regular, in: .capsule)

                        HStack(spacing: 4) {
                            rangeButton("1Y", years: 1)
                            rangeButton("3Y", years: 3)
                            rangeButton("ALL", years: nil)
                        }
                        .padding(.horizontal, 8)
                        .padding(.vertical, 6)
                        .glassEffect(.regular, in: .capsule)
                    }
                }
                .padding(.top, 12)
                .onChange(of: appState.selectedSymbol) { _, _ in Task { await appState.loadChart() } }
                .onChange(of: appState.selectedRunId) { _, _ in Task { await appState.loadChart() } }
                .onChange(of: appState.chartFactorId) { _, _ in Task { await appState.loadChart() } }
            }

            // Compact trade ledger synchronized with K-line markers
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("TRADES LEDGER · 点击任意行定位 K 线")
                        .font(.caption2.weight(.semibold))
                        .tracking(0.6)
                        .foregroundStyle(.secondary)
                    Spacer()
                    if let b = appState.chartBundle {
                        Text("\(b.symbol) · \(b.candles.count) bars · \(b.trades.count) trades")
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.secondary)
                    }
                }
                .padding(.horizontal, 16)
                .padding(.top, 10)

                if let trades = appState.chartBundle?.trades, !trades.isEmpty {
                    ScrollView {
                        LazyVStack(spacing: 2) {
                            ForEach(trades) { tr in
                                let isSel = tr.id == appState.selectedTradeId
                                HStack(spacing: 12) {
                                    Text(tr.date).font(.caption.monospacedDigit()).frame(width: 82, alignment: .leading)
                                    Text(tr.side.uppercased())
                                        .font(.caption2.bold())
                                        .foregroundStyle(tr.side == "buy" ? .mint : Color(red: 0.98, green: 0.44, blue: 0.42))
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
                                            .foregroundStyle(pnl >= 0 ? .mint : Color(red: 0.98, green: 0.44, blue: 0.42))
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
                                .padding(.horizontal, 14)
                                .padding(.vertical, 6)
                                .background(
                                    RoundedRectangle(cornerRadius: 8, style: .continuous)
                                        .fill(isSel ? Color.cyan.opacity(0.18) : .clear)
                                )
                                .contentShape(Rectangle())
                                .onTapGesture {
                                    appState.focusTrade(tr)
                                }
                            }
                        }
                        .padding(.horizontal, 6)
                        .padding(.bottom, 10)
                    }
                } else {
                    Text("当前标的在所选策略下暂无买卖点。")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .padding(16)
                }
            }
            .frame(minHeight: 150, idealHeight: 185)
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
        .padding(.vertical, 2)
    }
}
