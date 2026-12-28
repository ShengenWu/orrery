import SwiftUI

private struct DatedEquity {
    let date: Date
    let label: String
    let equity: Double
    let benchmark: Double
    let drawdown: Double
}

private struct StrategyCharts {
    let runId: String
    let equity: NativeChartModel
    let drawdown: NativeChartModel
    let yearlyExcess: NativeChartModel
    let lastPoint: DatedEquity?
}

struct OverviewView: View {
    static let sandboxWeightRange = -1.0...1.0
    static let sandboxWeightStep = 0.05

    enum SymbolSort: String, CaseIterable, Identifiable {
        case pnl = "按盈亏"
        case count = "按笔数"

        var label: String {
            switch self {
            case .pnl: return String(localized: "按盈亏")
            case .count: return String(localized: "按笔数")
            }
        }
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

    @State private var dsrReport: RunDsr?
    @State private var cachedCharts: StrategyCharts?

    // Live Sandbox state
    @State private var sandboxOpen = false
    @State private var sandboxSignals: [SandboxSignal] = []
    @State private var sandboxTopN: Int = 5
    @State private var sandboxShortTopN: Int = 5
    @State private var sandboxWeighting: String = "inv_vol20d"
    @State private var sandboxRebalance: String = "weekly_mon"
    @State private var sandboxRebalanceBar: Int = 1
    @State private var sandboxSlippage: Double = 5.0
    @State private var sandboxPreview: BacktestPreview?
    @State private var sandboxError: String?
    @State private var isSingleRowSandbox = false
    @State private var isPreviewing = false
    @State private var isSavingSandbox = false
    @State private var previewTask: Task<Void, Never>?
    @State private var previewSessionId = UUID().uuidString
    @State private var previewGen: UInt64 = 0

    // The widest localized row measured 1102 pt with two rank steppers (217 pt with
    // their gap), weighting (209), segmented rebalance (392), slippage (224),
    // and three 20 pt gaps between groups. Round up to leave room for text variation.
    private static let singleRowSandboxMinimumWidth: CGFloat = 1120

