import SwiftUI

/// 策略: every run on the left, the selected run on the right.
struct StrategiesView: View {
    @EnvironmentObject var appState: AppState

    private var comparing: Bool { appState.compareRunIds.count >= 2 }

    var body: some View {
        Group {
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
                .softToolbarEdge()
            } else {
                OverviewView()
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            }
        }
        .sheet(isPresented: $appState.showComposer) {
            BacktestComposer(isPresented: $appState.showComposer)
        }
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
                        .foregroundStyle(.primary)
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

    @State private var baseRun: BacktestRunSummary?
    @State private var draft = BacktestDraft(run: nil, factorIds: [])
    @State private var universeId: String?
    @State private var sourceId: String?
    @State private var isStart = "2016-01-04"
    @State private var oosStart = "2023-01-01"
    @State private var oosEnd = ""
    @State private var isRunning = false
    @State private var errorMsg: String?

    private var universe: UniverseInfo? { appState.workspace?.universe(universeId) }
    private var market: MarketInfo? { appState.workspace?.market(universe?.market) }
    private var sourceOptions: [SourceInfo] { appState.sources(forMarket: universe?.market) }
    private var portfolio: PortfolioConfigSpec { draft.base.portfolio }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            Text("新建回测").font(.title3.weight(.semibold))

