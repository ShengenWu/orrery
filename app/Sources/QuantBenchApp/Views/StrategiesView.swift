import SwiftUI

/// 策略: every run on the left, the selected run on the right.
struct StrategiesView: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue
    @State private var showSweepRuns = false
    @State private var sidebarQuery = ""
    @State private var sidebarTag: String?

    private var comparing: Bool { appState.compareRunIds.count >= 2 }

    private var sidebarRuns: [BacktestRunSummary] {
        appState.runs.filter { run in
            showSweepRuns || run.sweepId == nil || run.runId == appState.selectedRunId
                || appState.compareRunIds.contains(run.runId)
        }
    }

    /// One run: its detail. Several (⌘/⇧-click): side by side.
    private var selection: Binding<Set<String>> {
        Binding(
            get: {
                if comparing { return Set(appState.compareRunIds) }
                return appState.selectedRunId.map { [$0] } ?? []
            },
            set: { ids in
                let ordered = appState.runs.map(\.runId).filter(ids.contains)
                if ordered.count >= 2 {
                    if ordered == appState.compareRunIds { return }
                    appState.compareRunIds = ordered
                    Task { await appState.compareRuns(ordered) }
                    return
                }
                if !appState.compareRunIds.isEmpty { appState.compareRunIds = [] }
                guard let id = ordered.first, id != appState.selectedRunId else { return }
                appState.selectedRunId = id
                Task {
                    await appState.loadEquity(runId: id)
                    await appState.loadRunSymbols(runId: id)
                }
            }
        )
    }

    var body: some View {
        let priceColorMode = PriceColorMode(rawValue: priceColorRaw) ?? .greenUp
        let runs = sidebarRuns
        let filtered = SidebarFilter.apply(runs, appState.labels, query: sidebarQuery, tag: sidebarTag)
        return ResizableSidebar(.strategies) {
            VStack(alignment: .leading, spacing: 0) {
                LabelSidebarFilter(query: $sidebarQuery, selection: $sidebarTag,
                                   tags: SidebarFilter.tags(in: runs, labels: appState.labels))
                if appState.runs.contains(where: { $0.sweepId != nil }) {
                    Toggle("显示扫描子运行", isOn: $showSweepRuns)
                        .controlSize(.small)
                        .padding(.horizontal, 14)
                        .padding(.vertical, 8)
                }
                List(selection: selection) {
                    ForEach(filtered.visible) { run in
                        RunRow(
                            run: run,
                            subtitle: runSubtitle(run),
                            priceColorMode: priceColorMode,
                            isComparing: comparing,
                            isIncludedInCompare: comparing
                                ? appState.compareRunIds.contains(run.runId)
                                : appState.selectedRunId == run.runId,
                            canToggleCompare: comparing || appState.selectedRunId != run.runId
                        ) { [appState, id = run.runId] in
                            appState.toggleCompareRun(id)
                        }
                        .equatable()
                        .tag(run.runId)
                    }
                }
                .listStyle(.sidebar)
                .scrollContentBackground(.hidden)
                .contextMenu(forSelectionType: String.self) { ids in
                    if let id = ids.first {
                        Button("在 K 线中查看") { openChart(id) }
                    }
                } primaryAction: { ids in
                    if let id = ids.first { openChart(id) }
                }
                .anchorPreference(key: LabelSidebarBounds.self, value: .bounds) { [.list: $0] }

                LabelSidebarArchive(items: filtered.archived, select: { selection.wrappedValue = [$0.runId] }) { run in
                    RunRow(run: run, subtitle: runSubtitle(run), priceColorMode: priceColorMode, canToggleCompare: false)
                }
            }
            .onChange(of: appState.workspaceGeneration) { _, _ in
                showSweepRuns = false
                sidebarQuery = ""
                sidebarTag = nil
            }
        } detail: {
            if comparing {
                RunCompareView()
                    .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if appState.selectedRun == nil {
                ContentUnavailableView {
                    Label(appState.runs.isEmpty ? String(localized: "还没有回测") : String(localized: "选择一次运行"), systemImage: "chart.line.uptrend.xyaxis")
                } description: {
                    EmptyView()
                } actions: {
                    if appState.runs.isEmpty {
                        Button("新建回测") { appState.showComposer = true }
                        if appState.factors.isEmpty {
                            Button("打开示例工作区") { appState.openDemoWorkspace() }
                                .disabled(!appState.canOpenDemoWorkspace)
                        }
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                OverviewView()
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .sheet(isPresented: $appState.showComposer) {
            BacktestComposer(isPresented: $appState.showComposer)
        }
    }

    private func openChart(_ runId: String) {
        if let run = appState.runs.first(where: { $0.runId == runId }) {
            Task {
                if appState.runSymbols[runId] == nil {
                    await appState.loadRunSymbols(runId: runId)
                }
                appState.openChartForRun(run)
            }
        }
    }

    private func runSubtitle(_ run: BacktestRunSummary) -> String {
        var parts: [String] = []
        if let uid = run.universeId, !uid.isEmpty {
            parts.append(appState.universeName(uid))
        }
        let note = run.changeNote.trimmingCharacters(in: .whitespaces)
        if !note.isEmpty && note != "Interactive UI run" {
            parts.append(note)
        } else if let p = run.spec?.portfolio {
            parts.append(contentsOf: [p.selection?.label ?? "—", p.rebalanceLabel])
        } else if run.origin != nil {
            parts.append(String(localized: "导入"))
        }
        return parts.joined(separator: String(localized: "，"))
    }
}

/// One run: what it is (name, context) and the one number that judges it.
struct RunRow: View, Equatable {
    let run: BacktestRunSummary
    var subtitle: String = ""
    var priceColorMode: PriceColorMode = .greenUp
    var isComparing: Bool = false
    var isIncludedInCompare: Bool = false
    var canToggleCompare: Bool = true
    var onToggleCompare: () -> Void = {}
    @State private var isHovered = false

    // The comparison action is bound to the run ID for the lifetime of this page.
    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.run.runId == rhs.run.runId
            && lhs.run.createdBy == rhs.run.createdBy
            && lhs.run.strategyName == rhs.run.strategyName
            && lhs.run.verdict == rhs.run.verdict
            && lhs.run.metrics.outOfSample.cagr == rhs.run.metrics.outOfSample.cagr
            && lhs.subtitle == rhs.subtitle
            && lhs.priceColorMode == rhs.priceColorMode
            && lhs.isComparing == rhs.isComparing
            && lhs.isIncludedInCompare == rhs.isIncludedInCompare
            && lhs.canToggleCompare == rhs.canToggleCompare
    }

    var body: some View {
        let cagr = run.metrics.outOfSample.cagr
        HStack(alignment: .center, spacing: 8) {
            VStack(alignment: .leading, spacing: 2) {
                HStack(spacing: 5) {
                    if let vColor = verdictDotColor {
                        Circle().fill(vColor).frame(width: 6.5, height: 6.5)
                    }
                    Text(verbatim: run.strategyName)
                        .font(.body.weight(.medium))
                        .lineLimit(1)
                    CreatorBadge(creator: run.createdBy)
                }
                if !subtitle.isEmpty {
                    Text(subtitle)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                }
            }
            Spacer(minLength: 6)
            Text(QB.signedPct(cagr, digits: 1))
                .font(.body.monospacedDigit().weight(.medium))
                .foregroundStyle(cagr >= 0 ? priceColorMode.gainColor : priceColorMode.lossColor)
            if canToggleCompare {
                HoverCompareToggle(
                    isIncluded: isComparing && isIncludedInCompare,
                    isVisible: isHovered || isComparing,
                    action: onToggleCompare
                )
            }
        }
        .padding(.vertical, 5)
        .contentShape(Rectangle())
        .onHover { isHovered = $0 }
    }

    private var verdictDotColor: Color? {
        switch run.verdict {
        case "supported": return QB.statusOk
        case "unsupported": return QB.statusError
        case "insufficient_evidence": return QB.caution
        default: return nil
        }
    }
}

private struct BacktestComposer: View {
    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool

    @State private var selectedFactorIds: Set<String> = []
    @State private var strategyName = String(localized: "Interactive Combo")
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
    private var sourceOptions: [SourceInfo] { appState.sources(forMarket: universe?.market) }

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
                                Text(verbatim: f.name)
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
                    Text("未选择").tag(String?.none)
                    ForEach(sourceOptions) { s in
                        Text(verbatim: s.name).tag(Optional(s.id))
                    }
                }

                LabeledContent("样本内") {
                    HStack {
                        TextField(String(), text: $isStart).frame(width: 100).labelsHidden()
                        Text("至 样本外开始前一天").foregroundStyle(.secondary)
                    }
                }
                LabeledContent("样本外") {
                    HStack {
                        TextField(String(), text: $oosStart).frame(width: 100).labelsHidden()
                        Text("至")
                        TextField(String(), text: $oosEnd, prompt: Text("数据末尾")).frame(width: 100).labelsHidden()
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
                Text(errorMsg).font(.callout).foregroundStyle(QB.statusError).textSelection(.enabled)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }
                    .keyboardShortcut(.cancelAction)
                Button(isRunning ? String(localized: "回测中…") : String(localized: "运行回测")) { Task { await run() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(isRunning || selectedFactorIds.isEmpty || strategyName.isEmpty || universeId == nil
                              || !sourceOptions.contains(where: { $0.id == sourceId }))
            }
        }
        .padding(20)
        .frame(width: 520)
        .onAppear(perform: prefill)
        .onChange(of: sourceOptions.map(\.id)) { _, ids in
            if let sourceId, !ids.contains(sourceId) { self.sourceId = nil }
        }
        .task { if appState.sources.isEmpty { await appState.loadSources() } }
    }

    private var executionNote: String {
        guard let m = market else { return "" }
        let e = m.execution
        return String(localized: "执行规则取 \(m.market) 市场预设：\(e.fillTimingLabel)成交、佣金 \(QB.num(e.commissionBps)) bp、点差 \(QB.num(e.spreadBps)) bp；基准 \(m.defaultBenchmark)。")
    }

    /// Start from the selected run, so 新建回测 reads as "change one thing and rerun".
    private func prefill() {
        let run = appState.selectedRun
        universeId = run?.universeId.flatMap { $0.isEmpty ? nil : $0 }
            ?? appState.effectiveEvalUniverse?.id
        let preferred = run == nil ? appState.primarySource(forMarket: universe?.market) : run?.sourceId
        sourceId = sourceOptions.first(where: { $0.id == preferred })?.id
        if let w = run?.window, w.inSample.count == 2, w.outOfSample.count == 2 {
            isStart = w.inSample[0]
            oosStart = w.outOfSample[0]
        }
        let known = Set(appState.factors.map(\.id))
        selectedFactorIds = Set(["mom_20_vol_adj", "donchian_80_pos"]).intersection(known)
        if selectedFactorIds.isEmpty, let first = appState.factors.first { selectedFactorIds = [first.id] }
    }

    /// Last date of the chosen source, else today.
    private var dataEnd: String {
        sourceOptions.first(where: { $0.id == sourceId })?.coverage?.dateRange.last
            ?? QB.localToday()
    }

    private func dayBefore(_ s: String) -> String? {
        guard let d = QB.date(s), let prev = Calendar.current.date(byAdding: .day, value: -1, to: d) else { return nil }
        return QB.dateParser.string(from: prev)
    }

    private func run() async {
        guard let universeId, let sourceId, sourceOptions.contains(where: { $0.id == sourceId }) else { return }
        let sourceMarket = self.universe?.market
        guard QB.date(isStart) != nil, QB.date(oosStart) != nil, let isEnd = dayBefore(oosStart) else {
            errorMsg = String(localized: "日期格式应为 YYYY-MM-DD")
            return
        }
        let end = oosEnd.trimmingCharacters(in: .whitespaces).isEmpty ? dataEnd : oosEnd
        guard let backtest = appState.beginBacktest() else { return }
        defer { appState.endBacktest(backtest) }
        isRunning = true
        defer { isRunning = false }
        let t0 = Date()
        let signals = selectedFactorIds.sorted().map { ["factor_id": $0, "weight": 1.0] }
        var overrides: [String: Any] = [:]
        if let slip = slippageOverride { overrides["slippage_bps"] = slip }
        let payload: [String: Any] = [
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
            "source_id": sourceId,
            "window": [
                "in_sample": [isStart, isEnd],
                "out_of_sample": [oosStart, end]
            ],
            "cost_sensitivity_bps": [0.0, 5.0, 10.0, 20.0]
        ]
        do {
            guard try await appState.recheckBacktestSource(sourceId, market: sourceMarket) else {
                if self.sourceId == sourceId { self.sourceId = nil }
                return
            }
            guard self.sourceId == sourceId, self.universeId == universeId else { return }
            let summary = try await appState.client.runBacktest(payload: payload)
            let ms = Date().timeIntervalSince(t0) * 1000.0
            appState.selectedRunId = summary.runId
            if let runs = try? await appState.client.fetchRuns() {
                appState.runs = runs
            }
            await appState.loadEquity(runId: summary.runId)
            await appState.loadRunSymbols(runId: summary.runId)
            await appState.loadChart()
            appState.statusBanner = String(localized: "回测完成，用时 \(QB.num(ms, digits: 0)) ms")
            isPresented = false
        } catch {
            errorMsg = error.localizedDescription
        }
    }
}
