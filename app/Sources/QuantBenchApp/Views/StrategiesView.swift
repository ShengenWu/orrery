import SwiftUI

struct StrategiesView: View {
    @EnvironmentObject var appState: AppState
    @State private var selectedFactorIds: Set<String> = ["mom_20_vol_adj", "donchian_80_pos"]
    @State private var strategyName = "Interactive Combo"
    @State private var topN: Int = 5
    @State private var slippageBps: Double = 5.0
    @State private var rebalance = "weekly_mon"
    @State private var isRunning = false
    @State private var lastRunMs: Double?
    @State private var expandComposer = false
    @Namespace private var composerNS

    var body: some View {
        ZStack(alignment: .bottom) {
            ScrollView {
                VStack(alignment: .leading, spacing: 16) {
                    WeatherBentoCard(
                        title: "Backtest Runs",
                        systemImage: "chart.line.uptrend.xyaxis",
                        trailing: lastRunMs.map { String(format: "Rust %.1f ms", $0) }
                    ) {
                        VStack(spacing: 8) {
                            ForEach(appState.runs) { run in
                                let isSel = run.runId == appState.selectedRunId
                                HStack(spacing: 14) {
                                    VStack(alignment: .leading, spacing: 2) {
                                        Text(run.strategyName).font(.subheadline.weight(.semibold))
                                        Text("\(run.runId) · \(run.createdBy)")
                                            .font(.caption2.monospaced())
                                            .foregroundStyle(.secondary)
                                    }
                                    Spacer()
                                    colMetric("Full CAGR", pct(run.metrics.full.cagr))
                                    colMetric("OOS CAGR", pct(run.metrics.outOfSample.cagr))
                                    colMetric("OOS SR", String(format: "%.2f", run.metrics.outOfSample.sharpe))
                                    colMetric("MaxDD", pct(run.metrics.full.maxDd))
                                    colMetric("Trades", "\(run.metrics.full.tradeCount)")
                                    Button("K 线") {
                                        appState.selectedRunId = run.runId
                                        appState.selectedTab = .chart
                                        Task {
                                            await appState.loadEquity(runId: run.runId)
                                            await appState.loadChart()
                                        }
                                    }
                                    .buttonStyle(.glass)
                                    .controlSize(.small)
                                }
                                .padding(12)
                                .background(
                                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                                        .fill(isSel ? Color.cyan.opacity(0.15) : Color.primary.opacity(0.03))
                                )
                                .overlay(
                                    RoundedRectangle(cornerRadius: 14, style: .continuous)
                                        .strokeBorder(isSel ? Color.cyan.opacity(0.4) : .clear, lineWidth: 1)
                                )
                                .contentShape(Rectangle())
                                .onTapGesture {
                                    appState.selectedRunId = run.runId
                                    Task {
                                        await appState.loadEquity(runId: run.runId)
                                        await appState.loadChart()
                                    }
                                }
                            }
                        }
                    }

                    if let run = appState.selectedRun, !run.yearlyReturns.isEmpty {
                        WeatherBentoCard(title: "Yearly Breakdown", systemImage: "calendar", trailing: run.strategyName) {
                            VStack(spacing: 8) {
                                ForEach(run.yearlyReturns) { row in
                                    HStack {
                                        Text("\(row.year)").font(.caption.monospacedDigit().bold()).frame(width: 50, alignment: .leading)
                                        Text("策略 \(pct(row.strategyReturn))").font(.caption.monospacedDigit()).frame(width: 110, alignment: .leading)
                                        Text("基准 \(pct(row.benchmarkReturn))").font(.caption.monospacedDigit()).foregroundStyle(.secondary).frame(width: 110, alignment: .leading)
                                        Text("超额 \(pct(row.excessReturn))")
                                            .font(.caption.monospacedDigit().weight(.medium))
                                            .foregroundStyle(row.excessReturn >= 0 ? .mint : Color(red: 0.98, green: 0.44, blue: 0.42))
                                            .frame(width: 110, alignment: .leading)
                                        Text("回撤 \(pct(row.maxDd))").font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                                        Spacer()
                                    }
                                }
                            }
                        }
                    }
                }
                .padding(22)
                .padding(.bottom, 120)
            }

            // Floating Liquid Glass Interactive Backtest Bar
            GlassEffectContainer(spacing: 12) {
                VStack(spacing: 10) {
                    if expandComposer {
                        VStack(alignment: .leading, spacing: 10) {
                            HStack(spacing: 12) {
                                TextField("策略名", text: $strategyName)
                                    .textFieldStyle(.roundedBorder)
                                    .frame(width: 180)
                                Stepper("Top \(topN)", value: $topN, in: 1...20)
                                    .frame(width: 110)
                                Picker("调仓", selection: $rebalance) {
                                    Text("Daily").tag("daily")
                                    Text("Weekly").tag("weekly_mon")
                                    Text("Monthly").tag("monthly_first")
                                }
                                .frame(width: 130)
                                Stepper("滑点 \(Int(slippageBps))bp", value: $slippageBps, in: 0...30, step: 1)
                                    .frame(width: 130)
                            }
                            ScrollView(.horizontal, showsIndicators: false) {
                                HStack(spacing: 8) {
                                    ForEach(appState.factors) { f in
                                        let on = selectedFactorIds.contains(f.id)
                                        Button {
                                            if on { selectedFactorIds.remove(f.id) } else { selectedFactorIds.insert(f.id) }
                                        } label: {
                                            Label(f.id, systemImage: on ? "checkmark.circle.fill" : "circle")
                                                .font(.caption.monospaced())
                                        }
                                        .buttonStyle(.glass)
                                        .tint(on ? .cyan : .secondary)
                                    }
                                }
                            }
                        }
                        .padding(14)
                        .glassEffect(.regular, in: .rect(cornerRadius: 20))
                        .glassEffectID("composerExpanded", in: composerNS)
                    }

                    HStack(spacing: 12) {
                        Button {
                            withAnimation(.bouncy) {
                                expandComposer.toggle()
                            }
                        } label: {
                            Label(
                                expandComposer ? "收起参数" : "因子组合 (\(selectedFactorIds.count) 因子 · Top \(topN))",
                                systemImage: expandComposer ? "chevron.down" : "slider.horizontal.3"
                            )
                            .font(.callout.weight(.medium))
                            .padding(.horizontal, 6)
                            .padding(.vertical, 4)
                        }
                        .buttonStyle(.glass)
                        .glassEffectID("composerToggle", in: composerNS)

                        Button {
                            Task { await runInteractiveBacktest() }
                        } label: {
                            Label(isRunning ? "计算中…" : "一键回测", systemImage: "play.fill")
                                .font(.callout.weight(.semibold))
                                .padding(.horizontal, 8)
                                .padding(.vertical, 4)
                        }
                        .buttonStyle(.glassProminent)
                        .disabled(isRunning || selectedFactorIds.isEmpty)
                        .glassEffectID("composerRun", in: composerNS)
                    }
                }
            }
            .padding(.bottom, 18)
            .padding(.horizontal, 20)
        }
    }

