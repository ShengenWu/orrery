import AppKit
import SwiftUI

/// 因子: what the factor is (定义, independent of data) above how it did on one dataset (表现).
struct FactorsView: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue
    @State private var panelWarmer: PanelWarmer?
    @State private var scopeMenusWidth: CGFloat = 0
    @State private var scopeWindowWidth: CGFloat = 0
    @State private var pickedHorizon: (key: FactorEvaluationKey, days: Int)?
    @State private var sidebarQuery = ""
    @State private var sidebarTag: String?
    @State private var classicLibrary: ClassicFactorLibrary
    @State private var catalogRetry = 0
    @State private var quantileChart = NativeChartModel(yAxis: .multiple)
    @State private var icChart = NativeChartModel(yAxis: .fixed2)
    @State private var annualizedChart = NativeChartModel(yAxis: .percent(digits: 0))

    @Environment(\.colorScheme) private var scheme
    @Environment(\.factorPageBundle) private var bundle
    private let quantilePointer: NativeChart.Pointer

    init(quantilePointer: NativeChart.Pointer? = nil, classicLibrary: ClassicFactorLibrary? = nil) {
        self.quantilePointer = quantilePointer ?? NativeChart.Pointer()
        _classicLibrary = State(initialValue: classicLibrary ?? ClassicFactorLibrary())
    }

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

    private var selectedHorizon: FactorHorizon? {
        guard let display = displayedEvaluation else { return nil }
        let days = pickedHorizon?.key == display.key ? pickedHorizon?.days : nil
        return display.result.horizon(days ?? display.result.primaryHorizon)
    }

    private struct PanelWarmRequest: Equatable {
        let scope: FactorEvaluationScope
        let baseURL: URL
    }

    private var registeredSources: [SourceInfo] {
        appState.sources.isEmpty ? appState.workspace?.sources ?? [] : appState.sources
    }

    private var panelWarmRequest: PanelWarmRequest? {
        guard appState.factorPageSection == .mine,
              appState.isConnected, appState.client.isReady, !appState.isSwitchingWorkspace,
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
        ResizableSidebar(.factors) {
            VStack(spacing: 0) {
                Picker(selection: Binding(get: { appState.factorPageSection }, set: selectSection)) {
                    Text("我的", bundle: bundle).tag(FactorPageSection.mine)
                    Text("经典库", bundle: bundle).tag(FactorPageSection.classic)
                } label: {
                    Text("因子范围", bundle: bundle)
                }
                .pickerStyle(.segmented)
                .labelsHidden()
                .padding(.horizontal, 12)
                .padding(.top, 8)
#if DEBUG
                .layoutProbe("factor-page-section")
#endif
                if appState.factorPageSection == .classic {
                    ClassicCatalogSidebar(
                        entries: classicLibrary.entries(for: catalogScope),
                        selection: Binding(get: { classicLibrary.selectedId }, set: classicLibrary.select),
                        error: classicLibrary.catalogError(for: catalogScope),
                        isLoading: classicLibrary.loadingCatalog == catalogScope,
                        retry: { catalogRetry += 1 }
                    )
                } else {
                    mySidebar
                }
            }
        } detail: {
            ScrollView {
                if appState.factorPageSection == .classic {
                    classicDetail
                } else if appState.initialLoadDone && appState.factors.isEmpty {
                    emptyState
                        .padding(.top, 120)
                } else if comparing {
                    detailBody {
                        scopeControls
                        FactorCompareView()
                    }
                } else if let factor = selectedFactor {
                    detailBody {
                        FactorDefinition(factor: factor)
                        Divider()
                        performance(factor)
                    }
                } else {
                    ContentUnavailableView("选择一个因子", systemImage: "function")
                        .padding(.top, 120)
                }
            }
            .frame(maxWidth: .infinity)
        }
        .task(id: catalogLoad) {
            guard let catalogLoad else { return }
            await classicLibrary.load(catalogLoad.scope, client: appState.client)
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
        .onDisappear { classicLibrary.abandonPendingTrial() }
        .onChange(of: appState.factorPageSection) { _, section in
            if section == .mine { classicLibrary.abandonPendingTrial() }
            refreshCachedEval()
        }
        .onChange(of: displayedEvaluation?.result) { _, _ in refreshCachedEval() }
        .onChange(of: selectedHorizon) { _, _ in refreshCachedEval() }
        .onChange(of: displayedEvaluation?.key) { _, key in
            if pickedHorizon?.key != key { pickedHorizon = nil }
        }
        .onChange(of: catalogScope) { _, _ in classicLibrary.invalidateTrial() }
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
            classicLibrary.select(nil)
            classicLibrary.universeId = nil
            classicLibrary.sourceId = nil
            classicLibrary.window = .all
        }
    }

    private func selectSection(_ section: FactorPageSection) {
        if section == .mine { classicLibrary.abandonPendingTrial() }
        appState.factorPageSection = section
    }

    @ViewBuilder
    private var mySidebar: some View {
        let filtered = SidebarFilter.apply(appState.factors, appState.labels, query: sidebarQuery, tag: sidebarTag)
        LabelSidebarFilter(query: $sidebarQuery, selection: $sidebarTag,
                           items: appState.factors, labels: appState.labels, bundle: bundle)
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

    private func detailBody(@ViewBuilder content: () -> some View) -> some View {
        VStack(alignment: .leading, spacing: 24, content: content)
            .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.detailBody: $0] }
            .padding(.horizontal, Self.detailHorizontalPadding)
            .padding(.vertical, 28)
            .frame(maxWidth: 1000, alignment: .leading)
            .frame(maxWidth: .infinity)
    }

    private struct CatalogLoad: Equatable {
        let scope: ClassicFactorLibrary.CatalogScope
        let retry: Int
    }

    private var classicUniverse: UniverseInfo? {
        appState.workspace?.universe(classicLibrary.universeId) ?? appState.effectiveEvalUniverse
    }

    private var classicSources: [SourceInfo] {
        appState.sources(forMarket: classicUniverse?.market).filter { $0.frequency == "1d" }
    }

    private var classicDefaultSource: String? {
        let primary = appState.primarySource(forMarket: classicUniverse?.market)
        return classicSources.first { $0.id == primary }?.id ?? classicSources.first?.id
    }

    private var catalogScope: ClassicFactorLibrary.CatalogScope {
        let source = classicSources.first { $0.id == classicLibrary.sourceId }?.id ?? classicDefaultSource
        return .init(workspaceGeneration: appState.workspaceGeneration,
                     dataRevision: appState.dataRevision, sourceId: source)
    }

    private var catalogLoad: CatalogLoad? {
        guard appState.factorPageSection == .classic, appState.isConnected, appState.client.isReady,
              !appState.isSwitchingWorkspace, !appState.isWorkspaceHandoff else { return nil }
        return .init(scope: catalogScope, retry: catalogRetry)
    }

    private var classicTrialKey: FactorEvaluationKey? {
        guard let factor = classicLibrary.selected(in: catalogScope), let sourceId = catalogScope.sourceId else { return nil }
        let scope = FactorEvaluationScope(
            workspaceGeneration: catalogScope.workspaceGeneration, dataRevision: catalogScope.dataRevision,
            universeId: classicUniverse?.id, sourceId: sourceId,
            window: classicLibrary.window.range(endingAt: appState.workspaceDataEnd)
        )
        return FactorEvaluationKey(scope: scope, factorId: factor.id)
    }

    private var displayedEvaluation: DisplayedFactorEvaluation? {
        guard appState.factorPageSection == .classic else { return appState.displayedFactorEvaluation }
        guard let factor = classicLibrary.selected(in: catalogScope), let key = classicTrialKey,
              let result = classicLibrary.result(for: key) else { return nil }
        return DisplayedFactorEvaluation(key: key, result: result, factorName: factor.name,
                                         universeName: appState.universeName(result.universeId), window: classicLibrary.window)
    }

    @ViewBuilder
    private var classicDetail: some View {
        if let factor = classicLibrary.selected(in: catalogScope) {
            let adopted = appState.factors.contains { $0.id == factor.id }
            detailBody {
                ClassicFactorDefinition(factor: factor, adopted: adopted,
                                        adopting: classicLibrary.adoptingIds.contains(factor.id),
                                        error: classicLibrary.adoptionError) {
                    Task { await classicLibrary.adopt(factor, appState: appState) }
                }
                Divider()
                classicPerformance(factor)
            }
        } else {
            ContentUnavailableView {
                Label {
                    Text("选择一个经典因子", bundle: bundle)
                } icon: {
                    Image(systemName: "function")
                }
            }
            .padding(.top, 120)
        }
    }

    private func classicPerformance(_ factor: ClassicFactor) -> some View {
        let key = classicTrialKey
        let running = key.map(classicLibrary.isRunning) ?? false
        return VStack(alignment: .leading, spacing: 16) {
            scopeControls
            HStack {
                Button {
                    guard let key else { return }
                    Task { await classicLibrary.tryFactor(factor, key: key, appState: appState) }
                } label: {
                    Text("试跑", bundle: bundle)
                }
                .buttonStyle(.bordered)
                .disabled(!factor.isSupported || key == nil || running || catalogLoad == nil)
                if factor.isSupported && key == nil {
                    Text("试跑需要日线数据源", bundle: bundle).foregroundStyle(.secondary)
                }
                if running { ProgressView().controlSize(.small) }
            }
            if let error = classicLibrary.trialError ?? selectedHorizon?.error {
                Label(error, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
            }
            if let display = displayedEvaluation {
                EvaluationMetrics(horizon: selectedHorizon, isLoading: false, bundle: bundle)
                charts(display)
            }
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
                EvaluationMetrics(horizon: selectedHorizon, isLoading: isLoading, bundle: bundle)
                    .opacity(isPrevious && !isLoading ? 0.5 : 1)
            }
            if let display {
                charts(display)
                    .opacity(isLoading ? 0.15 : (isPrevious ? 0.5 : 1))
                    .blur(radius: isLoading ? 2 : 0)
                    .allowsHitTesting(!isLoading)
                    .accessibilityHidden(isLoading)
            }
        }
    }

    /// My factors retain live evaluation on scope changes. The library waits for the trial action.
    private var scopeControls: some View {
        let isClassic = appState.factorPageSection == .classic
        let universe = isClassic ? classicUniverse : appState.effectiveEvalUniverse
        let sources = isClassic ? classicSources : appState.sources(forMarket: universe?.market)
        let primary = isClassic ? classicDefaultSource : appState.defaultEvalSourceId
        let universePicker = Picker(selection: Binding(
            get: { universe?.id },
            set: { id in
                if isClassic {
                    classicLibrary.universeId = id
                    classicLibrary.sourceId = nil
                    classicLibrary.invalidateTrial()
                } else {
                    appState.evalUniverseId = id
                    appState.evalSourceId = nil
                    reevaluate()
                }
            }
        )) {
            ForEach(appState.workspace?.universes ?? []) { u in Text(verbatim: u.name).tag(Optional(u.id)) }
        } label: {
            Text("标的池", bundle: bundle)
        }
        .fixedSize()
        let sourcePicker = Picker(selection: Binding(
            get: { isClassic ? sources.first { $0.id == classicLibrary.sourceId }?.id : appState.evalSourceId },
            set: { id in
                if isClassic {
                    classicLibrary.sourceId = id
                    classicLibrary.invalidateTrial()
                } else {
                    appState.evalSourceId = id
                    reevaluate()
                }
            }
        )) {
            Text(verbatim: appState.sourceName(primary)).tag(String?.none)
            ForEach(sources.filter { $0.id != primary }) { s in Text(verbatim: s.name).tag(Optional(s.id)) }
        } label: {
            Text("数据源", bundle: bundle)
        }
        .fixedSize()
        let windowPicker = Picker(selection: Binding(
            get: { isClassic ? classicLibrary.window : appState.evalWindow },
            set: { window in
                if isClassic {
                    classicLibrary.window = window
                    classicLibrary.invalidateTrial()
                } else {
                    appState.evalWindow = window
                    reevaluate()
                }
            }
        )) {
            ForEach(EvalWindow.allCases) { Text($0.label(in: bundle)).tag($0) }
        } label: {
            Text("时间窗", bundle: bundle)
        }
        .pickerStyle(.segmented)
        .fixedSize()
        .onGeometryChange(for: CGFloat.self, of: { $0.size.width }) { scopeWindowWidth = $0 }
#if DEBUG
        .layoutProbe("factor-scope-window")
#endif
        let isLoading = !isClassic && comparing && appState.isCorrelating
        let menuRow = HStack(spacing: ScopeLayout.spacing) {
            universePicker
            sourcePicker
        }
        .fixedSize(horizontal: true, vertical: false)
        // User-defined names can outgrow either row. Keep both menus reachable within its width.
        let menus = ScrollView(.horizontal) {
            menuRow
                .onGeometryChange(for: CGFloat.self, of: { $0.size.width }) { scopeMenusWidth = $0 }
#if DEBUG
                .layoutProbe("factor-scope-menu-content")
#endif
        }
#if DEBUG
        .transformAnchorPreference(key: LayoutProbeKey.self, value: .bounds) {
            $0["factor-scope-menu-viewport"] = LayoutProbe(anchor: $1)
        }
#endif

        return ScopeLayout(idealMenuWidth: scopeMenusWidth, idealWindowWidth: scopeWindowWidth) {
            menus
            windowPicker
            if isLoading {
                ProgressView().controlSize(.small).fixedSize()
            } else {
                Color.clear.frame(width: 0, height: 0).accessibilityHidden(true)
            }
        }
    }

    private struct ScopeLayout: Layout {
        static let spacing: CGFloat = 16
        let idealMenuWidth: CGFloat
        let idealWindowWidth: CGFloat

        func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
            arrangement(for: proposal.width, subviews: subviews).size
        }

        func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
            let layout = arrangement(for: bounds.width, subviews: subviews)
            for (view, frame) in zip(subviews, layout.frames) {
                view.place(at: CGPoint(x: bounds.minX + frame.minX, y: bounds.minY + frame.minY),
                           anchor: .topLeading, proposal: ProposedViewSize(frame.size))
            }
        }

        private func arrangement(for availableWidth: CGFloat?, subviews: Subviews) -> (size: CGSize, frames: [CGRect]) {
            let window = subviews[1].sizeThatFits(.unspecified)
            let progress = subviews[2].sizeThatFits(.unspecified)
            let windowWidth = max(idealWindowWidth, window.width)
            let trailing = windowWidth + (progress.width > 0 ? Self.spacing + progress.width : 0)
            let idealWidth = idealMenuWidth + Self.spacing + trailing
            let width = availableWidth.flatMap { $0.isFinite ? max(0, $0) : nil } ?? idealWidth
            // Measure the fixed-size controls in their actual styles before committing to one row.
            let singleRow = idealMenuWidth > 0 && idealWindowWidth > 0
                && idealWidth.rounded(.up) <= width.rounded(.down)
            let menusWidth = singleRow ? width - Self.spacing - trailing : width
            let menuSize = subviews[0].sizeThatFits(ProposedViewSize(width: menusWidth, height: nil))
            let controlsHeight = max(window.height, progress.height)
            let controlsCenterY = singleRow ? max(menuSize.height, controlsHeight) / 2 : menuSize.height + 8 + controlsHeight / 2
            let menuY = singleRow ? controlsCenterY - menuSize.height / 2 : 0
            let windowX = singleRow ? menusWidth + Self.spacing : 0
            let totalHeight = controlsCenterY + (singleRow ? controlsCenterY : controlsHeight / 2)
            return (
                CGSize(width: width, height: totalHeight),
                [
                    CGRect(x: 0, y: menuY, width: menusWidth, height: menuSize.height),
                    CGRect(origin: CGPoint(x: windowX, y: controlsCenterY - window.height / 2), size: window),
                    CGRect(origin: CGPoint(x: width - progress.width, y: controlsCenterY - progress.height / 2), size: progress),
                ]
            )
        }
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
        @Environment(\.factorPageBundle) private var bundle
        let isLoading: Bool
        let values: Values?
        let rankIcBadge: String?

        struct Values {
            let rankIc: String
            let rankIcir: String
            let icPositiveRatio: String
            let longShortAnnual: String
            let turnover: String
            let days: String
            let rankIcColor: Color
            let longShortAnnualColor: Color

            init(rankIc: Double?, rankIcir: Double?, icPositiveRatio: Double?, longShortAnnual: Double?,
                 turnover: Double?, days: Int, bundle: Bundle = .main) {
                self.rankIc = rankIc.map { String(format: "%+.3f", $0) } ?? "—"
                self.rankIcir = rankIcir.map { String(format: "%.2f", $0) } ?? "—"
                self.icPositiveRatio = icPositiveRatio.map { QB.pct($0, digits: 0) } ?? "—"
                self.longShortAnnual = longShortAnnual.map { QB.signedPct($0, digits: 1) } ?? "—"
                self.turnover = turnover.map { QB.pct($0, digits: 1) } ?? "—"
                self.days = String(localized: "\(days) 日", bundle: bundle)
                rankIcColor = rankIc.map(QB.signColor) ?? .primary
                longShortAnnualColor = longShortAnnual.map(QB.signColor) ?? .primary
            }
        }

        init(horizon: FactorHorizon?, isLoading: Bool, bundle: Bundle = .main) {
            self.isLoading = isLoading
            let available = horizon?.error == nil ? horizon : nil
            values = horizon.map {
                Values(rankIc: available?.rankIc, rankIcir: available?.rankIcir,
                       icPositiveRatio: available?.icPositiveRatio, longShortAnnual: available?.longShortAnnual,
                       turnover: available?.turnover, days: $0.days, bundle: bundle)
            }
            rankIcBadge = available?.rankIcTStatNW.map { String(format: "t=%.2f", $0) }
        }

