import AppKit
import SwiftUI

/// 因子: what the factor is (定义, independent of data) above how it did on one dataset (表现).
struct FactorsView: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue
    @State private var panelWarmer: PanelWarmer?
    @State private var isSingleRowScope = false
    @State private var sidebarQuery = ""
    @State private var sidebarTag: String?
    @State private var quantileChart = NativeChartModel(yAxis: .multiple)
    @State private var icChart = NativeChartModel(yAxis: .fixed2)
    @State private var annualizedChart = NativeChartModel(yAxis: .percent(digits: 0))

    @Environment(\.colorScheme) private var scheme

    static func quantileRGB(_ scheme: ColorScheme) -> [Int] {
        scheme == .dark
            ? [0xFF5A52, 0xFF9F0A, 0x98989D, 0x32D5E8, 0x0A84FF]
            : [0xE6544F, 0xF59E0B, 0x8E8E93, 0x00A5B5, 0x007AFF]
    }

    private var quantileColors: [Color] {
        Self.quantileRGB(scheme).map {
            Color(.sRGB, red: Double($0 >> 16) / 255, green: Double(($0 >> 8) & 255) / 255,
                  blue: Double($0 & 255) / 255)
        }
    }

    static let detailHorizontalPadding: CGFloat = 32
    static let singleRowScopeMinimumWidth: CGFloat = 620

    private struct PanelWarmRequest: Equatable {
        let scope: FactorEvaluationScope
        let baseURL: URL
    }

    private var registeredSources: [SourceInfo] {
        appState.sources.isEmpty ? appState.workspace?.sources ?? [] : appState.sources
    }

    private var panelWarmRequest: PanelWarmRequest? {
        guard appState.isConnected, appState.client.isReady, !appState.isSwitchingWorkspace,
              !appState.isWorkspaceHandoff,
              let sourceId = appState.evalSourceId ?? appState.defaultEvalSourceId else { return nil }
        let end = registeredSources.compactMap { $0.coverage?.dateRange.last }.max() ?? QB.localToday()
        let scope = FactorEvaluationScope(
            workspaceGeneration: appState.workspaceGeneration, dataRevision: appState.dataRevision,
            universeId: appState.effectiveEvalUniverse?.id, sourceId: sourceId,
            window: appState.evalWindow.range(endingAt: end)
        )
        return PanelWarmRequest(scope: scope, baseURL: appState.client.baseURL)
    }

    var body: some View {
        let warmRequest = panelWarmRequest
        let filtered = SidebarFilter.apply(appState.factors, appState.labels, query: sidebarQuery, tag: sidebarTag)
        ResizableSidebar(.factors) {
            VStack(spacing: 0) {
                LabelSidebarFilter(query: $sidebarQuery, selection: $sidebarTag,
                                   tags: SidebarFilter.tags(in: appState.factors, labels: appState.labels))
                List(selection: Binding(
                    get: { listSelection },
                    set: { select($0) }
                )) {
                    ForEach(FactorCategory.groups(filtered.visible)) { group in
                        Section {
                            ForEach(group.factors) { factor in
                                FactorRow(
                                    factor: factor,
                                    isComparing: comparing,
                                    isIncludedInCompare: comparing
                                        ? appState.compareFactorIds.contains(factor.id)
                                        : appState.selectedFactorId == factor.id,
                                    canToggleCompare: comparing || appState.selectedFactorId != factor.id
                                ) { [appState, id = factor.id] in
                                    appState.toggleCompareFactor(id)
                                }
                                .equatable()
                                .tag(factor.id)
                            }
                        } header: {
                            Text(verbatim: FactorCategory.name(group.tag))
                        }
                    }
                }
                .listStyle(.sidebar)
                .scrollContentBackground(.hidden)
                .anchorPreference(key: LabelSidebarBounds.self, value: .bounds) { [.list: $0] }

                LabelSidebarArchive(items: filtered.archived, select: { select([$0.id]) }) { factor in
                    FactorRow(factor: factor, canToggleCompare: false)
                }
            }
        } detail: {
            ScrollView {
                if appState.initialLoadDone && appState.factors.isEmpty {
                    emptyState
                        .padding(.top, 120)
                } else if comparing {
                    VStack(alignment: .leading, spacing: 24) {
                        scopeControls
                        FactorCompareView()
                    }
                    .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.detailBody: $0] }
                    .padding(.horizontal, Self.detailHorizontalPadding)
                    .padding(.vertical, 28)
                    .frame(maxWidth: 1000, alignment: .leading)
                    .frame(maxWidth: .infinity)
                } else if let factor = selectedFactor {
                    VStack(alignment: .leading, spacing: 24) {
                        FactorDefinition(factor: factor)
                        Divider()
                        performance(factor)
                    }
                    .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.detailBody: $0] }
                    .padding(.horizontal, Self.detailHorizontalPadding)
                    .padding(.vertical, 28)
                    .frame(maxWidth: 1000, alignment: .leading)
                    .frame(maxWidth: .infinity)
                } else {
                    ContentUnavailableView("选择一个因子", systemImage: "function")
                        .padding(.top, 120)
                }
            }
            .frame(maxWidth: .infinity)

        }
        .task(id: warmRequest) {
            guard let warmRequest, !Task.isCancelled else { return }
            let warmer = panelWarmer ?? PanelWarmer()
            panelWarmer = warmer
            await warmer.warm(warmRequest.scope, at: warmRequest.baseURL)
        }
        .sheet(isPresented: $appState.showNewFactor) {
            NewFactorSheet(isPresented: $appState.showNewFactor)
        }
        .onAppear {
            refreshCachedEval()
            let generation = appState.workspaceGeneration
            Task {
                guard appState.isCurrentGeneration(generation) else { return }
                await appState.warmSelectedFactorIfNeeded()
            }
        }
        .onChange(of: appState.factorEval) { _, _ in refreshCachedEval() }
        .onChange(of: scheme) { _, _ in refreshCachedEval() }
        .onChange(of: priceColorRaw) { _, _ in refreshCachedEval() }
        .onChange(of: appState.effectiveEvalUniverse?.id) { _, _ in
            Task { await appState.syncUiContext() }
        }
        .onChange(of: appState.selectedFactorId) { _, _ in
            Task { await appState.syncUiContext() }
        }
        .onChange(of: appState.workspaceGeneration) { _, _ in
            sidebarQuery = ""
            sidebarTag = nil
        }
    }

    private var emptyState: some View {
        ContentUnavailableView {
            Label("还没有因子", systemImage: "function")
        } actions: {
            HStack {
                if appState.canOpenDemoWorkspace {
                    Button {
                        if appState.isDemoWorkspace {
                            appState.seedDemoWorkspace()
                        } else {
                            appState.openDemoWorkspace()
                        }
                    } label: {
                        if appState.isSeedingDemoWorkspace {
                            Text("正在准备示例")
                        } else {
                            Text("打开示例工作区")
                        }
                    }
                    .buttonStyle(.borderedProminent)
                    .disabled(appState.isSeedingDemoWorkspace)
                }
                Button("新建因子") { appState.showNewFactor = true }
                    .buttonStyle(.bordered)
                Button("接入 Agent") { appState.showAgentCard = true }
                    .buttonStyle(.bordered)
            }
        }
    }

    private var comparing: Bool { appState.compareFactorIds.count >= 2 }

    private var listSelection: Set<String> {
        if comparing { return Set(appState.compareFactorIds) }
        return appState.selectedFactorId.map { [$0] } ?? []
    }

    /// One factor: its evaluation. Several (⌘/⇧-click): their correlation.
    private func select(_ ids: Set<String>) {
        // Keep list order so matrices read the same as the list.
        let ordered = FactorCategory.groups(appState.factors).flatMap(\.factors).map(\.id).filter(ids.contains)
        if ordered.count >= 2 {
            if ordered == appState.compareFactorIds { return }
            appState.compareFactorIds = ordered
            Task { await appState.correlateFactors(ordered) }
        } else if let id = ordered.first {
            let wasComparing = !appState.compareFactorIds.isEmpty
            if !appState.compareFactorIds.isEmpty { appState.compareFactorIds = [] }
            if appState.factorCorr != nil { appState.factorCorr = nil }
            if appState.factorCorrError != nil { appState.factorCorrError = nil }
            if id == appState.selectedFactorId && !wasComparing
                && appState.displayedFactorEvaluation?.key == appState.selectedFactorEvaluationKey
                && appState.factorEval != nil && appState.factorEvalError == nil { return }
            if appState.selectedFactorId != id { appState.selectedFactorId = id }
            evaluate(id)
        }
    }

    private var selectedFactor: FactorSpec? {
        guard let id = appState.selectedFactorId else { return nil }
        return appState.factors.first(where: { $0.id == id })
    }

    // MARK: 表现

    private func performance(_ factor: FactorSpec) -> some View {
        let isLoading = appState.isEvaluating
        return VStack(alignment: .leading, spacing: 16) {
            scopeControls

            if let err = appState.factorEvalError {
                Label(err, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
                Button("重新评估") { evaluate(factor.id) }
            }
            let display = appState.displayedFactorEvaluation
            let isPrevious = display.map { $0.key != appState.selectedFactorEvaluationKey } ?? false
            if let display, isPrevious && !isLoading {
                HStack(spacing: 6) {
                    Text("正在显示：\(display.factorName)")
                    Text(verbatim: display.universeName)
                        .foregroundStyle(.secondary)
                    Text(verbatim: display.window.label)
                        .foregroundStyle(.secondary)
                }
                .font(.callout)
            }
            if isLoading || display != nil {
                EvaluationMetrics(result: display?.result, isLoading: isLoading)
                    .opacity(isPrevious && !isLoading ? 0.5 : 1)
            }
            if display != nil {
                charts
                    .opacity(isLoading ? 0.15 : (isPrevious ? 0.5 : 1))
                    .blur(radius: isLoading ? 2 : 0)
                    .allowsHitTesting(!isLoading)
                    .accessibilityHidden(isLoading)
            }
        }
    }

    /// 标的池，数据源，时间窗. Changing any of them re-evaluates.
    private var scopeControls: some View {
        let universe = appState.effectiveEvalUniverse
        let sources = appState.sources(forMarket: universe?.market)
        let primary = appState.defaultEvalSourceId
        let universePicker = Picker("标的池", selection: Binding(
            get: { universe?.id },
            set: { appState.evalUniverseId = $0; appState.evalSourceId = nil; reevaluate() }
        )) {
            ForEach(appState.workspace?.universes ?? []) { u in Text(verbatim: u.name).tag(Optional(u.id)) }
        }
        .fixedSize()
        let sourcePicker = Picker("数据源", selection: Binding(
            get: { appState.evalSourceId },
            set: { appState.evalSourceId = $0; reevaluate() }
        )) {
            Text(verbatim: appState.sourceName(primary)).tag(String?.none)
            ForEach(sources.filter { $0.id != primary }) { s in Text(verbatim: s.name).tag(Optional(s.id)) }
        }
        .fixedSize()
        let windowPicker = Picker("时间窗", selection: Binding(
            get: { appState.evalWindow },
            set: { appState.evalWindow = $0; reevaluate() }
        )) {
            ForEach(EvalWindow.allCases) { Text($0.label).tag($0) }
        }
        .pickerStyle(.segmented)
        .fixedSize()
        let isLoading = comparing && appState.isCorrelating
        // User-defined names can outgrow either row. Keep both menus reachable within its width.
        let menus = ScrollView(.horizontal) {
            HStack(spacing: 16) {
                universePicker
                sourcePicker
            }
        }

        return Group {
            if isSingleRowScope {
                HStack(spacing: 16) {
                    menus
                    windowPicker
                    if isLoading { ProgressView().controlSize(.small) }
                }
            } else {
                VStack(alignment: .leading, spacing: 8) {
                    menus
                    HStack(spacing: 16) {
                        windowPicker
                        Spacer()
                        if isLoading { ProgressView().controlSize(.small) }
                    }
                }
            }
        }
        .onGeometryChange(for: Bool.self) {
            $0.size.width >= Self.singleRowScopeMinimumWidth
        } action: { isSingleRowScope = $0 }
    }

    private func reevaluate() {
        if comparing {
            let ids = appState.compareFactorIds
            Task { await appState.correlateFactors(ids) }
            return
        }
        guard let fid = appState.selectedFactorId else { return }
        evaluate(fid)
    }

    private func evaluate(_ id: String) {
        let generation = appState.workspaceGeneration
        Task {
            guard appState.isCurrentGeneration(generation), appState.selectedFactorId == id else { return }
            await appState.evaluateSelectedFactor(factorId: id)
        }
    }

    struct EvaluationMetrics: View {
        let result: FactorEvaluation?
        let isLoading: Bool

        var body: some View {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 130), spacing: 10)], spacing: 10) {
                if isLoading {
                    ForEach(0..<6) { _ in
                        Color.clear.frame(height: 76)
                    }
                } else if let ev = result {
                    Group {
                        MetricTile(label: "Rank IC", value: String(format: "%+.3f", ev.meanRankIc), color: QB.signColor(ev.meanRankIc))
                        MetricTile(label: "Rank ICIR", value: String(format: "%.2f", ev.rankIcir))
                        MetricTile(label: "IC > 0", value: QB.pct(ev.icPositiveRatio, digits: 0))
                        MetricTile(label: String(localized: "多空年化"), value: QB.signedPct(ev.longShortCagr, digits: 1), color: QB.signColor(ev.longShortCagr))
                        MetricTile(label: String(localized: "日均换手"), value: QB.pct(ev.avgDailyTurnover, digits: 1))
                        MetricTile(label: String(localized: "预测期"), value: String(localized: "\(ev.forwardDays) 日"))
                    }
                    .frame(height: 76)
                }
            }
            .overlay {
                if isLoading { EvaluationProgress() }
            }
        }
    }

    private struct EvaluationProgress: View {
        @State private var delayed = false

        var body: some View {
            VStack {
                ProgressView().controlSize(.small)
                if delayed {
                    Text("首次计算可能需要几秒").font(.caption).foregroundStyle(.secondary)
                }
            }
            .task {
                try? await Task.sleep(for: .seconds(5))
                if !Task.isCancelled { delayed = true }
            }
        }
    }

    private var charts: some View {
        VStack(alignment: .leading, spacing: 14) {
            ChartCard(title: String(localized: "分组净值")) {
                HStack(spacing: 12) {
                    ForEach(0..<5, id: \.self) { i in
                        LegendItem(label: "Q\(i + 1)", color: quantileColors[i])
                    }
                }
            } content: {
                NativeChart(model: quantileChart, title: String(localized: "分组净值"))
                    .equatable()
                    .frame(height: 260)
            }

            HStack(alignment: .top, spacing: 14) {
                ChartCard(title: String(localized: "月度 Rank IC")) {
                    EmptyView()
                } content: {
                    NativeChart(model: icChart, title: String(localized: "月度 Rank IC"))
                        .equatable()
                        .frame(height: 180)
#if DEBUG
                        .layoutProbe("factor-monthly-ic-chart")
#endif
                }
                ChartCard(title: String(localized: "分组年化")) {
                    EmptyView()
                } content: {
                    NativeChart(model: annualizedChart, title: String(localized: "分组年化"))
                        .equatable()
                        .frame(height: 180)
                }
            }
        }
    }

    private func monthlyIc(_ ev: FactorEvaluation, palette: PriceColorMode) -> [NativeChartModel.Bar] {
        var groups: [String: (sum: Double, count: Int)] = [:]
        for point in ev.icSeries where point.value.isFinite {
            let key = String(point.date.prefix(7))
            let group = groups[key, default: (0, 0)]
            groups[key] = (group.sum + point.value, group.count + 1)
        }
        return groups.keys.sorted().compactMap { key in
            guard let date = QB.date(key + "-01"), let group = groups[key] else { return nil }
            let value = group.sum / Double(group.count)
            return .init(point: .init(date: date, value: value), color: value >= 0 ? palette.gainColor : palette.lossColor)
        }
    }

    static func quantileTimeStyle(curves: [QuantileCurve], timezone: String?) -> QB.BarTimeStyle {
        // The evaluation request and response have no timeframe. A timestamp label can include midnight.
        let hasTime = curves.contains { curve in
            curve.points.contains { $0.date.utf8.count > 10 && QB.date($0.date) != nil }
        }
        guard hasTime else { return .date }
        return .intraday(timezone.flatMap(TimeZone.init(identifier:)) ?? .gmt)
    }

    private func refreshCachedEval() {
        guard let ev = appState.factorEval else {
            quantileChart = NativeChartModel(yAxis: .multiple)
            icChart = NativeChartModel(yAxis: .fixed2)
            annualizedChart = NativeChartModel(yAxis: .percent(digits: 0))
            return
        }
        let lines: [NativeChartModel.Line] = (1...5).compactMap { quantile in
            guard let curve = ev.quantileCurves.first(where: { $0.quantile == quantile }) else { return nil }
            let points = curve.points.compactMap { point in
                QB.date(point.date).map { NativeChartModel.Point(date: $0, value: point.value) }
            }.sorted { $0.x < $1.x }
            return .init(points: points, color: quantileColors[quantile - 1],
                         width: quantile == 5 ? 2 : 1.5, name: curve.label)
        }
        let series = String(localized: "系列") + " " + ev.quantileCurves.map(\.label).joined(separator: ", ")
        let timeStyle = Self.quantileTimeStyle(curves: ev.quantileCurves, timezone: appState.sourceTimezone(ev.sourceId))
        quantileChart = NativeChartModel(lines: lines, yAxis: .multiple, timeAxisGranularity: timeStyle,
                                         accessibilityContext: [series])

        let palette = PriceColorMode(rawValue: priceColorRaw) ?? .greenUp
        icChart = NativeChartModel(bars: monthlyIc(ev, palette: palette),
                                   rule: .init(y: ev.meanRankIc, dash: [4, 3]),
                                   yAxis: .fixed2, includesZero: true, barInterval: 28 * 86_400,
                                   accessibilityContext: [String(localized: "月份"), String(localized: "IC")])

        let values = ev.quantileCagr.prefix(5)
        let bars: [NativeChartModel.Bar] = values.enumerated().map { index, value in
            .init(point: .init(x: Double(index), y: value), color: quantileColors[index],
                  radius: 3, annotation: value.isFinite ? QB.pct(value, digits: 1) : nil)
        }
        annualizedChart = NativeChartModel(bars: bars, xAxis: .categories(values.indices.map { "Q\($0 + 1)" }),
                                           yAxis: .percent(digits: 0), includesZero: true,
                                           accessibilityContext: [String(localized: "分组")])
    }
}