    private func runInteractiveBacktest() async {
        guard !appState.selectedDatasetId.isEmpty else { return }
        isRunning = true
        defer { isRunning = false }
        let t0 = Date()
        let signals = selectedFactorIds.sorted().map { ["factor_id": $0, "weight": 1.0] }
        let payload: [String: Any] = [
            "id": strategyName.lowercased().replacingOccurrences(of: " ", with: "_"),
            "name": strategyName,
            "parent_run_id": appState.selectedRunId as Any,
            "change_note": "Interactive UI run",
            "dataset_id": appState.selectedDatasetId,
            "symbols": [],
            "signals": signals,
            "portfolio": [
                "direction": "long_only",
                "selection": ["type": "top_n", "n": topN],
                "weighting": "inv_vol20d",
                "rebalance": rebalance,
                "max_position_weight": 0.35,
                "allow_leverage": false
            ],
            "execution": [
                "signal_lag_bars": 1,
                "fill_price": "next_open",
                "commission_bps": 0.0,
                "slippage_bps": slippageBps,
                "spread_bps": 2.0
            ],
            "evaluation": [
                "in_sample": ["2016-01-04", "2022-12-31"],
                "out_of_sample": ["2023-01-01", "2026-12-11"],
                "benchmark": appState.workspace?.defaultBenchmark ?? "SPY",
                "cost_sensitivity_bps": [0.0, 5.0, 10.0, 20.0]
            ],
            "created_by": "human:ui"
        ]
        if let summary = try? await appState.client.runBacktest(payload: payload) {
            lastRunMs = Date().timeIntervalSince(t0) * 1000.0
            appState.selectedRunId = summary.runId
            if let runs = try? await appState.client.fetchRuns() {
                appState.runs = runs
            }
            await appState.loadEquity(runId: summary.runId)
            await appState.loadChart()
        }
    }

    private func colMetric(_ title: String, _ val: String) -> some View {
        VStack(alignment: .trailing, spacing: 2) {
            Text(title).font(.caption2).foregroundStyle(.secondary)
            Text(val).font(.caption.monospacedDigit().weight(.medium))
        }
        .frame(width: 72, alignment: .trailing)
    }

    private func pct(_ v: Double) -> String {
        String(format: "%.2f%%", v * 100)
    }
}
