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

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                // Interactive Factor Composer
                VStack(alignment: .leading, spacing: 12) {
                    HStack {
                        Text("交互式因子组合 · Rust 实时回测")
                            .font(.headline)
                        Spacer()
                        if let ms = lastRunMs {
                            Text(String(format: "上次耗时 %.1f ms", ms))
                                .font(.caption.monospacedDigit())
                                .foregroundStyle(.green)
                        }
                    }

                    HStack(spacing: 12) {
                        TextField("策略名", text: $strategyName)
                            .frame(width: 200)
                        Stepper("Top N: \(topN)", value: $topN, in: 1...20)
                            .frame(width: 130)
                        Picker("调仓", selection: $rebalance) {
                            Text("Daily").tag("daily")
                            Text("Weekly").tag("weekly_mon")
                            Text("Monthly").tag("monthly_first")
                        }
                        .frame(width: 140)
                        Stepper("滑点 \(Int(slippageBps)) bps", value: $slippageBps, in: 0...30, step: 1)
                            .frame(width: 150)
                        Spacer()
                        Button {
                            Task { await runInteractiveBacktest() }
                        } label: {
                            Label(isRunning ? "计算中..." : "一键回测", systemImage: "play.fill")
                        }
                        .buttonStyle(.borderedProminent)
                        .disabled(isRunning || selectedFactorIds.isEmpty)
                    }

                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 8) {
                            ForEach(appState.factors) { f in
                                let on = selectedFactorIds.contains(f.id)
                                Button {
                                    if on { selectedFactorIds.remove(f.id) } else { selectedFactorIds.insert(f.id) }
                                } label: {
                                    HStack(spacing: 5) {
                                        Image(systemName: on ? "checkmark.circle.fill" : "circle")
                                        Text(f.id).font(.caption.monospaced())
                                    }
                                    .padding(.horizontal, 10)
                                    .padding(.vertical, 6)
                                    .background(on ? Color.cyan.opacity(0.25) : Color.white.opacity(0.06), in: Capsule())
                                }
                                .buttonStyle(.plain)
                            }
                        }
                    }
                }
                .qbGlassCard()

                // Runs table
                VStack(alignment: .leading, spacing: 10) {
                    Text("回测记录（点击选中联动总览与 K 线买卖点）")
                        .font(.headline)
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
                            Button("看 K 线") {
                                appState.selectedRunId = run.runId
                                appState.selectedTab = .chart
                                Task {
                                    await appState.loadEquity(runId: run.runId)
                                    await appState.loadChart()
                                }
                            }
                            .buttonStyle(.bordered)
                            .controlSize(.small)
                        }
                        .padding(10)
                        .background(
                            isSel ? Color.cyan.opacity(0.16) : Color.white.opacity(0.04),
                            in: RoundedRectangle(cornerRadius: 10)
                        )
                        .onTapGesture {
                            appState.selectedRunId = run.runId
                            Task {
                                await appState.loadEquity(runId: run.runId)
                                await appState.loadChart()
                            }
                        }
                    }
                }
                .qbGlassCard()

                if let run = appState.selectedRun, !run.yearlyReturns.isEmpty {
                    VStack(alignment: .leading, spacing: 8) {
                        Text("分年收益对比 (\(run.strategyName))")
                            .font(.headline)
                        ForEach(run.yearlyReturns) { row in
                            HStack {
                                Text("\(row.year)").font(.caption.monospacedDigit().bold()).frame(width: 50, alignment: .leading)
                                Text("策略 \(pct(row.strategyReturn))").font(.caption.monospacedDigit()).frame(width: 110, alignment: .leading)
                                Text("基准 \(pct(row.benchmarkReturn))").font(.caption.monospacedDigit()).foregroundStyle(.secondary).frame(width: 110, alignment: .leading)
                                Text("超额 \(pct(row.excessReturn))")
                                    .font(.caption.monospacedDigit())
                                    .foregroundStyle(row.excessReturn >= 0 ? .green : .red)
                                    .frame(width: 110, alignment: .leading)
                                Text("最大回撤 \(pct(row.maxDd))").font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                                Spacer()
                            }
                        }
                    }
                    .qbGlassCard()
                }
            }
            .padding(18)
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
            await appState.refreshAll()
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