struct FactorRow: View, Equatable {
    let factor: FactorSpec
    var isComparing: Bool = false
    var isIncludedInCompare: Bool = false
    var canToggleCompare: Bool = true
    var onToggleCompare: () -> Void = {}
    @State private var isHovered = false

    // The comparison action is bound to the factor ID for the lifetime of this page.
    static func == (lhs: Self, rhs: Self) -> Bool {
        lhs.factor.id == rhs.factor.id
            && lhs.factor.createdBy == rhs.factor.createdBy
            && lhs.factor.name == rhs.factor.name
            && lhs.factor.categoryTag == rhs.factor.categoryTag
            && lhs.isComparing == rhs.isComparing
            && lhs.isIncludedInCompare == rhs.isIncludedInCompare
            && lhs.canToggleCompare == rhs.canToggleCompare
    }

    var body: some View {
        HStack(alignment: .center, spacing: 8) {
            VStack(alignment: .leading, spacing: 3) {
                HStack(alignment: .firstTextBaseline) {
                    Text(verbatim: factor.name)
                        .font(.body.weight(.medium))
                        .lineLimit(1)
                    CreatorBadge(creator: factor.createdBy)
                    Spacer()
                    Text(verbatim: FactorCategory.name(factor.categoryTag))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Text(verbatim: factor.id)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
            }
            HoverCompareToggle(
                isIncluded: isComparing && isIncludedInCompare,
                isVisible: canToggleCompare && (isHovered || isComparing),
                action: onToggleCompare
            )
            .opacity(canToggleCompare ? 1 : 0)
            .allowsHitTesting(canToggleCompare)
            .accessibilityHidden(!canToggleCompare)
        }
        .padding(.vertical, 4)
        .contentShape(Rectangle())
        .onHover { isHovered = $0 }
    }

}

struct NewFactorSheet: View {
    enum SourceMode: String, CaseIterable, Identifiable {
        case dsl = "DSL 公式"
        case artifact = "外部文件"

