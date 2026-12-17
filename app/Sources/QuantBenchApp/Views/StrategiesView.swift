import SwiftUI

struct StrategiesView: View {
    @EnvironmentObject var appState: AppState
    @State private var showComposer = false

    private var selection: Binding<String?> {
        Binding(
            get: { appState.selectedRunId },
            set: { id in
                guard let id, id != appState.selectedRunId else { return }
                appState.selectedRunId = id
                Task {
                    await appState.loadEquity(runId: id)
                    await appState.loadChart()
                }
            }
        )
    }

    var body: some View {
        VSplitView {
            VStack(alignment: .leading, spacing: 0) {
                sectionHeader("全部回测", detail: "\(appState.runs.count) 次")
                Table(appState.runs, selection: selection) {
                    TableColumn("策略") { run in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(run.strategyName)
                            Text(run.createdBy).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    .width(min: 220, ideal: 300)
                    TableColumn("结论") { run in VerdictLabel(verdict: run.verdict) }
                        .width(min: 80, ideal: 100)
                    TableColumn("全区间年化") { run in pctCell(run.metrics.full.cagr) }
                        .width(min: 80, ideal: 90)
                    TableColumn("样本外年化") { run in pctCell(run.metrics.outOfSample.cagr) }
                        .width(min: 80, ideal: 90)
                    TableColumn("样本外夏普") { run in
                        Text(QB.num(run.metrics.outOfSample.sharpe)).monospacedDigit()
                    }
                    .width(min: 70, ideal: 80)
                    TableColumn("最大回撤") { run in
                        Text(QB.pct(run.metrics.full.maxDd)).monospacedDigit().foregroundStyle(QB.loss)
                    }
                    .width(min: 70, ideal: 80)
                    TableColumn("交易次数") { run in
                        Text("\(run.metrics.full.tradeCount)").monospacedDigit()
                    }
                    .width(min: 60, ideal: 70)
                }
                .contextMenu(forSelectionType: String.self) { ids in
                    if let id = ids.first {
                        Button("在 K 线中查看") { openChart(id) }
                    }
                } primaryAction: { ids in
                    if let id = ids.first { openChart(id) }
                }
            }
            .frame(minHeight: 160, idealHeight: 240)

            VStack(alignment: .leading, spacing: 0) {
                sectionHeader("逐年表现", detail: appState.selectedRun?.strategyName)
                Table(appState.selectedRun?.yearlyReturns ?? []) {
                    TableColumn("年份") { row in Text(String(row.year)).monospacedDigit() }
                        .width(min: 50, ideal: 60)
                    TableColumn("策略收益") { row in pctCell(row.strategyReturn) }
                    TableColumn("基准收益") { row in
                        Text(QB.signedPct(row.benchmarkReturn)).monospacedDigit().foregroundStyle(.secondary)
                    }
                    TableColumn("超额收益") { row in pctCell(row.excessReturn) }
                    TableColumn("年内最大回撤") { row in
                        Text(QB.pct(row.maxDd)).monospacedDigit().foregroundStyle(.secondary)
                    }
                }
            }
            .frame(minHeight: 200)
        }
        .toolbar {
            ToolbarItem {
                Button {
                    showComposer = true
                } label: {
                    Label("新建回测", systemImage: "plus")
                }
                .help("组合因子运行一次新回测")
            }
        }
        .sheet(isPresented: $showComposer) {
            BacktestComposer(isPresented: $showComposer)
        }
    }

    private func sectionHeader(_ title: String, detail: String?) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(title).font(.headline)
            if let detail {
                Text(detail).font(.callout).foregroundStyle(.secondary)
            }
            Spacer()
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }

    private func pctCell(_ v: Double) -> some View {
        Text(QB.signedPct(v)).monospacedDigit().foregroundStyle(QB.signColor(v))
    }

    private func openChart(_ runId: String) {
        appState.selectedRunId = runId
        appState.selectedTab = .chart
        Task {
            await appState.loadEquity(runId: runId)
            await appState.loadChart()
        }
    }
}

private struct BacktestComposer: View {
    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool

    @State private var selectedFactorIds: Set<String> = ["mom_20_vol_adj", "donchian_80_pos"]
    @State private var strategyName = "Interactive Combo"
    @State private var topN: Int = 5
    @State private var slippageBps: Double = 5.0
    @State private var rebalance = "weekly_mon"
    @State private var isRunning = false
    @State private var errorMsg: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("新建回测").font(.title3.weight(.semibold))

            Form {
                TextField("策略名称", text: $strategyName)

                LabeledContent("因子（等权合成）") {
                    VStack(alignment: .leading, spacing: 6) {
                        ForEach(appState.factors) { f in
                            Toggle(isOn: Binding(
                                get: { selectedFactorIds.contains(f.id) },
                                set: { on in
                                    if on { selectedFactorIds.insert(f.id) } else { selectedFactorIds.remove(f.id) }
                                }
                            )) {
                                Text(f.name)
                            }
                        }
                    }
                }

                Stepper("持仓数量：\(topN)", value: $topN, in: 1...20)

                Picker("调仓频率", selection: $rebalance) {
                    Text("每日").tag("daily")
                    Text("每周一").tag("weekly_mon")
                    Text("每月首日").tag("monthly_first")
                }

                Stepper("滑点：\(Int(slippageBps)) bp", value: $slippageBps, in: 0...30, step: 1)
            }
            .formStyle(.columns)

            Text("执行规则固定：信号滞后 1 根 K 线、次日开盘成交、点差 2 bp；样本内 2016–2022，样本外 2023 起。")
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            if let errorMsg {
                Text(errorMsg).font(.callout).foregroundStyle(QB.loss)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }
                    .keyboardShortcut(.cancelAction)
                Button(isRunning ? "回测中…" : "运行回测") { Task { await run() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(isRunning || selectedFactorIds.isEmpty || strategyName.isEmpty)
            }
        }
        .padding(20)
        .frame(width: 480)
    }

    private func run() async {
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
        do {
            let summary = try await appState.client.runBacktest(payload: payload)
            let ms = Date().timeIntervalSince(t0) * 1000.0
            appState.selectedRunId = summary.runId
            if let runs = try? await appState.client.fetchRuns() {
                appState.runs = runs
            }
            await appState.loadEquity(runId: summary.runId)
            await appState.loadChart()
            appState.statusBanner = String(format: "回测完成，用时 %.0f ms", ms)
            isPresented = false
        } catch {
            errorMsg = error.localizedDescription
        }
    }
}
