import Charts
import SwiftUI

/// Equity point with a parsed date, so Swift Charts gets a real time axis
/// (plotting date *strings* made the axis categorical and scrambled the curve).
private struct DatedEquity: Identifiable {
    let id: Int
    let date: Date
    let label: String
    let equity: Double
    let benchmark: Double
    let drawdown: Double
}

struct OverviewView: View {
    enum SymbolSort: String, CaseIterable, Identifiable {
        case pnl = "按盈亏"
        case count = "按笔数"
        var id: String { rawValue }
    }

    struct SandboxSignal: Identifiable, Equatable {
        var id: String { factorId }
        let factorId: String
        var weight: Double
    }

    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue
    @State private var symbolSort: SymbolSort = .pnl
    @State private var showAllSymbols = false

    // Cache parsed chart points outside body evaluation.
    @State private var cachedBaseKey: String = ""
    @State private var cachedBasePoints: [DatedEquity] = []
    @State private var cachedPreviewPoints: [DatedEquity]?

    // Live Sandbox state
    @State private var sandboxOpen = false
    @State private var sandboxSignals: [SandboxSignal] = []
    @State private var sandboxTopN: Int = 5
    @State private var sandboxWeighting: String = "inv_vol20d"
    @State private var sandboxRebalance: String = "weekly_mon"
    @State private var sandboxSlippage: Double = 5.0
    @State private var sandboxPreview: BacktestPreview?
    @State private var sandboxError: String?
    @State private var isPreviewing = false
    @State private var isSavingSandbox = false
    @State private var previewTask: Task<Void, Never>?
    @State private var previewSessionId = UUID().uuidString
    @State private var previewGen: UInt64 = 0

    var body: some View {
        ScrollView {
            if let run = appState.selectedRun {
                let unsupportedReason = run.spec.flatMap { Self.unsupportedSandboxReason(for: $0) }
                let showPreview = sandboxOpen && unsupportedReason == nil
                let activeSummary = (showPreview ? sandboxPreview?.summary : nil) ?? run
                VStack(alignment: .leading, spacing: 20) {
                    header(run)

                    if sandboxOpen, canSandbox(run) {
                        sandboxPanel(baseRun: run, unsupportedReason: unsupportedReason)
                    }

                    keyNumbers(activeSummary)

                    if !cachedBasePoints.isEmpty {
                        let previewPts = showPreview ? cachedPreviewPoints : nil
                        EquityChartSection(
                            run: activeSummary,
                            timezone: appState.sourceTimezone(activeSummary.sourceId),
                            basePoints: cachedBasePoints,
                            previewPoints: previewPts
                        )
                        detailGrid(run: activeSummary, points: previewPts ?? cachedBasePoints)
                    } else {
                        ProgressView().frame(maxWidth: .infinity).padding(40)
                    }

                    if run.origin?.kind != "equity" {
                        tradedSymbolsPanel(run: run)
                    }
                }
                .padding(24)
                .frame(maxWidth: 1200, alignment: .leading)
                .frame(maxWidth: .infinity)
                .onAppear {
                    refreshCachedBasePoints(for: run)
                }
                .onChange(of: run.runId) { _, _ in
                    showAllSymbols = false
                    refreshCachedBasePoints(for: run)
                    if sandboxOpen, canSandbox(run) {
                        resetSandbox(from: run)
                    } else {
                        sandboxOpen = false
                        clearSandboxPreview()
                    }
                }
                .onChange(of: appState.equityCurves[run.runId]?.count) { _, _ in
                    refreshCachedBasePoints(for: run)
                }
                .onDisappear {
                    clearSandboxPreview()
                }
                .task(id: run.runId) {
                    if appState.equityCurves[run.runId] == nil {
                        await appState.loadEquity(runId: run.runId)
                    }
                    if appState.runSymbols[run.runId] == nil, run.origin?.kind != "equity" {
                        await appState.loadRunSymbols(runId: run.runId)
                    }
                }
            } else {
                ContentUnavailableView {
                    Label("还没有回测结果", systemImage: "play.rectangle")
                }
                .padding(.top, 120)
            }
        }
    }

    // MARK: Header