        var label: String {
            switch self {
            case .dsl: return String(localized: "DSL 公式")
            case .artifact: return String(localized: "外部文件")
            }
        }
        var id: String { rawValue }
    }

    struct OperatorToken: Identifiable {
        var id: String { name }
        let name: String
        let snippet: String
        let usage: String
    }

    static let operators: [OperatorToken] = [
        OperatorToken(name: "cs_zscore", snippet: "cs_zscore()", usage: String(localized: "cs_zscore(x) — 截面标准化")),
        OperatorToken(name: "cs_rank", snippet: "cs_rank()", usage: String(localized: "cs_rank(x) — 截面分位排名 [0, 1]")),
        OperatorToken(name: "cs_demean", snippet: "cs_demean()", usage: String(localized: "cs_demean(x) — 截面去均值")),
        OperatorToken(name: "ts_ret", snippet: "ts_ret(close, 20)", usage: String(localized: "ts_ret(x, n) — n 期收益率")),
        OperatorToken(name: "ts_mean", snippet: "ts_mean(close, 20)", usage: String(localized: "ts_mean(x, n) — 滚动均值")),
        OperatorToken(name: "ts_ema", snippet: "ts_ema(close, 20)", usage: String(localized: "ts_ema(x, n) — 指数移动平均")),
        OperatorToken(name: "ts_std", snippet: "ts_std(ret, 20)", usage: String(localized: "ts_std(x, n) — 滚动标准差")),
        OperatorToken(name: "ts_max", snippet: "ts_max(high, 60)", usage: String(localized: "ts_max(x, n) — 滚动最大值")),
        OperatorToken(name: "ts_min", snippet: "ts_min(low, 60)", usage: String(localized: "ts_min(x, n) — 滚动最小值")),
        OperatorToken(name: "ts_rank", snippet: "ts_rank(close, 20)", usage: String(localized: "ts_rank(x, n) — 时序分位排名")),
        OperatorToken(name: "ts_corr", snippet: "ts_corr(close, volume, 20)", usage: String(localized: "ts_corr(x, y, n) — 滚动相关系数")),
        OperatorToken(name: "ts_delay", snippet: "ts_delay(close, 1)", usage: String(localized: "ts_delay(x, n) — 历史滞后 n 期")),
        OperatorToken(name: "where", snippet: "where(ret > 0, ret, 0)", usage: String(localized: "where(cond, a, b) — 条件分支")),
        OperatorToken(name: "clip", snippet: "clip(ret, -0.1, 0.1)", usage: String(localized: "clip(x, lo, hi) — 区间截断")),
        OperatorToken(name: "abs", snippet: "abs()", usage: String(localized: "abs(x) — 绝对值")),
        OperatorToken(name: "log", snippet: "log()", usage: String(localized: "log(x) — 自然对数")),
    ]

    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool
    @State private var mode: SourceMode = .dsl
    @State private var newId = ""
    @State private var newName = ""
    @State private var newCategory = ""
    @State private var newExpr = "cs_zscore(ts_ret(close, 10))"
    @State private var filePath = ""
    @State private var dateCol = "date"
    @State private var symbolCol = "symbol"
    @State private var valueCol = "value"
    @State private var errorMsg: String?
    @State private var isSaving = false