            Form {
                TextField("策略名称", text: $draft.name)

                if draft.canEditSignals {
                    LabeledContent("因子") { factorList }
                }
                selectionRows
                portfolioRows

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
                        TextField(String(), text: $oosStart, prompt: Text("无")).frame(width: 100).labelsHidden()
                        Text("至")
                        TextField(String(), text: $oosEnd, prompt: Text("数据末尾")).frame(width: 100).labelsHidden()
                    }
                }

                executionRows
            }
            .formStyle(.columns)

            if let errorMsg {
                Text(errorMsg).font(.callout).foregroundStyle(QB.statusError).textSelection(.enabled)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }
                    .keyboardShortcut(.cancelAction)
                Button(isRunning ? String(localized: "回测中…") : String(localized: "运行回测")) { Task { await run() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(isRunning || !draft.isComplete || universeId == nil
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

    /// Workspace factors, plus any the inherited strategy uses that the list no longer has.
    private var factorChoices: [(id: String, name: String)] {
        let known = appState.factors.map { (id: $0.id, name: $0.name) }
        let ids = Set(known.map(\.id))
        let missing = draft.base.signals.map(\.factorId).filter { !ids.contains($0) }.map { (id: $0, name: $0) }
        // The strategy's own factors come first, so a long library never hides them.
        let used = Set(draft.base.signals.map(\.factorId))
        return missing + known.filter { used.contains($0.id) } + known.filter { !used.contains($0.id) }
    }

    private var factorList: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 6) {
                ForEach(factorChoices, id: \.id) { factor in
                    HStack(spacing: 8) {
                        Toggle(isOn: Binding(
                            get: { draft.weight(of: factor.id) != nil },
                            set: { draft.setWeight($0 ? 1 : nil, for: factor.id) }
                        )) {
                            Text(verbatim: factor.name).lineLimit(1)
                        }
                        Spacer(minLength: 8)
                        if let weight = draft.weight(of: factor.id) {
                            TextField(value: Binding(get: { weight }, set: { draft.setWeight($0, for: factor.id) }),
                                      format: .number.precision(.fractionLength(0...4))) {
                                Text("权重")
                            }
                            .labelsHidden()
                            .multilineTextAlignment(.trailing)
                            .monospacedDigit()
                            .frame(width: 64)
                        }
                    }
                    .frame(minHeight: 22)
                }
            }
        }
        .scrollBounceBehavior(.basedOnSize)
        .frame(maxHeight: min(CGFloat(factorChoices.count) * 28, 168))
        // A scroll view reports its bottom edge as the baseline; the label belongs beside the first factor.
        .alignmentGuide(.firstTextBaseline) { $0[.top] + 16 }
    }

    @ViewBuilder
    private var selectionRows: some View {
        let isRank = draft.base.rankSelection != nil
        if let original = draft.base.longTopN {
            Stepper(isRank ? String(localized: "多头 Top \(draft.topN)") : String(localized: "持仓数量：\(draft.topN)"),
                    value: $draft.topN, in: 1...max(500, original))
        } else if let selection = portfolio.selection {
            LabeledContent("选股") { Text(verbatim: selection.label) }
        }
        if let original = draft.base.shortTopN {
            Stepper("空头 Top \(draft.shortTopN)", value: $draft.shortTopN, in: 1...max(500, original))
        }
        if let filters = portfolio.filters, !filters.isEmpty {
            LabeledContent("过滤") {
                Text(verbatim: filters.joined(separator: "\n")).font(.callout.monospaced()).textSelection(.enabled)
            }
        }
    }

    @ViewBuilder
    private var portfolioRows: some View {
        if portfolio.direction != nil {
            LabeledContent("方向") { Text(verbatim: portfolio.directionLabel) }
        }
        if portfolio.weighting != nil {
            Picker("加权", selection: $draft.weighting) {
                Text("等权").tag("equal")
                Text("20日低波").tag("inv_vol20d")
                Text("信号强度").tag("signal_proportional")
            }
        }
        if portfolio.maxPositionWeight != nil {
            Stepper("单票上限：\(QB.pct(draft.maxPositionWeight, digits: 0))",
                    value: $draft.maxPositionWeight, in: 0.01...1, step: 0.05)
        }
        if let allowLeverage = portfolio.allowLeverage {
            LabeledContent("杠杆") { allowLeverage ? Text("允许") : Text("不允许") }
        }
        if let schedule = portfolio.rebalanceConfig?.schedule {
            if let key = schedule.editableBarKey {
                Stepper(key == "n" ? String(localized: "每 \(draft.rebalanceBar) 根调仓")
                        : String(localized: "调仓：第 \(draft.rebalanceBar) 根"),
                        value: $draft.rebalanceBar, in: 1...Int(UInt32.max))
            }
        } else if portfolio.rebalance != nil {
            Picker("调仓频率", selection: $draft.rebalance) {
                Text("每日").tag("daily")
                Text("每周一").tag("weekly_mon")
                Text("每月首日").tag("monthly_first")
            }
        }
        if !draft.base.readOnlySandboxTags.isEmpty {
            LabeledContent("其他规则") {
                FlowLayout {
                    ForEach(draft.base.readOnlySandboxTags, id: \.self) { FactTag(text: $0) }
                }
            }
        }
    }

    @ViewBuilder
    private var executionRows: some View {
        if let market {
            let execution = market.execution.applying(draft.base.executionOverrides)
            LabeledContent("成交") { Text(verbatim: execution.fillTimingLabel).frame(minHeight: 20) }
            LabeledContent("佣金") { Text(verbatim: "\(QB.num(execution.commissionBps)) bp").frame(minHeight: 20) }
            LabeledContent("点差") { Text(verbatim: "\(QB.num(execution.spreadBps)) bp").frame(minHeight: 20) }
            LabeledContent("滑点") {
                HStack {
                    Stepper(
                        "\(QB.num(draft.slippage ?? market.execution.slippageBps, digits: 0)) bp",
                        value: Binding(get: { draft.slippage ?? market.execution.slippageBps }, set: { draft.slippage = $0 }),
                        in: 0...max(50, draft.slippage ?? 0), step: 1
                    )
                    if draft.slippage != nil {
                        Button("恢复预设") { draft.slippage = nil }.buttonStyle(.link)
                    }
                }
            }
            LabeledContent("基准") { Text(verbatim: benchmark ?? market.defaultBenchmark) }
        }
    }

    /// The inherited benchmark, while the new run stays in the same market.
    private var benchmark: String? {
        guard let baseRun, let benchmark = baseRun.benchmark, !benchmark.isEmpty,
              appState.workspace?.universe(baseRun.universeId)?.market == universe?.market else { return nil }
        return benchmark
    }

    /// Start from the selected run, so 新建回测 reads as "change one thing and rerun".
    private func prefill() {
        let run = appState.selectedRun
        draft = BacktestDraft(run: run, factorIds: appState.factors.map(\.id))
        baseRun = draft.parentRunId == nil ? nil : run
        universeId = run?.universeId.flatMap { $0.isEmpty ? nil : $0 }
            ?? appState.effectiveEvalUniverse?.id
        let preferred = run == nil ? appState.primarySource(forMarket: universe?.market) : run?.sourceId
        sourceId = sourceOptions.first(where: { $0.id == preferred })?.id
        if let w = run?.window, w.inSample.count == 2 {
            isStart = w.inSample[0]
            // A run without an out-of-sample part keeps its whole range in sample.
            let hasOOS = w.outOfSample.count == 2 && !w.outOfSample.contains("")
            oosStart = hasOOS ? w.outOfSample[0] : ""
            oosEnd = hasOOS ? w.outOfSample[1] : w.inSample[1]
        }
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
        let end = oosEnd.trimmingCharacters(in: .whitespaces).isEmpty ? dataEnd : oosEnd
        let hasOOS = !oosStart.trimmingCharacters(in: .whitespaces).isEmpty
        guard QB.date(isStart) != nil, let isEnd = hasOOS ? dayBefore(oosStart) : end else {
            errorMsg = String(localized: "日期格式应为 YYYY-MM-DD")
            return
        }
        guard let data = try? JSONEncoder().encode(draft.strategy()),
              let strategy = try? JSONSerialization.jsonObject(with: data) else { return }
        guard let backtest = appState.beginBacktest() else { return }
        defer { appState.endBacktest(backtest) }
        isRunning = true
        defer { isRunning = false }
        let t0 = Date()
        var payload: [String: Any] = [
            "strategy": strategy,
            "universe_id": universeId,
            "source_id": sourceId,
            "window": [
                "in_sample": [isStart, isEnd],
                "out_of_sample": hasOOS ? [oosStart, end] : ["", ""]
            ],
            "cost_sensitivity_bps": [0.0, 5.0, 10.0, 20.0]
        ]
        if let benchmark { payload["benchmark"] = benchmark }
        if let timeframe = baseRun?.timeframe { payload["timeframe"] = timeframe }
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