    var body: some View {
        ScrollView {
            if let run = appState.selectedRun {
                let preview = sandboxOpen && canPreviewSandbox(run) ? sandboxPreview : nil
                let activeSummary = preview?.summary ?? run
                let chartInput = ChartInput(runId: run.runId, base: appState.equityCurves[run.runId] ?? [],
                                            preview: preview?.equityCurve, yearlyReturns: activeSummary.yearlyReturns,
                                            oosStart: Self.oosStart(activeSummary), priceColorRaw: priceColorRaw,
                                            barTimeStyle: .init(timeframe: activeSummary.timeframe,
                                                                timezone: appState.sourceTimezone(activeSummary.sourceId)))
                VStack(alignment: .leading, spacing: 20) {
                    header(run)

                    if sandboxOpen, canSandbox(run) {
                        sandboxPanel(baseRun: run)
                    }

                    keyNumbers(activeSummary, saved: run)
                    SegmentLimitations(reasons: activeSummary.executionAssumptions?.known_limitations ?? [])
                    if let lastPoint = (chartInput.preview ?? chartInput.base).last { accountNumbers(lastPoint) }

                    if let charts = cachedCharts, charts.runId == run.runId {
                        EquityChartSection(
                            run: activeSummary,
                            timezone: appState.sourceTimezone(activeSummary.sourceId),
                            charts: charts,
                            isPreview: preview != nil
                        )
                        detailGrid(run: activeSummary, charts: charts)
                    } else {
                        ProgressView().frame(maxWidth: .infinity).padding(40)
                    }

                    if run.origin?.kind != "equity" {
                        tradedSymbolsPanel(run: run)
                    }
                    archive(run)
                }
                .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.detailBody] = $1 }
                .padding(24)
                .frame(maxWidth: 1200, alignment: .leading)
                .frame(maxWidth: .infinity)
                .onChange(of: run.runId) { _, _ in
                    showAllSymbols = false
                    if sandboxOpen, canSandbox(run) {
                        resetSandbox(from: run)
                    } else {
                        sandboxOpen = false
                        clearSandboxPreview()
                    }
                }
                .onChange(of: chartInput, initial: true) { _, input in
                    cachedCharts = Self.makeCharts(input)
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
        return VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .center, spacing: 12) {
                Text(verbatim: run.strategyName)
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
                StrategyExportButton(
                    run: run,
                    isPreview: { sandboxOpen && (sandboxPreview != nil || (previewTask != nil && sandboxError == nil)) }
                )
                LabelArchiveButton(key: run.labelKey)
            }
            HStack(spacing: 8) {
                if CreatorBadge.displayName(run.createdBy) != nil {
                    CreatorBadge(creator: run.createdBy, style: .detail)
                    Text("创建")
                }
                Text(verbatim: [run.universeId.map { appState.universeName($0) }, sample(run, full: false)]
                    .compactMap { $0 }.joined(separator: "  "))
                    .lineLimit(1).truncationMode(.tail).layoutPriority(1)
                Spacer(minLength: 0)
                Text(verbatim: run.runId)
                    .font(.caption.monospaced())
                    .foregroundStyle(.tertiary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                    .textSelection(.enabled)
            }
            .font(.callout)
            .foregroundStyle(.secondary)

            LabelEditor(key: run.labelKey)
                .id(run.labelKey)
        }
        .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.strategyHeader: $0] }
    }

    private func sample(_ run: BacktestRunSummary, full: Bool) -> String? {
        let zone = appState.sourceTimezone(run.sourceId)
        let oos = run.window?.outOfSample ?? run.snoopingGuard.oosWindow
        let training = run.window.map { span($0.inSample, timeframe: run.timeframe, timezone: zone) }
        if oos.count == 2, !oos[0].isEmpty {
            let test = String(localized: "样本外 \(span(oos, timeframe: run.timeframe, timezone: zone))")
            if full, let training { return String(localized: "样本内 \(training)") + "  " + test }
            return test
        }
        return training.map { String(localized: "区间 \($0)") }
    }

    private func archiveRow<Content: View>(_ key: LocalizedStringKey, @ViewBuilder value: () -> Content) -> some View {
        GridRow(alignment: .top) {
            Text(key).foregroundStyle(.secondary).fixedSize()
            value().frame(maxWidth: .infinity, alignment: .leading)
        }
    }

    private func archive(_ run: BacktestRunSummary) -> some View {
        let parent = run.parentRunId.flatMap { id in appState.runs.first { $0.runId == id } }
        let children = appState.runs.filter { $0.parentRunId == run.runId }
        let data = [run.universeId.map { appState.universeName($0) },
                    run.sourceId.map { appState.sourceName($0) }, run.timeframe].compactMap { $0 }
        return Panel(title: String(localized: "策略配置与运行档案")) {
            Grid(alignment: .leading, horizontalSpacing: 18, verticalSpacing: 9) {
                archiveRow("创建者") {
                    if CreatorBadge.displayName(run.createdBy) != nil {
                        CreatorBadge(creator: run.createdBy, style: .detail)
                    } else {
                        Text("手动")
                    }
                }
                Divider()
                archiveRow("数据范围") {
                    FlowLayout {
                        ForEach(data.indices, id: \.self) { Text(verbatim: data[$0]).lineLimit(1) }
                        if let origin = run.origin {
                            Text(origin.kind == "equity" ? String(localized: "导入：净值") : String(localized: "导入：目标仓位"))
                                .help(origin.report ?? origin.path)
                        } else if data.isEmpty { Text(verbatim: "—") }
                    }
                }
                Divider()
                archiveRow("样本划分") { Text(verbatim: sample(run, full: true) ?? "—") }
                Divider()
                archiveRow("信号配方") {
                    let recipe = recipeTags(run) ?? []
                    FlowLayout {
                        if recipe.isEmpty { Text(verbatim: "—") }
                        ForEach(recipe.indices, id: \.self) { index in
                            Text(verbatim: recipe[index]).lineLimit(1).help(recipe[index])
                        }
                    }
                    .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.strategyRecipe: $0] }
                }
                Divider()
                archiveRow("组合执行") {
                    let p = run.spec?.portfolio
                    let values = [p?.directionLabel, p?.selection?.label, p?.weightingLabel,
                                  p?.rebalanceLabel, run.execution?.summaryLabel].compactMap { $0 }
                    Text(verbatim: values.isEmpty ? "—" : values.joined(separator: "  "))
                }
                if parent != nil || !children.isEmpty {
                    Divider()
                    archiveRow("实验血缘") {
                        FlowLayout {
                            if let parent { lineageParentLinks(run: run, parent: parent) }
                            if !children.isEmpty { lineageChildrenMenu(run: run, children: children) }
                        }
                    }
                }
                Divider()
                archiveRow("过拟合审计") {
                    VStack(alignment: .leading, spacing: 4) {
                        let trials = dsrReport?.runId == run.runId ? dsrReport?.global.nTrials : nil
                        Text(verbatim: DsrCard.subtitle(trials, run.snoopingGuard))
                        let warnings = run.snoopingGuard.complianceWarnings
                        ForEach(warnings.indices, id: \.self) { Text(verbatim: warnings[$0]).foregroundStyle(QB.caution) }
                    }
                }
            }
            .font(.callout)
        }
        .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.strategyArchive] = $1 }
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
                .background(VerdictLabel(verdict: run.verdict).color.opacity(0.10), in: RoundedRectangle(cornerRadius: 7))
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
        .help(run.verdictReason.isEmpty ? String(localized: "标记研究结论") : run.verdictReason)
    }

    private func lineageParentLinks(run: BacktestRunSummary, parent: BacktestRunSummary) -> some View {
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
                    Text(verbatim: parent.strategyName)
                        .lineLimit(1)
                }
            }
            .buttonStyle(.link)
            .help("跳转至父实验 \(parent.runId)")

            Button("与父实验对比") {
                Task { await appState.compareRuns([parent.runId, run.runId]) }
            }
            .buttonStyle(.link)
            .foregroundStyle(Color.accentColor)
        }
        .font(.callout)
        .foregroundStyle(.secondary)
        .padding(.horizontal, 9)
        .padding(.vertical, 3)
    }

    private func lineageChildrenMenu(run: BacktestRunSummary, children: [BacktestRunSummary]) -> some View {
        Menu {
            LineageCommands(run: run, children: children)
        } label: {
            Text("衍生 \(children.count)")
                .font(.callout.monospacedDigit())
                .foregroundStyle(.secondary)
                .padding(.horizontal, 9)
                .padding(.vertical, 3)
        }
        .menuStyle(.borderlessButton)
        .fixedSize()
    }

    struct LineageCommands: View {
        @EnvironmentObject var appState: AppState
        let run: BacktestRunSummary
        let children: [BacktestRunSummary]

        var body: some View {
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
        }
    }

    private func recipeTags(_ run: BacktestRunSummary) -> [String]? {
        guard run.origin == nil, let spec = run.spec else { return nil }
        let weights = spec.signals.map { QB.num($0.weight, digits: 2) }
        let equalWeights = Set(weights).count <= 1
        return zip(spec.signals, weights).map { signal, weight in
            let name = appState.factors.first(where: { $0.id == signal.factorId })?.name ?? signal.factorId
            return equalWeights ? name : "\(name) ×\(weight)"
        }
    }

    private func span(_ w: [String], timeframe: String?, timezone: String?) -> String {
        let labels = w.map { QB.formatBarTime($0, timeframe: timeframe, timezone: timezone) }
        return labels.joined(separator: " – ")
    }

    private func keyNumbers(_ run: BacktestRunSummary, saved: BacktestRunSummary) -> some View {
        let oos = run.metrics.outOfSample
        let inSample = run.metrics.inSample
        let benchOos = run.metrics.benchmarkOos
        let excess = oos.cagr - benchOos.cagr
        let equityOnly = run.origin?.kind == "equity"
        return VStack(alignment: .leading, spacing: 12) {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 180), spacing: 10)], spacing: 10) {
                MetricTile(label: String(localized: "样本外年化"), value: QB.signedPct(oos.cagr), color: QB.signColor(oos.cagr),
                           detail: String(localized: "基准同期") + " " + QB.signedPct(benchOos.cagr))
                MetricTile(label: String(localized: "样本外夏普"), value: QB.num(oos.sharpe),
                           detail: String(localized: "样本内年化") + " " + QB.signedPct(inSample.cagr))
                MetricTile(label: String(localized: "样本外最大回撤"), value: QB.pct(oos.maxDd), color: QB.loss,
                           detail: String(localized: "年化波动") + " " + QB.pct(oos.annualVol, digits: 1))
                DsrCard(client: appState.client, runId: saved.runId, runIds: appState.runs.map(\.runId),
                        audit: saved.snoopingGuard, report: $dsrReport)
                    .id(saved.runId)
                    .id(appState.workspaceGeneration)
            }
            FlowLayout(spacing: 16) {
                statistic("超额年化", QB.signedPct(excess))
                statistic("索提诺", QB.num(oos.sortino))
                statistic("卡玛", QB.num(oos.calmar))
                statistic("年化换手", equityOnly ? "—" : String(format: "%.1f×", run.metrics.full.turnoverAnnual))
                statistic("胜率", equityOnly ? "—" : QB.pct(run.metrics.full.winRate, digits: 1))
                statistic("交易次数", equityOnly ? "—" : "\(run.metrics.full.tradeCount)")
            }
        }
    }

    private func statistic(_ label: LocalizedStringKey, _ value: String) -> some View {
        HStack(spacing: 5) {
            Text(label).font(.caption).foregroundStyle(.secondary)
            Text(verbatim: value).font(.callout.monospacedDigit())
        }
    }

    @ViewBuilder
    private func accountNumbers(_ point: EquityPoint) -> some View {
        if point.cash != nil || point.marginUsed != nil || point.netExposure != nil {
            HStack(spacing: 18) {
                if let cash = point.cash { Text("现金 \(QB.num(cash))") }
                if let margin = point.marginUsed { Text("保证金 \(QB.num(margin))") }
                if let net = point.netExposure { Text("净敞口 \(QB.signedPct(net))") }
                Text("总敞口 \(QB.pct(point.grossExposure))")
            }
            .font(.callout.monospacedDigit())
            .foregroundStyle(.secondary)
        }
    }

    // MARK: Live Sandbox

    private func canSandbox(_ run: BacktestRunSummary) -> Bool {
        run.origin == nil && run.spec != nil && run.window != nil
    }

    private func canPreviewSandbox(_ run: BacktestRunSummary) -> Bool {
        guard let spec = run.spec, spec.json["subprocess"]?.isPresent != true else { return false }
        return (spec.specVersion ?? 1) <= 2
    }

    private func canEditSignals(_ spec: StrategySpecSummary) -> Bool {
        spec.rankSelection != nil || (spec.specVersion != 2 && !spec.signals.isEmpty)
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
        sandboxError = nil
    }

    private func resetSandbox(from run: BacktestRunSummary) {
        clearSandboxPreview()
        guard let spec = run.spec else { return }
        sandboxSignals = spec.signals.map { SandboxSignal(factorId: $0.factorId, weight: $0.weight) }
        sandboxTopN = spec.rankSelection?["long"]?.object?["n"]?.positiveInt ?? spec.portfolio.selection?.n ?? 5
        sandboxShortTopN = spec.rankSelection?["short"]?.object?["n"]?.positiveInt ?? 5
        sandboxWeighting = spec.portfolio.weighting ?? "equal"
        sandboxRebalance = spec.portfolio.rebalance ?? "daily"
        let schedule = spec.portfolio.rebalanceConfig?.schedule
        sandboxRebalanceBar = schedule?.n ?? schedule?.nthBar ?? 1
        sandboxSlippage = run.execution?.slippageBps ?? 5.0
    }

    private func sandboxPanel(baseRun: BacktestRunSummary) -> some View {
        let canPreview = canPreviewSandbox(baseRun)
        let unusedFactors = appState.factors.filter { f in !sandboxSignals.contains(where: { $0.factorId == f.id }) }
        let hasChanges = sandboxPreview != nil && canPreview
        let summary = sandboxPreview?.summary
        let market = appState.workspace?.universe(summary?.universeId)?.market
        let saveSource = appState.backtestSource(summary?.sourceId, market: market)

        return Panel(title: String(localized: "调参沙盒"), detail: hasChanges ? String(localized: "实时预览中（未落库）") : nil) {
            HStack(spacing: 8) {
                if canPreview && isPreviewing {
                    ProgressView().controlSize(.small)
                }
                if hasChanges {
                    Button("重置") {
                        resetSandbox(from: baseRun)
                    }
                    .controlSize(.small)

                    Button(isSavingSandbox ? String(localized: "保存中…") : String(localized: "保存为新运行")) {
                        Task { await commitSandbox(baseRun: baseRun) }
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(isSavingSandbox || isPreviewing || saveSource?.isActive != true)
                }
            }
        } content: {
            VStack(alignment: .leading, spacing: 14) {
                if let spec = baseRun.spec, !spec.readOnlySandboxTags.isEmpty {
                    ScrollView(.horizontal) {
                        HStack(spacing: 6) {
                            ForEach(spec.readOnlySandboxTags, id: \.self) { Text(verbatim: $0).font(.callout).foregroundStyle(.secondary) }
                        }
                    }
                    .scrollIndicators(.hidden)
                }
                if canPreview, let spec = baseRun.spec, canEditSignals(spec) {
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach($sandboxSignals) { $sig in
                            let fname = appState.factors.first(where: { $0.id == sig.factorId })?.name ?? sig.factorId
                            HStack(spacing: 12) {
                                Text(verbatim: fname)
                                    .font(.callout.weight(.medium))
                                    .lineLimit(1)
                                    .frame(width: 200, alignment: .leading)
                                Slider(value: $sig.weight, in: Self.sandboxWeightRange, step: Self.sandboxWeightStep)
                                    .accessibilityIdentifier("sandbox-weight-\(sig.factorId)")
#if DEBUG
                                    .layoutProbe("sandbox-weight-\(sig.factorId)", value: $sig.weight, range: Self.sandboxWeightRange, step: Self.sandboxWeightStep)
#endif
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
                }
                if canPreview {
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
            let rank = baseRun.spec?.rankSelection
            let long = rank?["long"]?.object
            let legacy = baseRun.spec?.portfolio.selection
            if long?["type"]?.string == "top_n" || legacy?.type == "top_n" {
                let original = long?["n"]?.positiveInt ?? legacy?.n ?? 5
                Stepper(rank == nil ? String(localized: "Top \(sandboxTopN)") : String(localized: "多头 Top \(sandboxTopN)"),
                        value: $sandboxTopN, in: 1...max(50, original))
                    .font(.callout.monospacedDigit())
                    .fixedSize()
                    .onChange(of: sandboxTopN) { _, _ in schedulePreview(baseRun: baseRun) }
            }
            if let short = rank?["short"]?.object, short["type"]?.string == "top_n" {
                Stepper("空头 Top \(sandboxShortTopN)", value: $sandboxShortTopN, in: 1...max(50, short["n"]?.positiveInt ?? 5))
                .font(.callout.monospacedDigit())
                .fixedSize()
                .onChange(of: sandboxShortTopN) { _, _ in schedulePreview(baseRun: baseRun) }
            }
        }

        let weighting = Group {
            if baseRun.spec?.portfolio.weighting != nil {
                Picker("加权", selection: $sandboxWeighting) {
                    Text("等权").tag("equal")
                    Text("20日低波").tag("inv_vol20d")
                    Text("信号强度").tag("signal_proportional")
                }
                .monospacedDigit()
                .fixedSize()
                .onChange(of: sandboxWeighting) { _, _ in schedulePreview(baseRun: baseRun) }
            }
        }

        let rebalance = Group {
            if let schedule = baseRun.spec?.portfolio.rebalanceConfig?.schedule,
               let key = schedule.editableBarKey {
                Stepper(key == "n" ? String(localized: "每 \(sandboxRebalanceBar) 根调仓") : String(localized: "调仓：第 \(sandboxRebalanceBar) 根"),
                        value: $sandboxRebalanceBar, in: 1...Int(UInt32.max))
                .font(.callout.monospacedDigit())
                .fixedSize()
                .onChange(of: sandboxRebalanceBar) { _, _ in schedulePreview(baseRun: baseRun) }
            } else if baseRun.spec?.portfolio.rebalance != nil && baseRun.spec?.portfolio.rebalanceConfig == nil {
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
            Slider(value: $sandboxSlippage, in: 0...max(30, baseRun.execution?.slippageBps ?? 0), step: 1)
                .frame(minWidth: 50, idealWidth: 110, maxWidth: 110)
                .onChange(of: sandboxSlippage) { _, _ in schedulePreview(baseRun: baseRun) }
            Text("\(QB.num(sandboxSlippage, digits: 1)) bp")
                .font(.callout.monospacedDigit())
                .lineLimit(1)
                .fixedSize(horizontal: true, vertical: false)
                .frame(minWidth: 48, alignment: .trailing)
        }

        return Group {
            if isSingleRowSandbox {
                HStack(spacing: 20) {
                    selection
                    weighting
                    rebalance
                    slippage
                }
            } else {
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
        .frame(maxWidth: .infinity, alignment: .leading)
        .onGeometryChange(for: Bool.self) {
            $0.size.width >= Self.singleRowSandboxMinimumWidth
        } action: { isSingleRowSandbox = $0 }
    }

    private func buildSandboxPayload(baseRun: BacktestRunSummary, forCommit: Bool) -> [String: Any]? {
        guard let spec = baseRun.spec, let w = baseRun.window, canPreviewSandbox(baseRun) else { return nil }
        var signals: [JSONValue]?
        if canEditSignals(spec) {
            guard sandboxSignals.contains(where: { abs($0.weight) > 1e-6 }) else { return nil }
            let originals = spec.json["signals"]?.array ?? []
            signals = sandboxSignals.map { signal in
                var fields = originals.first { $0.object?["factor_id"]?.string == signal.factorId }?.object ?? [:]
                fields["factor_id"] = .string(signal.factorId)
                fields["weight"] = .number(signal.weight)
                return .object(fields)
            }
        }
        let note = String(localized: "沙盒调参：滑点 \(QB.num(sandboxSlippage, digits: 1)) bp")
        let stratName = forCommit ? String(localized: "\(baseRun.strategyName) (调参)") : baseRun.strategyName
        let strategy = spec.sandboxStrategy(
            name: stratName, parentRunId: baseRun.runId, changeNote: note, signals: signals,
            topN: sandboxTopN, shortTopN: sandboxShortTopN, weighting: sandboxWeighting,
            rebalance: sandboxRebalance, rebalanceBar: sandboxRebalanceBar, slippage: sandboxSlippage
        )
        guard let data = try? JSONEncoder().encode(strategy),
              let strategyJSON = try? JSONSerialization.jsonObject(with: data) else { return nil }

        var payload: [String: Any] = [
            "strategy": strategyJSON,
            "window": [
                "in_sample": w.inSample,
                "out_of_sample": w.outOfSample
            ],
            "cost_sensitivity_bps": [0.0, 5.0, 10.0, 20.0]
        ]
        if let uid = baseRun.universeId, !uid.isEmpty { payload["universe_id"] = uid }
        if let sid = baseRun.sourceId, !sid.isEmpty { payload["source_id"] = sid }
        if let bench = baseRun.benchmark, !bench.isEmpty { payload["benchmark"] = bench }
        if let timeframe = baseRun.timeframe { payload["timeframe"] = timeframe }
        return payload
    }

    private func schedulePreview(baseRun: BacktestRunSummary) {
        if !canPreviewSandbox(baseRun) {
            clearSandboxPreview()
            return
        }

        let gen = advancePreviewGeneration()
        sandboxPreview = nil
        let sessionId = previewSessionId
        guard let payload = buildSandboxPayload(baseRun: baseRun, forCommit: false) else {
            isPreviewing = false
            sandboxError = String(localized: "至少保留一个非零权重因子")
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
            appState.statusBanner = String(localized: "已保存沙盒派生运行")
        } catch {
            guard isCurrentPreview(generation, runId: baseRun.runId) else { return }
            sandboxError = error.localizedDescription
        }
    }

    private struct ChartInput: Equatable {
        let runId: String
        let base: [EquityPoint]
        let preview: [EquityPoint]?
        let yearlyReturns: [YearlyReturnRow]
        let oosStart: Date?
        let priceColorRaw: String
        let barTimeStyle: QB.BarTimeStyle
    }

    private static func oosStart(_ run: BacktestRunSummary) -> Date? {
        guard run.window?.outOfSample.first?.isEmpty == false,
              let start = run.snoopingGuard.oosWindow.first else { return nil }
        return QB.date(start)
    }

    private static func makeCharts(_ input: ChartInput) -> StrategyCharts? {
        let base = dated(input.base)
        guard !base.isEmpty else { return nil }
        let active = input.preview.map { dated($0) } ?? base
        let palette = PriceColorMode(rawValue: input.priceColorRaw) ?? .greenUp
        let strategy = active.map { NativeChartModel.Point(date: $0.date, value: $0.equity) }
        let benchmark = active.map { NativeChartModel.Point(date: $0.date, value: $0.benchmark) }
        var lines: [NativeChartModel.Line] = [
            .init(points: benchmark, color: QB.benchmark.opacity(0.7), width: 1.2, dash: [4, 3],
                  name: String(localized: "基准")),
        ]
        if input.preview != nil {
            let original = base.map { NativeChartModel.Point(date: $0.date, value: $0.equity) }
            lines.append(.init(points: original, color: QB.strategy.opacity(0.38), width: 1.3, dash: [3, 3]))
        }
        lines.append(.init(points: strategy, color: QB.strategy, width: 2, name: String(localized: "策略曲线")))
        let band: ClosedRange<Double>?
        if let start = input.oosStart?.timeIntervalSinceReferenceDate, let end = strategy.last?.x, start <= end {
            band = start...end
        } else {
            band = nil
        }
        let equity = NativeChartModel(lines: lines, xBand: band, yAxis: .multiple, timeAxisGranularity: input.barTimeStyle,
                                      accessibilityContext: [String(localized: "净值")])
        let drawdowns = active.map { NativeChartModel.Point(date: $0.date, value: $0.drawdown) }
        let drawdown = NativeChartModel(lines: [.init(points: drawdowns, color: palette.lossColor, width: 1.2)],
                                        area: .init(points: drawdowns, color: palette.lossColor.opacity(0.25)),
                                        xAxis: .hidden, yAxis: .percent(digits: 0),
                                        timeAxisGranularity: input.barTimeStyle, includesZero: true)
        let years = input.yearlyReturns.suffix(8)
        let bars: [NativeChartModel.Bar] = years.enumerated().map { index, row in
            .init(point: .init(x: Double(index), y: row.excessReturn),
                  color: row.excessReturn >= 0 ? palette.gainColor : palette.lossColor, radius: 3)
        }
        let yearlyExcess = NativeChartModel(bars: bars, xAxis: .categories(years.map { String($0.year) }),
                                            yAxis: .percent(digits: 0), includesZero: true,
                                            accessibilityContext: [String(localized: "年份")])

        return StrategyCharts(runId: input.runId, equity: equity, drawdown: drawdown, yearlyExcess: yearlyExcess,
                              lastPoint: active.last { $0.equity.isFinite })
    }

    // MARK: Detail grid

    private func detailGrid(run: BacktestRunSummary, charts: StrategyCharts) -> some View {
        Grid(horizontalSpacing: 14, verticalSpacing: 14) {
            GridRow {
                Panel(title: String(localized: "回撤")) {
                    NativeChart(model: charts.drawdown, title: String(localized: "回撤"))
                        .equatable()
                        .frame(height: 120)
                }
                .gridCellColumns(2)
            }
            StrategyDepthSection(run: run, isPreview: sandboxOpen && (sandboxPreview != nil || (previewTask != nil && sandboxError == nil)), priceColorMode: PriceColorMode(rawValue: priceColorRaw) ?? .greenUp)

            GridRow {
                Panel(title: String(localized: "成本 → 样本外年化")) {
                    if run.costSensitivity.isEmpty {
                        Text("—")
                            .font(.title3)
                            .foregroundStyle(.secondary)
                    } else {
                        costTable(run)
                    }
                }
                .frame(maxHeight: .infinity, alignment: .top)

                Panel(title: String(localized: "逐年超额")) {
                    NativeChart(model: charts.yearlyExcess, title: String(localized: "逐年超额"))
                        .equatable()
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
                Text(verbatim: "")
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
            title: String(localized: "交易标的明细"),
            detail: summaries == nil ? nil : String(localized: "\(rows.count) 只标的，\(totalTrades) 笔交易")
        ) {
            if rows.count > 1 {
                Picker("排序", selection: $symbolSort) {
                    ForEach(SymbolSort.allCases) { s in
                        Text(s.label).tag(s)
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
                        TradedSymbolRow(
                            row: row, maxAbsPnl: maxAbsPnl,
                            runId: run.runId, timeframe: run.timeframe, timezone: appState.sourceTimezone(run.sourceId)
                        ) {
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

    static func plottedEquityIndices(_ raw: [EquityPoint]) -> [Int] {
        let series: [KeyPath<EquityPoint, Double>] = [\.equity, \.benchmarkEquity, \.drawdown]
        let extrema = QB.equitySampleIndices(raw, preserving: series)
        let minimum = min(260, raw.count)
        let maximum = 400
        if extrema.count < minimum {
            // The shared sampler can select very few points when the series are flat.
            let sampled = Set(extrema)
            let remaining = raw.indices.filter { !sampled.contains($0) }
            return (extrema + evenlySpaced(remaining, count: minimum - extrema.count)).sorted()
        }
        guard extrema.count > maximum else { return extrema }

        // Keep the endpoints and each global extremum, then thin the remaining bucket extrema.
        var required: Set<Int> = [0, raw.count - 1]
        for path in series {
            let byValue: (Int, Int) -> Bool = { raw[$0][keyPath: path] < raw[$1][keyPath: path] }
            if let low = extrema.min(by: byValue), let high = extrema.max(by: byValue) {
                required.insert(low)
                required.insert(high)
            }
        }
        let remaining = extrema.filter { !required.contains($0) }
        return required.union(evenlySpaced(remaining, count: maximum - required.count)).sorted()
    }

    private static func evenlySpaced(_ indices: [Int], count: Int) -> [Int] {
        (0..<count).map { indices[$0 * indices.count / count] }
    }

    private static func dated(_ raw: [EquityPoint], indices: [Int]? = nil) -> [DatedEquity] {
        func point(_ index: Int) -> DatedEquity? {
            let row = raw[index]
            guard let date = QB.date(row.date) else { return nil }
            return DatedEquity(date: date, label: row.date, equity: row.equity,
                               benchmark: row.benchmarkEquity, drawdown: row.drawdown)
        }
        let points = indices?.compactMap(point) ?? raw.indices.compactMap(point)
        return points.sorted { $0.date < $1.date }
    }
}

private struct EquityChartSection: View {
    let run: BacktestRunSummary
    let timezone: String
    let charts: StrategyCharts
    let isPreview: Bool
    var body: some View {
        Panel(
            title: String(localized: "净值曲线"),
            detail: charts.lastPoint.map { point in
                let label = QB.formatBarTime(point.label, timeframe: run.timeframe, timezone: timezone)
                return String(localized: "\(label)  策略 \(QB.num(point.equity))  基准 \(QB.num(point.benchmark))")
            }
        ) {
            HStack(spacing: 14) {
                if isPreview {
                    LegendItem(label: String(localized: "沙盒预览"), color: QB.strategy)
                    LegendItem(label: String(localized: "原方案"), color: QB.strategy.opacity(0.42), dashed: true)
                } else {
                    LegendItem(label: String(localized: "策略"), color: QB.strategy)
                }
                LegendItem(label: String(localized: "基准"), color: QB.benchmark, dashed: true)
                if charts.equity.xBand != nil {
                    HStack(spacing: 5) {
                        RoundedRectangle(cornerRadius: 2).fill(.primary.opacity(0.10)).frame(width: 12, height: 10)
                        Text("样本外区间").font(.caption).foregroundStyle(.secondary)
                    }
                }
            }
        } content: {
            NativeChart(model: charts.equity, title: String(localized: "净值曲线"))
                .equatable()
                .frame(height: 280)
        }
    }
}

/// Self-contained symbol row so hovering rows never invalidates `OverviewView`, and without `GeometryReader` layout passes.
private struct TradedSymbolRow: View {
    let row: RunSymbolSummary
    let maxAbsPnl: Double
    let runId: String
    let timeframe: String?
    let timezone: String
    let action: () -> Void
    @State private var isHovered = false
    @State private var showTradeDetails = false

    private static let barMaxWidth: CGFloat = 160

    var body: some View {
        Button(action: action) {
            HStack(spacing: 12) {
                HStack(spacing: 6) {
                    Text(verbatim: row.symbol)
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
        .contextMenu {
            Button("最近成交") { showTradeDetails = true }
        }
        .popover(isPresented: $showTradeDetails) {
            RecentTradeDetails(runId: runId, symbol: row.symbol, count: row.tradeCount, timeframe: timeframe, timezone: timezone)
        }
        .buttonStyle(.plain)
        .onHover { isHovered = $0 }
    }
}

private struct RecentTradeDetails: View {
    @EnvironmentObject private var appState: AppState
    let runId: String
    let symbol: String
    let count: Int
    let timeframe: String?
    let timezone: String
    @State private var trades: [TradeRecord]?
    @State private var error: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 6) {
                Text(verbatim: symbol)
                Text("最近成交")
                    .foregroundStyle(.secondary)
            }
            .font(.headline.monospacedDigit())
            if let error {
                Text(error).foregroundStyle(QB.statusError)
            } else if let trades {
                RecentTradeRows(trades: trades, timeframe: timeframe, timezone: timezone)
            } else {
                ProgressView().controlSize(.small)
            }
        }
        .padding(14)
        .task(id: runId) {
            trades = nil
            error = nil
            let generation = appState.workspaceGeneration
            do {
                let recent = try await appState.client.fetchTrades(
                    runId: runId, symbol: symbol, limit: 8, offset: max(0, count - 8)
                )
                guard !Task.isCancelled, appState.isCurrentGeneration(generation) else { return }
                trades = Array(recent.reversed())
            } catch {
                guard !Task.isCancelled, appState.isCurrentGeneration(generation) else { return }
                self.error = error.localizedDescription
            }
        }
    }
}

struct DsrHoverState {
    enum Timer: Equatable {
        case open, close

        var delay: Duration {
            switch self {
            case .open: .milliseconds(220)
            case .close: .milliseconds(250)
            }
        }
    }

    private(set) var overCard = false
    private(set) var overPopover = false
    private(set) var pinned = false
    private(set) var isPresented = false
    private var dismissedAt: ContinuousClock.Instant?
    private var waitForCardExit = false

    var timer: Timer? {
        if isPresented {
            return !pinned && !overCard && !overPopover ? .close : nil
        }
        return overCard && !waitForCardExit ? .open : nil
    }

    mutating func hoverCard(_ hovering: Bool) {
        overCard = hovering
        if !hovering { waitForCardExit = false }
    }

    mutating func hoverPopover(_ hovering: Bool) {
        overPopover = hovering && isPresented
    }

    mutating func click(isEnabled: Bool = true, at now: ContinuousClock.Instant) {
        guard isEnabled else { return }
        if !isPresented, let dismissedAt, dismissedAt.duration(to: now) < .milliseconds(300) { return }
        if pinned {
            dismissed(at: now)
        } else {
            isPresented = true
            pinned = true
        }
    }

    mutating func openTimerFired(isEnabled: Bool = true) {
        guard isEnabled, timer == .open else { return }
        isPresented = true
    }

    mutating func closeTimerFired(at now: ContinuousClock.Instant) {
        if timer == .close { dismissed(at: now) }
    }

    mutating func dismissed(at now: ContinuousClock.Instant) {
        dismissedAt = now
        isPresented = false
        pinned = false
        overPopover = false
        waitForCardExit = overCard
    }
}

struct DsrCard: View {
    let client: EngineClient
    let runId: String
    var runIds: [String] = []

    private struct RefreshID: Equatable {
        let runId: String
        let runIds: [String]
    }

    private struct TimerID: Equatable {
        let refresh: RefreshID
        let timer: DsrHoverState.Timer
    }
    let audit: SnoopingGuard
    @Binding var report: RunDsr?
    @State private var hover = DsrHoverState()

    static func load(client: EngineClient, runId: String) async -> RunDsr? {
        try? await client.fetchRunDsr(runId: runId)
    }

    static func current(_ report: RunDsr?, runId: String) -> RunDsr? {
        report?.runId == runId ? report : nil
    }

    static func isFlagged(_ report: RunDsr) -> Bool {
        (report.effectiveDsr ?? 0) < 0.95 || !(report.reason ?? "").isEmpty
    }

    static func subtitle(_ trials: Int?, _ audit: SnoopingGuard) -> String {
        let count = trials.map { String(localized: "试错 \($0) 次") } ?? String(localized: "试错 — 次")
        let access = audit.isTrulyUnseen ? String(localized: "首次未见")
            : String(localized: "样本外查看 \(Int(clamping: audit.oosAccessCount)) 次")
        return count + " " + access
    }

    var body: some View {
        content.task(id: RefreshID(runId: runId, runIds: runIds)) {
            hover = DsrHoverState()
            report = nil
            let result = await Self.load(client: client, runId: runId)
            if !Task.isCancelled { report = result }
        }
    }

    var content: some View {
        let current = Self.current(report, runId: runId)
        let flagged = current.map(Self.isFlagged) ?? false
        let shape = RoundedRectangle(cornerRadius: 12, style: .continuous)
        let refresh = RefreshID(runId: runId, runIds: runIds)
        let timerID = current == nil ? nil : hover.timer.map { TimerID(refresh: refresh, timer: $0) }
        let showingDetails = Binding(
            get: { current != nil && hover.isPresented },
            set: { if !$0 { hover.dismissed(at: .now) } }
        )
        return Button { hover.click(isEnabled: current != nil, at: .now) } label: {
            VStack(alignment: .leading, spacing: 4) {
                HStack {
                    Text("防过拟合 DSR")
                    Spacer()
                    Image(systemName: "info.circle").font(.caption)
                }
                .font(.callout).foregroundStyle(.secondary)
                Text(verbatim: Self.number(current?.effectiveDsr))
                    .font(.system(size: 26, weight: .semibold).monospacedDigit())
                    .foregroundStyle(flagged ? QB.caution : Color.primary)
                    .lineLimit(1).minimumScaleFactor(0.7)
                Text(verbatim: Self.subtitle(current?.global.nTrials, audit))
                    .font(.caption).foregroundStyle(.secondary).lineLimit(1).minimumScaleFactor(0.75)
            }
            .padding(14)
            .frame(maxWidth: .infinity, alignment: .leading)
            .background(.fill.quinary, in: shape)
            .background(flagged ? QB.caution.opacity(0.08) : Color.clear, in: shape)
            .overlay { if flagged { shape.strokeBorder(QB.caution.opacity(0.35), lineWidth: 1) } }
            .contentShape(shape)
        }
        .buttonStyle(.plain)
        .disabled(current == nil)
        .onHover { hover.hoverCard($0) }
        .popover(isPresented: showingDetails, arrowEdge: .bottom) {
            if let current {
                details(current)
                    .onHover { hover.hoverPopover($0) }
            }
        }
        .task(id: timerID) {
            guard let timer = timerID?.timer else { return }
            do { try await Task.sleep(for: timer.delay) } catch { return }
            guard !Task.isCancelled else { return }
            switch timer {
            case .open: hover.openTimerFired(isEnabled: current != nil)
            case .close: hover.closeTimerFired(at: .now)
            }
        }
    }

    private static func number(_ value: Double?) -> String {
        value.map { QB.num($0) } ?? "—"
    }

    private func details(_ report: RunDsr) -> some View {
        VStack(alignment: .leading, spacing: 10) {
            Text("DSR 衡量多次调参试错后，策略表现仍然不是碰巧的概率。越高越稳健，通常看 0.95 以上。")
                .font(.callout)
                .foregroundStyle(.secondary)
                .fixedSize(horizontal: false, vertical: true)
            Grid(alignment: .leading, horizontalSpacing: 18, verticalSpacing: 7) {
                row(String(localized: "有效 DSR"), Self.number(report.effectiveDsr))
                row(String(localized: "同族 DSR"), Self.number(report.family.dsr))
                row(String(localized: "全局 DSR"), Self.number(report.global.dsr))
                row(String(localized: "同族试错次数"), String(report.family.nTrials))
                row(String(localized: "全局试错次数"), String(report.global.nTrials))
                row(String(localized: "同族夏普阈值"), QB.num(report.family.srZero, digits: 4))
                row(String(localized: "全局夏普阈值"), QB.num(report.global.srZero, digits: 4))
                row(String(localized: "原因"), report.reason ?? report.family.reason ?? report.global.reason ?? "—")
                row(String(localized: "样本区间"), segmentLabel(report.segment))
            }
        }
        .frame(width: 300, alignment: .leading)
        .padding()
    }

    private func segmentLabel(_ segment: String) -> String {
        switch segment {
        case "full": String(localized: "全样本")
        case "in_sample": String(localized: "样本内")
        case "out_of_sample": String(localized: "样本外")
        default: segment
        }
    }

    private func row(_ label: String, _ value: String) -> some View {
        GridRow {
            Text(label).foregroundStyle(.secondary)
            Text(verbatim: value).monospacedDigit().frame(maxWidth: 200, alignment: .trailing)
        }
    }
}

struct RecentTradeRows: View {
    let trades: [TradeRecord]
    let timeframe: String?
    let timezone: String

    var body: some View {
        if trades.isEmpty { Text("—").foregroundStyle(.secondary) }
        Grid(alignment: .leading, horizontalSpacing: 12, verticalSpacing: 6) {
            ForEach(trades) { trade in
                GridRow {
                    Text(QB.formatBarTime(trade.date, timeframe: timeframe, timezone: timezone))
                    Text(QB.tradeDirection(trade))
                    Text(QB.num(trade.price)).gridColumnAlignment(.trailing)
                    Text(QB.formatTradeReason(trade.reason)).help(trade.reason)
                }
                .font(.callout.monospacedDigit())
            }
        }
    }
}