    private var availableFields: [String] {
        var base = ["close", "ret", "adv20", "volume", "vwap", "open", "high", "low", "dividend"]
        let allSources = appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
        let extras = Set(allSources.filter(\.isActive).flatMap(\.fields)).subtracting(DataView.barFields).sorted()
        base.append(contentsOf: extras)
        return base
    }

    private var canSubmit: Bool {
        guard !isSaving, !newId.trimmingCharacters(in: .whitespaces).isEmpty, categoryError == nil else { return false }
        switch mode {
        case .dsl: return !newExpr.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
        case .artifact: return !filePath.trimmingCharacters(in: .whitespaces).isEmpty
        }
    }

    private var categoryError: String? {
        do {
            _ = try FactorCategory.validatedTag(newCategory)
            return nil
        } catch {
            return error.localizedDescription
        }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 16) {
            HStack {
                Text("新建因子").font(.title3.weight(.semibold))
                Spacer()
                Picker("来源", selection: $mode) {
                    ForEach(SourceMode.allCases) { m in
                        Text(m.label).tag(m)
                    }
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .fixedSize()
            }

            Form {
                TextField("ID", text: $newId, prompt: Text("例如 mom_10"))
                TextField("名称", text: $newName, prompt: Text("可选，默认同 ID"))
                VStack(alignment: .leading, spacing: 5) {
                    TextField("分类", text: $newCategory, prompt: Text("可选，默认自定义"), axis: .vertical)
                        .lineLimit(1)
                    ScrollView(.horizontal, showsIndicators: false) {
                        HStack(spacing: 5) {
                            ForEach(FactorCategory.presets, id: \.key) { preset in
                                Button {
                                    newCategory = preset.key
                                } label: {
                                    Text(preset.name)
                                        .font(.caption)
                                        .padding(.horizontal, 8)
                                        .padding(.vertical, 3)
                                        .background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 5))
                                }
                                .buttonStyle(.plain)
                            }
                        }
                    }
                    if let categoryError {
                        Text(categoryError).font(.caption).foregroundStyle(QB.statusError)
                    }
                }

                if mode == .dsl {
                    TextField("表达式", text: $newExpr, axis: .vertical)
                        .lineLimit(2...5)
                        .font(.body.monospaced())
                } else {
                    HStack {
                        TextField("文件路径", text: $filePath, prompt: Text("Parquet 或 CSV 信号文件路径"))
                            .font(.callout.monospaced())
                        Button("选择…") {
                            if let p = pickFile() { filePath = p }
                        }
                    }
                    LabeledContent("列名映射") {
                        HStack(spacing: 8) {
                            TextField("日期", text: $dateCol).font(.callout.monospaced())
                            TextField("标的", text: $symbolCol).font(.callout.monospaced())
                            TextField("数值", text: $valueCol).font(.callout.monospaced())
                        }
                    }
                }
            }
            .formStyle(.columns)

