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
                            Text(run.originLabel).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    .width(min: 200, ideal: 260)
                    TableColumn("标的池 · 数据源") { run in
                        VStack(alignment: .leading, spacing: 2) {
                            Text(appState.universeName(run.universeId))
                            Text(appState.sourceName(run.sourceId)).font(.caption).foregroundStyle(.secondary)
                        }
                    }
                    .width(min: 140, ideal: 180)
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
                        Text(run.origin?.kind == "equity" ? "—" : "\(run.metrics.full.tradeCount)").monospacedDigit()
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

    @State private var selectedFactorIds: Set<String> = []
    @State private var strategyName = "Interactive Combo"
    @State private var topN: Int = 5
    @State private var rebalance = "weekly_mon"
    @State private var universeId: String?
    @State private var sourceId: String?
    @State private var isStart = "2016-01-04"
    @State private var oosStart = "2023-01-01"
    @State private var oosEnd = ""
    @State private var slippageOverride: Double?
    @State private var isRunning = false
    @State private var errorMsg: String?

    private var universe: UniverseInfo? { appState.workspace?.universe(universeId) }
    private var market: MarketInfo? { appState.workspace?.market(universe?.market) }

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

                Stepper("持仓数量：\(topN)", value: $topN, in: 1...50)

                Picker("调仓频率", selection: $rebalance) {
                    Text("每日").tag("daily")
                    Text("每周一").tag("weekly_mon")
                    Text("每月首日").tag("monthly_first")
                }

                Divider()

                Picker("标的池", selection: Binding(get: { universeId }, set: { universeId = $0; sourceId = nil })) {
                    ForEach(appState.workspace?.universes ?? []) { u in
                        Text("\(u.name)（\(u.kindLabel)）").tag(Optional(u.id))
                    }
                }

                Picker("数据源", selection: $sourceId) {
                    Text("默认（\(appState.sourceName(market?.primarySource))）").tag(String?.none)
                    ForEach(appState.sources(forMarket: universe?.market)) { s in
                        Text(s.name).tag(Optional(s.id))
                    }
                }

                LabeledContent("样本内") {
                    HStack {
                        TextField("", text: $isStart).frame(width: 100).labelsHidden()
                        Text("至 样本外开始前一天").foregroundStyle(.secondary)
                    }
                }
                LabeledContent("样本外") {
                    HStack {
                        TextField("", text: $oosStart).frame(width: 100).labelsHidden()
                        Text("至")
                        TextField("", text: $oosEnd, prompt: Text("数据末尾")).frame(width: 100).labelsHidden()
                    }
                }

                LabeledContent("滑点") {
                    HStack {
                        Stepper(
                            "\(Int(slippageOverride ?? market?.execution.slippageBps ?? 5)) bp",
                            value: Binding(
                                get: { slippageOverride ?? market?.execution.slippageBps ?? 5 },
                                set: { slippageOverride = $0 }
                            ),
                            in: 0...50, step: 1
                        )
                        if slippageOverride != nil {
                            Button("恢复预设") { slippageOverride = nil }.buttonStyle(.link)
                        }
                    }
                }
            }
            .formStyle(.columns)

            Text(executionNote)
                .font(.caption)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)

            if let errorMsg {
                Text(errorMsg).font(.callout).foregroundStyle(QB.loss).textSelection(.enabled)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }
                    .keyboardShortcut(.cancelAction)
                Button(isRunning ? "回测中…" : "运行回测") { Task { await run() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(isRunning || selectedFactorIds.isEmpty || strategyName.isEmpty || universeId == nil)
            }
        }
        .padding(20)
        .frame(width: 520)
        .onAppear(perform: prefill)
        .task { if appState.sources.isEmpty { await appState.loadSources() } }
    }

    private var executionNote: String {
        guard let m = market else { return "" }
        let e = m.execution
        return "执行规则取 \(m.market) 市场预设：信号滞后 \(e.signalLagBars) 根 K 线、次日开盘成交、佣金 \(QB.num(e.commissionBps)) bp、点差 \(QB.num(e.spreadBps)) bp；基准 \(m.defaultBenchmark)。"
    }

    /// Start from the selected run, so 新建回测 reads as "change one thing and rerun".
    private func prefill() {
        let run = appState.selectedRun
        universeId = run?.universeId.flatMap { $0.isEmpty ? nil : $0 }
            ?? appState.effectiveEvalUniverse?.id
        sourceId = run?.sourceId.flatMap { $0.isEmpty ? nil : $0 }
        if let w = run?.window, w.inSample.count == 2, w.outOfSample.count == 2 {
            isStart = w.inSample[0]
            oosStart = w.outOfSample[0]
        }
        let known = Set(appState.factors.map(\.id))
        selectedFactorIds = Set(["mom_20_vol_adj", "donchian_80_pos"]).intersection(known)
        if selectedFactorIds.isEmpty, let first = appState.factors.first { selectedFactorIds = [first.id] }
    }

    /// Last date of the chosen source (or the market's primary), else today.
    private var dataEnd: String {
        let id = sourceId ?? market?.primarySource
        return appState.sources.first(where: { $0.id == id })?.coverage?.dateRange.last
            ?? QB.dateParser.string(from: Date())
    }

    private func dayBefore(_ s: String) -> String? {
        guard let d = QB.date(s), let prev = Calendar.current.date(byAdding: .day, value: -1, to: d) else { return nil }
        return QB.dateParser.string(from: prev)
    }

    private func run() async {
        guard let universeId else { return }
        guard QB.date(isStart) != nil, QB.date(oosStart) != nil, let isEnd = dayBefore(oosStart) else {
            errorMsg = "日期格式应为 YYYY-MM-DD"
            return
        }
        let end = oosEnd.trimmingCharacters(in: .whitespaces).isEmpty ? dataEnd : oosEnd
        isRunning = true
        defer { isRunning = false }
        let t0 = Date()
        let signals = selectedFactorIds.sorted().map { ["factor_id": $0, "weight": 1.0] }
        var overrides: [String: Any] = [:]
        if let slip = slippageOverride { overrides["slippage_bps"] = slip }
        var payload: [String: Any] = [
            "strategy": [
                "id": strategyName.lowercased().replacingOccurrences(of: " ", with: "_"),
                "name": strategyName,
                "parent_run_id": appState.selectedRunId as Any,
                "change_note": "Interactive UI run",
                "signals": signals,
                "portfolio": [
                    "direction": "long_only",
                    "selection": ["type": "top_n", "n": topN],
                    "weighting": "inv_vol20d",
                    "rebalance": rebalance,
                    "max_position_weight": 0.35,
                    "allow_leverage": false
                ],
                "execution_overrides": overrides,
                "created_by": "human:ui"
            ] as [String: Any],
            "universe_id": universeId,
            "window": [
                "in_sample": [isStart, isEnd],
                "out_of_sample": [oosStart, end]
            ],
            "cost_sensitivity_bps": [0.0, 5.0, 10.0, 20.0]
        ]
        if let sourceId { payload["source_id"] = sourceId }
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