#if DEBUG
        // The existing layout test supplies a presentation fixture using the single-evaluation model.
        init(result: FactorEvaluation?, isLoading: Bool) {
            self.isLoading = isLoading
            values = result.map {
                Values(rankIc: $0.meanRankIc, rankIcir: $0.rankIcir, icPositiveRatio: $0.icPositiveRatio,
                       longShortAnnual: $0.longShortCagr, turnover: $0.avgDailyTurnover, days: $0.forwardDays)
            }
            rankIcBadge = nil
        }
#endif

        var body: some View {
            LazyVGrid(columns: [GridItem(.adaptive(minimum: 130), spacing: 10)], spacing: 10) {
                if isLoading {
                    ForEach(0..<6) { _ in
                        Color.clear.frame(height: 76)
                    }
                } else if let values {
                    Group {
                        MetricTile(label: "Rank IC", value: values.rankIc, color: values.rankIcColor)
                            .overlay(alignment: .topTrailing) {
                                if let rankIcBadge {
                                    Text(rankIcBadge)
                                        .font(.system(.caption, design: .monospaced))
                                        .foregroundStyle(.secondary)
                                        .lineLimit(1)
                                        .minimumScaleFactor(0.7)
                                        .frame(maxWidth: 58, alignment: .trailing)
                                        .padding(.top, 8)
                                        .padding(.trailing, 10)
                                        .accessibilityIdentifier("factor-rank-ic-t-stat")
#if DEBUG
                                        .layoutProbe("factor-rank-ic-t-stat", titles: [rankIcBadge])
#endif
                                }
                            }
                        MetricTile(label: "Rank ICIR", value: values.rankIcir)
                        MetricTile(label: "IC > 0", value: values.icPositiveRatio)
                        MetricTile(label: String(localized: "多空年化", bundle: bundle), value: values.longShortAnnual, color: values.longShortAnnualColor)
                        MetricTile(label: String(localized: "日均换手", bundle: bundle), value: values.turnover)
                        MetricTile(label: String(localized: "预测期", bundle: bundle),
                                   value: values.days)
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

    private func charts(_ display: DisplayedFactorEvaluation) -> some View {
        VStack(alignment: .leading, spacing: 14) {
            ChartCard(title: String(localized: "分组净值", bundle: bundle)) {
                HStack(spacing: 12) {
                    ForEach(0..<5, id: \.self) { i in
                        LegendItem(label: "Q\(i + 1)", color: quantileColors[i])
                    }
                }
            } content: {
                NativeChart(model: quantileChart, title: String(localized: "分组净值", bundle: bundle), pointer: quantilePointer)
                    .equatable()
                    .frame(height: 260)
                    .accessibilityIdentifier("factor-quantile-chart")
#if DEBUG
                    .layoutProbe("factor-quantile-chart", titles: [quantileChart.accessibilityValue])
#endif
                Divider()
                HorizonStrip(batch: display.result, selectedDays: selectedHorizon?.days ?? display.result.primaryHorizon) { days in
                    pickedHorizon = (display.key, days)
                }
#if DEBUG
                .transformAnchorPreference(key: LayoutProbeKey.self, value: .bounds) {
                    $0["factor-horizon-strip"] = LayoutProbe(anchor: $1)
                }
#endif
            }

            HStack(alignment: .top, spacing: 14) {
                ChartCard(title: String(localized: "月度 Rank IC", bundle: bundle)) {
                    EmptyView()
                } content: {
                    NativeChart(model: icChart, title: String(localized: "月度 Rank IC", bundle: bundle))
                        .equatable()
                        .frame(height: 180)
                        .accessibilityIdentifier("factor-monthly-ic-chart")
#if DEBUG
                        .layoutProbe("factor-monthly-ic-chart", titles: [icChart.accessibilityValue])
#endif
                }
                ChartCard(title: String(localized: "分组年化", bundle: bundle)) {
                    EmptyView()
                } content: {
                    NativeChart(model: annualizedChart, title: String(localized: "分组年化", bundle: bundle))
                        .equatable()
                        .frame(height: 180)
                        .accessibilityIdentifier("factor-annualized-chart")
#if DEBUG
                        .layoutProbe("factor-annualized-chart", titles: [annualizedChart.accessibilityValue])
#endif
                }
            }
        }
    }

    static func monthlyRankIc(_ ev: FactorHorizon, palette: PriceColorMode) -> [NativeChartModel.Bar] {
        var groups: [String: (sum: Double, count: Int)] = [:]
        for point in ev.rankIcSeries where point.value.isFinite {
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
        // Intraday points can include midnight, so also check the date label's time component.
        let hasTime = curves.contains { curve in
            curve.points.contains { $0.date.utf8.count > 10 && QB.date($0.date) != nil }
        }
        guard hasTime else { return .date }
        return .intraday(timezone.flatMap(TimeZone.init(identifier:)) ?? .gmt)
    }

    private func refreshCachedEval() {
        guard let batch = displayedEvaluation?.result, let ev = selectedHorizon, ev.error == nil else {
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
        let timeStyle = Self.quantileTimeStyle(curves: ev.quantileCurves, timezone: appState.sourceTimezone(batch.sourceId))
        quantileChart = NativeChartModel(lines: lines, yAxis: .multiple, timeAxisGranularity: timeStyle,
                                         accessibilityContext: [series])

        let palette = PriceColorMode(rawValue: priceColorRaw) ?? .greenUp
        icChart = NativeChartModel(bars: Self.monthlyRankIc(ev, palette: palette),
                                   rule: ev.rankIc.map { .init(y: $0, dash: [4, 3]) },
                                   yAxis: .fixed2, includesZero: true, barInterval: 28 * 86_400,
                                   accessibilityContext: [String(localized: "月份"), String(localized: "IC")])

        let values = ev.quantileAnnual.prefix(5)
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
    @Environment(\.factorPageBundle) private var bundle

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
                FactTag(text: factor.isCrossSectional ? String(localized: "截面", bundle: bundle)
                    : String(localized: "时序", bundle: bundle))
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