            if mode == .dsl {
                VStack(alignment: .leading, spacing: 8) {
                    tokenStrip(title: String(localized: "字段"), items: availableFields.map { ($0, $0, String(localized: "字段 \($0)")) })
                    tokenStrip(title: String(localized: "算子"), items: Self.operators.map { ($0.name, $0.snippet, $0.usage) })
                }
            }

            if let errorMsg {
                Text(errorMsg)
                    .font(.callout)
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }
                    .keyboardShortcut(.cancelAction)
                Button(isSaving ? String(localized: "注册中…") : String(localized: "注册并评估")) { Task { await save() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(!canSubmit)
            }
        }
        .padding(20)
        .frame(width: 560)
        .task {
            if appState.sources.isEmpty {
                await appState.loadSources()
            }
        }
    }

    private func tokenStrip(title: String, items: [(String, String, String)]) -> some View {
        HStack(spacing: 8) {
            Text(title)
                .font(.caption)
                .foregroundStyle(.secondary)
                .frame(width: 30, alignment: .leading)
            ScrollView(.horizontal, showsIndicators: false) {
                HStack(spacing: 5) {
                    ForEach(items, id: \.0) { label, snippet, helpText in
                        Button {
                            insertToken(snippet)
                        } label: {
                            Text(label)
                                .font(.caption.monospaced())
                                .padding(.horizontal, 8)
                                .padding(.vertical, 3)
                                .background(.fill.quaternary, in: Capsule())
                        }
                        .buttonStyle(.plain)
                        .help(helpText)
                    }
                }
            }
        }
    }