    private func header(_ run: BacktestRunSummary) -> some View {
        let parentRun = run.parentRunId.flatMap { pid in appState.runs.first(where: { $0.runId == pid }) }
        let childRuns = appState.runs.filter { $0.parentRunId == run.runId }
        let timezone = run.timeframe == "4h" ? appState.sourceTimezone(run.sourceId) : nil

        return VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 12) {
                Text(run.strategyName)
                    .font(.largeTitle.weight(.semibold))
                    .lineLimit(1)
                    .textSelection(.enabled)

                verdictMenu(run)

                Spacer()

                if canSandbox(run) {
                    Toggle(isOn: Binding(
                        get: { sandboxOpen },
                        set: { on in
                            withAnimation(.snappy(duration: 0.2)) {
                                sandboxOpen = on
                                if on {
                                    resetSandbox(from: run)
                                } else {
                                    clearSandboxPreview()
                                }
                            }
                        }
                    )) {
                        Label("调参沙盒", systemImage: "slider.horizontal.3")
                    }
                    .toggleStyle(.button)
                }

                Button {
                    Task {
                        if run.origin?.kind != "equity" {
                            await appState.loadRunSymbols(runId: run.runId)
                        }
                        guard appState.selectedRun?.runId == run.runId else { return }
                        appState.openChartForRun(run)
                    }
                } label: {
                    HStack(spacing: 6) {
                        CandlestickGlyph(size: 14)
                        Text("K 线")
                    }
                }
            }
            HStack(spacing: 8) {
                ScrollView(.horizontal, showsIndicators: false) {
                    HStack(spacing: 8) {
                        if run.universeId != nil { FactTag(text: appState.universeName(run.universeId)) }
                        if run.sourceId != nil { FactTag(text: appState.sourceName(run.sourceId)) }
                        if let tf = run.timeframe, tf != "1d" { FactTag(text: tf) }
                        if let w = run.window {
                            if w.outOfSample.count == 2, !w.outOfSample[0].isEmpty {
                                FactTag(text: "样本内 \(span(w.inSample, timezone: timezone))")
                                FactTag(text: "样本外 \(span(w.outOfSample, timezone: timezone))")
                            } else {
                                FactTag(text: "区间 \(span(w.inSample, timezone: timezone))")
                            }
                        } else if run.snoopingGuard.oosWindow.count == 2, !run.snoopingGuard.oosWindow[0].isEmpty {
                            FactTag(text: "样本外 \(span(run.snoopingGuard.oosWindow, timezone: timezone))")
                        }
                        if let origin = run.origin {
                            FactTag(text: origin.kind == "equity" ? "导入 · 净值" : "导入 · 目标仓位")
                                .help(origin.report ?? origin.path)
                        }
                        if let parent = parentRun {
                            lineageParentChip(run: run, parent: parent)
                        }
                        if !childRuns.isEmpty {
                            lineageChildrenMenu(run: run, children: childRuns)
                        }
                    }
                }
                Text(run.runId)
                    .font(.caption.monospaced())
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
                    .fixedSize(horizontal: true, vertical: false)
                    .textSelection(.enabled)
            }
            if let recipe = recipeTags(run), !recipe.isEmpty {
                HStack(spacing: 8) {
                    ForEach(recipe, id: \.self) { item in
                        FactTag(text: item)
                    }
                }
            }
        }
    }

    private func verdictMenu(_ run: BacktestRunSummary) -> some View {
        Menu {
            Button("结论成立") { Task { await appState.setRunVerdict(runId: run.runId, verdict: "supported") } }
            Button("证据不足") { Task { await appState.setRunVerdict(runId: run.runId, verdict: "insufficient_evidence") } }
            Button("结论不成立") { Task { await appState.setRunVerdict(runId: run.runId, verdict: "unsupported") } }
            Divider()
            Button("未审核") { Task { await appState.setRunVerdict(runId: run.runId, verdict: "unreviewed") } }
        } label: {
            VerdictLabel(verdict: run.verdict)
                .padding(.horizontal, 9)
                .padding(.vertical, 3)
                .background(.fill.quaternary, in: Capsule())
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
        .help(run.verdictReason.isEmpty ? "标记研究结论" : run.verdictReason)
    }

    private func lineageParentChip(run: BacktestRunSummary, parent: BacktestRunSummary) -> some View {
        HStack(spacing: 6) {
            Button {
                appState.selectedRunId = parent.runId
                Task {
                    await appState.loadEquity(runId: parent.runId)
                    await appState.loadRunSymbols(runId: parent.runId)
                }
            } label: {
                HStack(spacing: 4) {
                    Image(systemName: "arrow.turn.up.left")
                        .font(.caption2)
                    Text(parent.strategyName)
                        .lineLimit(1)
                }
            }
            .buttonStyle(.plain)
            .help("跳转至父实验 \(parent.runId)")

            Divider().frame(height: 11)

            Button("对比") {
                Task { await appState.compareRuns([parent.runId, run.runId]) }
            }
            .buttonStyle(.plain)
            .foregroundStyle(Color.accentColor)
        }
        .font(.callout)
        .foregroundStyle(.secondary)
        .padding(.horizontal, 9)
        .padding(.vertical, 3)
        .overlay(Capsule().strokeBorder(.separator))
    }

    private func lineageChildrenMenu(run: BacktestRunSummary, children: [BacktestRunSummary]) -> some View {
        Menu {
            ForEach(children) { child in
                Button("\(child.strategyName) (\(QB.signedPct(child.metrics.outOfSample.cagr, digits: 1)))") {
                    appState.selectedRunId = child.runId
                    Task {
                        await appState.loadEquity(runId: child.runId)
                        await appState.loadRunSymbols(runId: child.runId)
                    }
                }
            }
            Divider()
            Button("与全部衍生实验对比") {
                Task { await appState.compareRuns([run.runId] + children.map(\.runId)) }
            }
        } label: {
            Text("衍生 \(children.count)")
                .font(.callout.monospacedDigit())
                .foregroundStyle(.secondary)
                .padding(.horizontal, 9)
                .padding(.vertical, 3)
                .overlay(Capsule().strokeBorder(.separator))
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
    }

    private func recipeTags(_ run: BacktestRunSummary) -> [String]? {
        guard run.origin == nil, let spec = run.spec else { return nil }
        var tags: [String] = []
        if !spec.signals.isEmpty {
            let weights = Set(spec.signals.map { QB.num($0.weight, digits: 2) })
            let sigText = spec.signals.map { sw in
                let fname = appState.factors.first(where: { $0.id == sw.factorId })?.name ?? sw.factorId
                return weights.count == 1 ? fname : "\(fname) ×\(QB.num(sw.weight, digits: 2))"
            }.joined(separator: " + ")
            tags.append(sigText)
        }
        let p = spec.portfolio
        tags.append("\(p.directionLabel) · \(p.selection?.label ?? "—") · \(p.weightingLabel) · \(p.rebalanceLabel)")
        if let exec = run.execution {
            tags.append(exec.summaryLabel)
        }
        return tags
    }

    private func span(_ w: [String], timezone: String?) -> String {
        let labels = timezone.map { zone in w.map { QB.formatBarTime($0, timezone: zone) } } ?? w
        return labels.joined(separator: " – ")
    }

    private func keyNumbers(_ run: BacktestRunSummary) -> some View {
        let oos = run.metrics.outOfSample
        let inSample = run.metrics.inSample
        let benchOos = run.metrics.benchmarkOos
        let excess = oos.cagr - benchOos.cagr
        let bench = run.benchmark.flatMap { $0.isEmpty ? nil : $0 }.map { $0.split(separator: ":").last.map(String.init) ?? $0 } ?? "基准"
        let equityOnly = run.origin?.kind == "equity"

        return LazyVGrid(columns: [GridItem(.adaptive(minimum: 150), spacing: 10)], spacing: 10) {
            MetricTile(label: "样本外年化", value: QB.signedPct(oos.cagr), color: QB.signColor(oos.cagr))
            MetricTile(label: "\(bench) 同期", value: QB.signedPct(benchOos.cagr))
            MetricTile(label: "样本外超额", value: QB.signedPct(excess), color: QB.signColor(excess))
            MetricTile(label: "样本内年化", value: QB.signedPct(inSample.cagr), color: QB.signColor(inSample.cagr))
            MetricTile(label: "样本外夏普", value: QB.num(oos.sharpe))
            MetricTile(label: "样本外索提诺", value: QB.num(oos.sortino))
            MetricTile(label: "样本外卡玛", value: QB.num(oos.calmar))
            MetricTile(label: "样本外年化波动", value: QB.pct(oos.annualVol, digits: 1))
            MetricTile(label: "最大回撤", value: QB.pct(run.metrics.full.maxDd), color: QB.loss)
            MetricTile(label: "年化换手", value: equityOnly ? "—" : String(format: "%.1f×", run.metrics.full.turnoverAnnual))
            MetricTile(label: "胜率", value: equityOnly ? "—" : QB.pct(run.metrics.full.winRate, digits: 1))
            MetricTile(label: "交易次数", value: equityOnly ? "—" : "\(run.metrics.full.tradeCount)")
        }
    }

    // MARK: Live Sandbox

    private func canSandbox(_ run: BacktestRunSummary) -> Bool {
        run.origin == nil && !(run.spec?.signals.isEmpty ?? true) && run.window != nil
    }

    private func advancePreviewGeneration() -> UInt64 {
        previewTask?.cancel()
        previewTask = nil
        previewGen &+= 1
        return previewGen
    }

    private func clearSandboxPreview() {
        _ = advancePreviewGeneration()
        isPreviewing = false
        sandboxPreview = nil
        cachedPreviewPoints = nil
        sandboxError = nil
    }

    private func resetSandbox(from run: BacktestRunSummary) {
        clearSandboxPreview()
        guard let spec = run.spec,
              let selection = spec.portfolio.selection,
              let weighting = spec.portfolio.weighting,
              let rebalance = spec.portfolio.rebalance else { return }
        sandboxSignals = spec.signals.map { SandboxSignal(factorId: $0.factorId, weight: $0.weight) }
        sandboxTopN = max(1, selection.n ?? 5)
        sandboxWeighting = weighting
        sandboxRebalance = rebalance
        sandboxSlippage = run.execution?.slippageBps ?? 5.0
    }

    private static func unsupportedSandboxReason(for spec: StrategySpecSummary) -> String? {
        let portfolio = spec.portfolio
        guard spec.specVersion != 2, let selection = portfolio.selection,
              portfolio.direction != nil, portfolio.weighting != nil, portfolio.rebalance != nil else {
            return "暂不支持 v2 策略沙盒"
        }
        if let schedule = portfolio.rebalanceConfig?.schedule {
            switch schedule.type {
            case "every_n_bars" where schedule.n != nil,
                 "calendar" where schedule.period != nil && schedule.nthBar != nil:
                break
            default:
                return "暂不支持调仓规则：\(schedule.type)"
            }
        }
        switch selection.type {
        case "top_n", "top_pct", "threshold":
            return nil
        case "top_n_buffer":
            return selection.entryN != nil && selection.keepN != nil ? nil : "top_n_buffer 缺少参数"
        default:
            return "暂不支持选股规则：\(selection.type)"
        }
    }

    private func sandboxPanel(baseRun: BacktestRunSummary, unsupportedReason: String?) -> some View {
        let unusedFactors = appState.factors.filter { f in !sandboxSignals.contains(where: { $0.factorId == f.id }) }
        let hasChanges = sandboxPreview != nil && unsupportedReason == nil
        let summary = sandboxPreview?.summary
        let market = appState.workspace?.universe(summary?.universeId)?.market
        let saveSource = appState.backtestSource(summary?.sourceId, market: market)

        return Panel(title: "调参沙盒", detail: hasChanges ? "实时预览中（未落库）" : nil) {
            HStack(spacing: 8) {
                if unsupportedReason == nil && isPreviewing {
                    ProgressView().controlSize(.small)
                }
                if hasChanges {
                    Button("重置") {
                        resetSandbox(from: baseRun)
                    }
                    .controlSize(.small)

                    Button(isSavingSandbox ? "保存中…" : "保存为新运行") {
                        Task { await commitSandbox(baseRun: baseRun) }
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(isSavingSandbox || isPreviewing || saveSource?.isActive != true)
                }
            }
        } content: {
            if let unsupportedReason {
                FactTag(text: unsupportedReason)
            } else {
                VStack(alignment: .leading, spacing: 14) {
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach($sandboxSignals) { $sig in
                            let fname = appState.factors.first(where: { $0.id == sig.factorId })?.name ?? sig.factorId
                            HStack(spacing: 12) {
                                Text(fname)
                                    .font(.callout.weight(.medium))
                                    .lineLimit(1)
                                    .frame(width: 200, alignment: .leading)
                                Slider(value: $sig.weight, in: -1.0...1.0, step: 0.05)
                                    .onChange(of: sig.weight) { _, _ in schedulePreview(baseRun: baseRun) }
                                Text(String(format: "%+.2f", sig.weight))
                                    .font(.callout.monospacedDigit())
                                    .foregroundStyle(.secondary)
                                    .frame(width: 52, alignment: .trailing)
                                if sandboxSignals.count > 1 {
                                    Button {
                                        sandboxSignals.removeAll { $0.factorId == sig.factorId }
                                        schedulePreview(baseRun: baseRun)
                                    } label: {
                                        Image(systemName: "xmark")
                                            .font(.caption2.weight(.bold))
                                            .foregroundStyle(.secondary)
                                            .frame(width: 18, height: 18)
                                    }
                                    .buttonStyle(.plain)
                                }
                            }
                        }

                        if !unusedFactors.isEmpty {
                            Menu {
                                ForEach(unusedFactors) { f in
                                    Button(f.name) {
                                        sandboxSignals.append(SandboxSignal(factorId: f.id, weight: 0.5))
                                        schedulePreview(baseRun: baseRun)
                                    }
                                }
                            } label: {
                                Label("叠加因子", systemImage: "plus")
                                    .font(.caption)
                            }
                            .menuStyle(.borderlessButton)
                            .fixedSize()
                        }
                    }

                    Divider()

                    sandboxControls(baseRun: baseRun)

                    if let sandboxError = sandboxError ?? saveSource?.statusDetail {
                        Text(sandboxError)
                            .font(.caption)
                            .foregroundStyle(QB.statusError)
                    }
                }
            }
        }
    }

    private func sandboxControls(baseRun: BacktestRunSummary) -> some View {
        let selection = Group {
            if baseRun.spec?.portfolio.selection?.type == "top_n" {
                Stepper("Top \(sandboxTopN)", value: $sandboxTopN, in: 1...50)
                    .font(.callout.monospacedDigit())
                    .fixedSize()
                    .onChange(of: sandboxTopN) { _, _ in schedulePreview(baseRun: baseRun) }
            }
        }

        let weighting = Picker("加权", selection: $sandboxWeighting) {
            Text("等权").tag("equal")
            Text("20日低波").tag("inv_vol20d")
            Text("信号强度").tag("signal_proportional")
        }
        .fixedSize()
        .onChange(of: sandboxWeighting) { _, _ in schedulePreview(baseRun: baseRun) }

        let rebalance = Group {
            if baseRun.spec?.portfolio.rebalanceConfig == nil {
                Picker("调仓", selection: $sandboxRebalance) {
                    Text("每日").tag("daily")
                    Text("每周一").tag("weekly_mon")
                    Text("每月首日").tag("monthly_first")
                }
                .pickerStyle(.segmented)
                .fixedSize()
                .onChange(of: sandboxRebalance) { _, _ in schedulePreview(baseRun: baseRun) }
            }
        }

        let slippage = HStack(spacing: 8) {
            Text("滑点")
                .font(.callout)
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .fixedSize(horizontal: true, vertical: false)
            Slider(value: $sandboxSlippage, in: 0...30, step: 1)
                .frame(width: 110)
                .onChange(of: sandboxSlippage) { _, _ in schedulePreview(baseRun: baseRun) }
            Text("\(Int(sandboxSlippage)) bp")
                .font(.callout.monospacedDigit())
                .lineLimit(1)
                .fixedSize(horizontal: true, vertical: false)
                .frame(width: 44, alignment: .trailing)
        }

        return ViewThatFits(in: .horizontal) {
            HStack(spacing: 20) {
                selection
                weighting
                rebalance
                slippage
            }
            VStack(alignment: .leading, spacing: 8) {
                HStack(spacing: 20) {
                    selection
                    weighting
                }
                HStack(spacing: 20) {
                    rebalance
                    slippage
                }
            }
        }
    }

    private func buildSandboxPayload(baseRun: BacktestRunSummary, forCommit: Bool) -> [String: Any]? {
        guard let spec = baseRun.spec, let w = baseRun.window,
              Self.unsupportedSandboxReason(for: spec) == nil,
              let selection = spec.portfolio.selection, let direction = spec.portfolio.direction,
              let rebalance = spec.portfolio.rebalance else { return nil }
        let activeSignals = sandboxSignals.filter { abs($0.weight) > 1e-6 }
        guard !activeSignals.isEmpty else { return nil }

        let selectionDict: [String: Any]
        switch selection.type {
        case "top_n":
            selectionDict = ["type": "top_n", "n": sandboxTopN]
        case "top_n_buffer":
            guard let entryN = selection.entryN, let keepN = selection.keepN else { return nil }
            selectionDict = ["type": "top_n_buffer", "entry_n": entryN, "keep_n": keepN]
        case "top_pct":
            selectionDict = ["type": "top_pct", "pct": selection.pct ?? 0.2]
        case "threshold":
            selectionDict = ["type": "threshold", "min_score": selection.minScore ?? 0.0]
        default:
            return nil
        }

        let label = selection.type == "top_n" ? "Top \(sandboxTopN)" : selection.label
        let note = "沙盒调参 · \(label) · \(Int(sandboxSlippage))bp"
        let stratName = forCommit ? "\(baseRun.strategyName) (调参)" : baseRun.strategyName
        var portfolioDict: [String: Any] = [
            "direction": direction,
            "selection": selectionDict,
            "weighting": sandboxWeighting,
            "rebalance": spec.portfolio.rebalanceConfig == nil ? sandboxRebalance : rebalance,
            "max_position_weight": spec.portfolio.maxPositionWeight ?? 0.35,
            "allow_leverage": spec.portfolio.allowLeverage ?? false
        ]
        if let filters = spec.portfolio.filters, !filters.isEmpty {
            portfolioDict["filters"] = filters
        }
        if let config = spec.portfolio.rebalanceConfig {
            guard let data = try? JSONEncoder().encode(config),
                  let encoded = try? JSONSerialization.jsonObject(with: data) else { return nil }
            portfolioDict["rebalance_config"] = encoded
        }

        var payload: [String: Any] = [
            "strategy": [
                "id": spec.id,
                "name": stratName,
                "parent_run_id": baseRun.runId,
                "change_note": note,
                "signals": activeSignals.map { ["factor_id": $0.factorId, "weight": $0.weight] },
                "portfolio": portfolioDict,
                "execution_overrides": [
                    "slippage_bps": sandboxSlippage
                ],
                "created_by": "human:sandbox"
            ] as [String: Any],
            "window": [
                "in_sample": w.inSample,
                "out_of_sample": w.outOfSample
            ],
            "cost_sensitivity_bps": [0.0, 5.0, 10.0, 20.0]
        ]
        if let uid = baseRun.universeId, !uid.isEmpty { payload["universe_id"] = uid }
        if let sid = baseRun.sourceId, !sid.isEmpty { payload["source_id"] = sid }
        if let bench = baseRun.benchmark, !bench.isEmpty { payload["benchmark"] = bench }
        return payload
    }

    private func schedulePreview(baseRun: BacktestRunSummary) {
        if let spec = baseRun.spec,
           Self.unsupportedSandboxReason(for: spec) != nil {
            clearSandboxPreview()
            return
        }

        let gen = advancePreviewGeneration()
        let sessionId = previewSessionId
        guard let payload = buildSandboxPayload(baseRun: baseRun, forCommit: false) else {
            isPreviewing = false
            sandboxError = "至少保留一个非零权重因子"
            return
        }
        sandboxError = nil
        previewTask = Task { @MainActor in
            guard let backtest = appState.beginBacktest() else { return }
            defer { appState.endBacktest(backtest) }
            try? await Task.sleep(for: .milliseconds(150))
            guard isCurrentPreview(gen, runId: baseRun.runId) else { return }
            isPreviewing = true
            defer {
                if previewGen == gen { isPreviewing = false }
            }
            do {
                let res = try await appState.client.previewBacktest(
                    payload: payload, sessionId: sessionId, generation: gen
                )
                guard isCurrentPreview(gen, runId: baseRun.runId) else { return }
                sandboxPreview = res
                cachedPreviewPoints = Self.dated(res.equityCurve, timeframe: res.summary.timeframe)
            } catch {
                guard isCurrentPreview(gen, runId: baseRun.runId), !(error is CancellationError) else { return }
                let failure = error as NSError
                if failure.domain == NSURLErrorDomain && failure.code == URLError.Code.cancelled.rawValue { return }
                if failure.domain == "QuantBenchEngine" && failure.code == 409 { return }
                sandboxError = error.localizedDescription
            }
        }
    }

    private func isCurrentPreview(_ generation: UInt64, runId: String) -> Bool {
        !Task.isCancelled && previewGen == generation && sandboxOpen && appState.selectedRun?.runId == runId
    }

    private func commitSandbox(baseRun: BacktestRunSummary) async {
        let generation = previewGen
        guard !isSavingSandbox, !isPreviewing, isCurrentPreview(generation, runId: baseRun.runId),
              let sourceId = sandboxPreview?.summary.sourceId, !sourceId.isEmpty,
              var payload = buildSandboxPayload(baseRun: baseRun, forCommit: true) else { return }
        if let requestedSource = payload["source_id"] as? String {
            guard requestedSource == sourceId else { return }
        } else {
            payload["source_id"] = sourceId
        }
        let market = appState.workspace?.universe(sandboxPreview?.summary.universeId)?.market
        guard let backtest = appState.beginBacktest() else { return }
        defer { appState.endBacktest(backtest) }
        isSavingSandbox = true
        defer { isSavingSandbox = false }
        do {
            let active = try await appState.recheckBacktestSource(sourceId, market: market)
            guard isCurrentPreview(generation, runId: baseRun.runId) else { return }
            guard active else {
                sandboxError = appState.backtestSource(sourceId, market: market)?.statusDetail
                return
            }
            let saved = try await appState.client.runBacktest(payload: payload)
            if let runs = try? await appState.client.fetchRuns() {
                appState.runs = runs
            }
            sandboxOpen = false
            clearSandboxPreview()
            appState.selectedRunId = saved.runId
            await appState.loadEquity(runId: saved.runId)
            await appState.loadRunSymbols(runId: saved.runId)
            appState.statusBanner = "已保存沙盒派生运行"
        } catch {
            guard isCurrentPreview(generation, runId: baseRun.runId) else { return }
            sandboxError = error.localizedDescription
        }
    }

    private func refreshCachedBasePoints(for run: BacktestRunSummary) {
        guard let raw = appState.equityCurves[run.runId], !raw.isEmpty else {
            cachedBaseKey = ""
            cachedBasePoints = []
            return
        }
        let key = "\(run.runId)|\(raw.count)|\(raw.last?.date ?? "")"
        guard key != cachedBaseKey else { return }
        cachedBaseKey = key
        cachedBasePoints = Self.dated(raw, timeframe: run.timeframe)
    }

    // MARK: Detail grid

    private func detailGrid(run: BacktestRunSummary, points: [DatedEquity]) -> some View {
        Grid(horizontalSpacing: 14, verticalSpacing: 14) {
            GridRow {
                Panel(title: "回撤") {
                    Chart(points) { p in
                        AreaMark(x: .value("日期", p.date), y: .value("回撤", p.drawdown))
                            .foregroundStyle(QB.loss.opacity(0.25))
                        LineMark(x: .value("日期", p.date), y: .value("回撤", p.drawdown))
                            .foregroundStyle(QB.loss)
                            .lineStyle(StrokeStyle(lineWidth: 1.2))
                    }
                    .chartXAxis(.hidden)
                    .chartYAxis {
                        AxisMarks(position: .trailing, values: .automatic(desiredCount: 3)) { v in
                            AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                            AxisValueLabel {
                                if let d = v.as(Double.self) { Text(QB.pct(d, digits: 0)) }
                            }
                        }
                    }
                    .frame(height: 120)
                }
                .gridCellColumns(2)
            }

            GridRow {
                Panel(title: "成本 → 样本外年化") {
                    if run.costSensitivity.isEmpty {
                        Text("—")
                            .font(.title3)
                            .foregroundStyle(.secondary)
                    } else {
                        costTable(run)
                    }
                }
                .frame(maxHeight: .infinity, alignment: .top)

                Panel(title: "逐年超额") {
                    let rows = Array(run.yearlyReturns.suffix(8))
                    Chart(rows) { row in
                        BarMark(x: .value("年份", String(row.year)), y: .value("超额", row.excessReturn))
                            .foregroundStyle(QB.signColor(row.excessReturn))
                            .cornerRadius(3)
                    }
                    .chartYAxis {
                        AxisMarks(position: .trailing, values: .automatic(desiredCount: 4)) { v in
                            AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                            AxisValueLabel {
                                if let d = v.as(Double.self) { Text(QB.pct(d, digits: 0)) }
                            }
                        }
                    }
                    .frame(height: 130)
                }
            }
        }
    }

    private func costTable(_ run: BacktestRunSummary) -> some View {
        let maxAbs = max(0.01, run.costSensitivity.map { abs($0.oosCagr) }.max() ?? 0.01)
        return Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 8) {
            GridRow {
                Text("成本").gridColumnAlignment(.leading)
                Text("")
                Text("年化").gridColumnAlignment(.trailing)
                Text("夏普").gridColumnAlignment(.trailing)
            }
            .font(.caption)
            .foregroundStyle(.secondary)

            ForEach(run.costSensitivity) { pt in
                GridRow {
                    Text("\(Int(pt.totalBps)) bp")
                        .foregroundStyle(.secondary)
                    GeometryReader { geo in
                        Capsule()
                            .fill(QB.signColor(pt.oosCagr).opacity(0.7))
                            .frame(width: max(3, geo.size.width * abs(pt.oosCagr) / maxAbs), height: 6)
                            .frame(maxHeight: .infinity)
                    }
                    .frame(height: 12)
                    Text(QB.signedPct(pt.oosCagr))
                        .foregroundStyle(QB.signColor(pt.oosCagr))
                    Text(QB.num(pt.oosSharpe))
                        .foregroundStyle(.secondary)
                }
                .font(.callout.monospacedDigit())
            }
        }
    }

    // MARK: Traded Instruments Breakdown

    private func tradedSymbolsPanel(run: BacktestRunSummary) -> some View {
        let summaries = appState.runSymbols[run.runId]
        let pnlRows = summaries ?? []
        let rows = symbolSort == .pnl ? pnlRows : RunSymbolSummary.orderedByTradeCount(pnlRows)
        let totalTrades = rows.reduce(0) { $0 + $1.tradeCount }
        let maxAbsPnl = max(0.01, rows.compactMap { $0.cumRealizedPnl.map(abs) }.max() ?? 0.01)
        let displayedRows = showAllSymbols || rows.count <= 30 ? rows : Array(rows.prefix(30))

        return Panel(
            title: "交易标的明细",
            detail: summaries == nil ? nil : "\(rows.count) 只标的 · \(totalTrades) 笔交易"
        ) {
            if rows.count > 1 {
                Picker("排序", selection: $symbolSort) {
                    ForEach(SymbolSort.allCases) { s in
                        Text(s.rawValue).tag(s)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }
        } content: {
            if summaries == nil {
                ProgressView()
                    .controlSize(.small)
                    .frame(maxWidth: .infinity)
                    .padding(.vertical, 16)
            } else if rows.isEmpty {
                Text("—")
                    .font(.title3)
                    .foregroundStyle(.secondary)
            } else {
                LazyVStack(spacing: 2) {
                    HStack(spacing: 12) {
                        Text("标的").frame(width: 150, alignment: .leading)
                        Text("交易").frame(width: 68, alignment: .trailing)
                        Text("胜率").frame(width: 64, alignment: .trailing)
                        Spacer()
                        Text("累计盈亏").frame(width: 92, alignment: .trailing)
                        Color.clear.frame(width: 18, height: 1)
                    }
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 10)
                    .padding(.bottom, 4)

                    ForEach(displayedRows) { row in
                        TradedSymbolRow(row: row, maxAbsPnl: maxAbsPnl) {
                            appState.openChartForRun(run, symbol: row.symbol)
                        }
                    }

                    if !showAllSymbols, rows.count > 30 {
                        Button("展开全部 \(rows.count) 只标的") {
                            showAllSymbols = true
                        }
                        .buttonStyle(.borderless)
                        .font(.callout)
                        .padding(.top, 8)
                    }
                }
            }
        }
    }

    // MARK: Helpers

    private static func dated(_ raw: [EquityPoint], timeframe: String?) -> [DatedEquity] {
        let step = timeframe == "4h" ? 1 : max(1, raw.count / 500)
        var out: [DatedEquity] = []
        out.reserveCapacity(raw.count / step + 1)
        var i = 0
        while i < raw.count {
            let p = raw[i]
            if let d = QB.date(p.date) {
                out.append(DatedEquity(id: i, date: d, label: p.date, equity: p.equity, benchmark: p.benchmarkEquity, drawdown: p.drawdown))
            }
            i += step
        }
        if let last = raw.last, out.last?.label != last.date, let d = QB.date(last.date) {
            out.append(DatedEquity(id: raw.count - 1, date: d, label: last.date, equity: last.equity, benchmark: last.benchmarkEquity, drawdown: last.drawdown))
        }
        return out
    }

    fileprivate static func nearest(_ pts: [DatedEquity], to d: Date) -> DatedEquity? {
        guard !pts.isEmpty else { return nil }
        var lo = 0, hi = pts.count - 1
        while lo < hi {
            let mid = (lo + hi) / 2
            if pts[mid].date < d { lo = mid + 1 } else { hi = mid }
        }
        if lo > 0, abs(pts[lo - 1].date.timeIntervalSince(d)) < abs(pts[lo].date.timeIntervalSince(d)) {
            return pts[lo - 1]
        }
        return pts[lo]
    }
}

/// Isolated equity chart card: hover state lives here and draws its crosshair in `.chartOverlay`
/// so 120Hz cursor movement never rebuilds `Chart` marks or invalidates `OverviewView`.
private struct EquityChartSection: View {
    let run: BacktestRunSummary
    let timezone: String
    let basePoints: [DatedEquity]
    let previewPoints: [DatedEquity]?
    @State private var hovered: DatedEquity?

    private var activePoints: [DatedEquity] { previewPoints ?? basePoints }

    var body: some View {
        let pts = activePoints
        let oosStart: Date? = {
            let first = run.snoopingGuard.oosWindow.first ?? ""
            return first.isEmpty ? nil : QB.date(first)
        }()
        let lastDate = pts.last?.date
        let shown = hovered ?? pts.last

        Panel(
            title: "净值曲线",
            detail: shown.map { point in
                let label = run.timeframe == "4h" ? QB.formatBarTime(point.label, timezone: timezone) : point.label
                return "\(label)  策略 \(QB.num(point.equity))  基准 \(QB.num(point.benchmark))"
            }
        ) {
            HStack(spacing: 14) {
                if previewPoints != nil {
                    LegendItem(label: "沙盒预览", color: QB.strategy)
                    LegendItem(label: "原方案", color: QB.strategy.opacity(0.42), dashed: true)
                } else {
                    LegendItem(label: "策略", color: QB.strategy)
                }
                LegendItem(label: "基准", color: QB.benchmark, dashed: true)
                if oosStart != nil, run.window?.outOfSample.first?.isEmpty == false {
                    HStack(spacing: 5) {
                        RoundedRectangle(cornerRadius: 2).fill(.primary.opacity(0.10)).frame(width: 12, height: 10)
                        Text("样本外区间").font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
        } content: {
            Chart {
                if let oosStart, let lastDate, run.window?.outOfSample.first?.isEmpty == false {
                    RectangleMark(
                        xStart: .value("开始", oosStart),
                        xEnd: .value("结束", lastDate)
                    )
                    .foregroundStyle(.primary.opacity(0.06))
                }

                ForEach(pts) { p in
                    LineMark(x: .value("日期", p.date), y: .value("净值", p.benchmark), series: .value("系列", "基准"))
                        .foregroundStyle(QB.benchmark.opacity(0.7))
                        .lineStyle(StrokeStyle(lineWidth: 1.2, dash: [4, 3]))
                }

                if previewPoints != nil {
                    ForEach(basePoints) { p in
                        LineMark(x: .value("日期", p.date), y: .value("净值", p.equity), series: .value("系列", "原方案"))
                            .foregroundStyle(QB.strategy.opacity(0.38))
                            .lineStyle(StrokeStyle(lineWidth: 1.3, dash: [3, 3]))
                    }
                }

                ForEach(pts) { p in
                    LineMark(x: .value("日期", p.date), y: .value("净值", p.equity), series: .value("系列", "策略"))
                        .foregroundStyle(QB.strategy)
                        .lineStyle(StrokeStyle(lineWidth: 2))
                }
            }
            .chartXAxis {
                AxisMarks(values: .stride(by: .year)) { _ in
                    AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                    AxisValueLabel(format: .dateTime.year())
                }
            }
            .chartYAxis {
                AxisMarks(position: .trailing) { v in
                    AxisGridLine().foregroundStyle(.primary.opacity(0.06))
                    AxisValueLabel {
                        if let d = v.as(Double.self) { Text(String(format: "%.1f×", d)) }
                    }
                }
            }
            .chartOverlay { proxy in
                GeometryReader { geo in
                    let plotFrame = proxy.plotFrame.map { geo[$0] } ?? .zero
                    ZStack(alignment: .topLeading) {
                        Rectangle()
                            .fill(.clear)
                            .contentShape(Rectangle())
                            .onContinuousHover { phase in
                                switch phase {
                                case .active(let loc):
                                    let relX = loc.x - plotFrame.origin.x
                                    if let d: Date = proxy.value(atX: relX) {
                                        let hit = OverviewView.nearest(pts, to: d)
                                        if hit?.id != hovered?.id {
                                            hovered = hit
                                        }
                                    }
                                case .ended:
                                    if hovered != nil { hovered = nil }
                                }
                            }

                        if let h = hovered,
                           let px = proxy.position(forX: h.date),
                           let py = proxy.position(forY: h.equity) {
                            let x = plotFrame.origin.x + px
                            let y = plotFrame.origin.y + py
                            Path { path in
                                path.move(to: CGPoint(x: x, y: plotFrame.minY))
                                path.addLine(to: CGPoint(x: x, y: plotFrame.maxY))
                            }
                            .stroke(Color.primary.opacity(0.24), lineWidth: 1)
                            .allowsHitTesting(false)

                            Circle()
                                .fill(QB.strategy)
                                .frame(width: 7, height: 7)
                                .position(x: x, y: y)
                                .allowsHitTesting(false)
                        }
                    }
                }
            }
            .frame(height: 280)
        }
    }
}

/// Self-contained symbol row so hovering rows never invalidates `OverviewView`, and without `GeometryReader` layout passes.
private struct TradedSymbolRow: View {
    let row: RunSymbolSummary
    let maxAbsPnl: Double
    let action: () -> Void
    @State private var isHovered = false

    private static let barMaxWidth: CGFloat = 160

    var body: some View {
        Button(action: action) {
            HStack(spacing: 12) {
                HStack(spacing: 6) {
                    Text(row.symbol)
                        .font(.callout.monospaced().weight(.medium))
                        .lineLimit(1)
                    if abs(row.endingWeight) > 1e-4 {
                        Text(String(format: "%.0f%%", row.endingWeight * 100))
                            .font(.caption2.monospacedDigit())
                            .foregroundStyle(.secondary)
                            .padding(.horizontal, 5)
                            .padding(.vertical, 1)
                            .background(.fill.tertiary, in: Capsule())
                    }
                }
                .frame(width: 150, alignment: .leading)

                Text("\(row.tradeCount) 笔")
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .frame(width: 68, alignment: .trailing)

                Text(row.winRate.map { QB.pct($0, digits: 0) } ?? "—")
                    .font(.callout.monospacedDigit())
                    .foregroundStyle(.secondary)
                    .frame(width: 64, alignment: .trailing)

                Spacer(minLength: 8)

                if let pnl = row.cumRealizedPnl {
                    let barW = max(4, Self.barMaxWidth * CGFloat(min(1, abs(pnl) / maxAbsPnl)))
                    ZStack(alignment: pnl >= 0 ? .leading : .trailing) {
                        Color.clear.frame(width: Self.barMaxWidth, height: 6)
                        Capsule()
                            .fill(QB.signColor(pnl).opacity(0.68))
                            .frame(width: barW, height: 6)
                    }
                } else {
                    Color.clear.frame(width: Self.barMaxWidth, height: 6)
                }

                if let pnl = row.cumRealizedPnl {
                    Text(QB.signedPct(pnl))
                        .font(.callout.monospacedDigit().weight(.medium))
                        .foregroundStyle(QB.signColor(pnl))
                        .frame(width: 92, alignment: .trailing)
                } else {
                    Text("持仓中")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .frame(width: 92, alignment: .trailing)
                }

                CandlestickGlyph(size: 13)
                    .foregroundStyle(isHovered ? Color.accentColor : Color.secondary.opacity(0.5))
                    .frame(width: 18)
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 6)
            .background(
                RoundedRectangle(cornerRadius: 8, style: .continuous)
                    .fill(isHovered ? AnyShapeStyle(.fill.quaternary) : AnyShapeStyle(.clear))
            )
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { isHovered = $0 }
    }
}