    private func insertToken(_ snippet: String) {
        let trimmed = newExpr.trimmingCharacters(in: .whitespacesAndNewlines)
        if trimmed.isEmpty {
            newExpr = snippet
        } else if newExpr.hasSuffix("(") || newExpr.hasSuffix(" ") || newExpr.hasSuffix(",") {
            newExpr += snippet
        } else {
            newExpr += " " + snippet
        }
    }

    private func pickFile() -> String? {
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = false
        panel.allowsMultipleSelection = false
        return panel.runModal() == .OK ? panel.url?.path : nil
    }

    private func save() async {
        guard canSubmit else { return }
        let category: String?
        do {
            category = try FactorCategory.validatedTag(newCategory)
        } catch {
            errorMsg = error.localizedDescription
            return
        }
        isSaving = true
        defer { isSaving = false }
        let trimmedId = newId.trimmingCharacters(in: .whitespaces)
        let src: FactorSource
        switch mode {
        case .dsl:
            src = FactorSource(type: "dsl", expression: newExpr)
        case .artifact:
            src = FactorSource(
                type: "artifact",
                path: filePath.trimmingCharacters(in: .whitespaces),
                dateCol: dateCol.isEmpty ? "date" : dateCol,
                symbolCol: symbolCol.isEmpty ? "symbol" : symbolCol,
                valueCol: valueCol.isEmpty ? "value" : valueCol
            )
        }
        let spec = FactorSpec(
            id: trimmedId,
            name: newName.isEmpty ? trimmedId : newName,
            version: "1.0.0",
            category: category,
            source: src,
            tags: ["ui"],
            description: "",
            createdBy: "human:ui"
        )
        let generation = appState.workspaceGeneration
        do {
            _ = try await appState.client.registerFactor(spec)
            guard appState.isCurrentGeneration(generation) else { return }
            appState.factorDataDidChange()
            isPresented = false
            errorMsg = nil
            await appState.refreshAll()
            guard appState.isCurrentGeneration(generation) else { return }
            await appState.evaluateSelectedFactor(factorId: spec.id)
        } catch {
            errorMsg = error.localizedDescription
        }
    }
}

// MARK: - 定义

/// What the factor is, as facts: name, formula, fields it reads, type.
private struct FactorDefinition: View {
    let factor: FactorSpec

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            HStack(alignment: .firstTextBaseline, spacing: 10) {
                Text(verbatim: factor.name)
                    .font(.largeTitle.weight(.semibold))
                    .textSelection(.enabled)
                CreatorBadge(creator: factor.createdBy, style: .detail)
                Text(verbatim: FactorCategory.name(factor.categoryTag))
                    .font(.callout.weight(.medium))
                    .foregroundStyle(Color.accentColor)
                    .padding(.horizontal, 9)
                    .padding(.vertical, 3)
                    .background(Color.accentColor.opacity(0.14), in: RoundedRectangle(cornerRadius: 5))
                Spacer()
                Text(verbatim: factor.id)
                    .font(.callout.monospaced())
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                LabelArchiveButton(key: factor.labelKey)
            }

            LabelEditor(key: factor.labelKey)
                .id(factor.labelKey)

            if let expr = factor.source.expression {
                Text(verbatim: expr)
                    .font(.system(.title3, design: .monospaced))
                    .lineSpacing(4)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(16)
                    .formulaSurface()
            } else if let path = factor.source.path {
                Text(verbatim: path)
                    .font(.body.monospaced())
                    .textSelection(.enabled)
                    .padding(16)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .formulaSurface()
            }

            FlowLayout {
                FactTag(text: factor.isCrossSectional ? String(localized: "截面") : String(localized: "时序"))
                ForEach(factor.requires ?? [], id: \.self) { field in
                    FactTag(text: field, mono: true, truncates: true)
                }
            }
        }
    }
}

// MARK: - Building blocks

private struct ChartCard<Accessory: View, Content: View>: View {
    let title: String
    @ViewBuilder let accessory: () -> Accessory
    @ViewBuilder let content: () -> Content

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(title).font(.headline)
                Spacer(minLength: 8)
                accessory()
            }
            content()
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }
}
