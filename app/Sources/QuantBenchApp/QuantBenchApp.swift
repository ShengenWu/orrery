import AppKit
import SwiftUI

final class AppDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(.regular)
        NSApplication.shared.activate(ignoringOtherApps: true)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
            NSApplication.shared.activate(ignoringOtherApps: true)
            NSApplication.shared.windows.first?.makeKeyAndOrderFront(nil)
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        true
    }
}

@main
struct QuantBenchApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) var appDelegate
    @StateObject private var appState = AppState()
    @AppStorage("appearanceMode") private var appearanceRaw: String = AppearanceMode.dark.rawValue

    init() {
        NSApplication.shared.setActivationPolicy(.regular)
    }

    private var currentAppearance: AppearanceMode {
        AppearanceMode(rawValue: appearanceRaw) ?? .dark
    }

    var body: some Scene {
        WindowGroup("quant-bench") {
            ContentView()
                .environmentObject(appState)
                .preferredColorScheme(currentAppearance.preferredColorScheme)
                .frame(minWidth: 1180, minHeight: 740)
                .task {
                    await appState.bootstrap()
                }
        }
        .windowStyle(.titleBar)
        .windowToolbarStyle(.unified)

        Settings {
            SettingsView()
                .environmentObject(appState)
                .preferredColorScheme(currentAppearance.preferredColorScheme)
        }
    }
}

@MainActor
final class AppState: ObservableObject {
    let client: EngineClient

    @Published var isConnected = false
    @Published var isAgentLive = false
    /// An Agent is calling tools right now (or did within the last few seconds): drives the window glow.
    @Published var agentWorking = false
    @Published var agentTool: String?
    private var agentCalls = 0
    private var agentIdle: Task<Void, Never>?
    @Published var allowAgentControl = true
    @Published var statusBanner: String?
    @Published var showNewFactor = false
    @Published var showComposer = false

    @Published var workspace: WorkspaceInfo?
    @Published var selectedTab: SidebarTab = .factors

    /// Sources with fields and coverage (probing starts adapters, so this loads with the 数据 page).
    @Published var sources: [SourceInfo] = []
    @Published var isLoadingSources = false

    @Published var factors: [FactorSpec] = []
    @Published var selectedFactorId: String?
    @Published var factorEval: FactorEvaluation?
    @Published var factorEvalError: String?
    @Published var isEvaluating = false
    /// Factor evaluation scope: nil means the workspace default universe / the market's primary source.
    @Published var evalUniverseId: String?
    @Published var evalSourceId: String?
    @Published var evalWindow: EvalWindow = .all
    /// Two or more factors selected: the factor page compares them instead of evaluating one.
    @Published var compareFactorIds: [String] = []
    @Published var factorCorr: FactorCorrelation?
    @Published var factorCorrError: String?
    @Published var isCorrelating = false
    /// Two or more runs selected: the strategy page compares them.
    @Published var compareRunIds: [String] = []

    @Published var runs: [BacktestRunSummary] = []
    @Published var selectedRunId: String?
    @Published var equityCurves: [String: [EquityPoint]] = [:]

    /// Global instrument id shown on the K-line page.
    @Published var selectedSymbol: String = "US:SPY"
    /// nil: the run's source, else the market's primary source.
    @Published var chartSourceId: String?
    @Published var showSymbolSearch = false
    @Published var chartError: String?
    @Published var isLoadingChart = false
    @Published var chartFactorId: String?
    @Published var chartBundle: ChartBundle?
    @Published var chartFocusRange: [String]?
    @Published var selectedTradeId: String?
    @Published var visibleRange: [String]?
    /// Range the human selected on the K-line (Shift-drag or 框选 mode); the Agent reads it from the UI context.
    @Published var brushedRange: [String]?

    @Published var recentAgentLog: [String] = []

    init() {
        let url = ProcessInfo.processInfo.environment["QB_ENGINE_URL"]
            ?? UserDefaults.standard.string(forKey: "engineURL").flatMap { s in
                let t = s.trimmingCharacters(in: .whitespaces)
                guard let u = URL(string: t), u.scheme?.hasPrefix("http") == true, u.host != nil else { return nil }
                return t
            }
            ?? "http://127.0.0.1:17321"
        self.client = EngineClient(baseURLString: url)
    }

    /// The universe factor evaluation runs on (explicit choice, else the workspace default).
    var effectiveEvalUniverse: UniverseInfo? {
        workspace?.universe(evalUniverseId ?? workspace?.defaultUniverse) ?? workspace?.universes.first
    }

    /// Sources usable with a market (same market, daily).
    func sources(forMarket market: String?) -> [SourceInfo] {
        (workspace?.sources ?? []).filter { $0.market == market && $0.frequency == "1d" }
    }

    /// Every source of a market, intraday included (the K-line page can show any of them).
    func chartSources(forMarket market: String?) -> [SourceInfo] {
        (workspace?.sources ?? []).filter { $0.market == market }
    }

    func primarySource(forMarket market: String?) -> String? {
        workspace?.market(market)?.primarySource
    }

    func universeName(_ id: String?) -> String {
        guard let id, !id.isEmpty else { return "—" }
        return workspace?.universe(id)?.name ?? id
    }

    func sourceName(_ id: String?) -> String {
        guard let id, !id.isEmpty else { return "—" }
        return workspace?.source(id)?.name ?? id
    }

    var selectedRun: BacktestRunSummary? {
        runs.first(where: { $0.runId == selectedRunId }) ?? runs.first
    }

    func bootstrap() async {
        await refreshAll()
        client.connectEvents(
            onEvent: { [weak self] data in
                Task { @MainActor in
                    self?.handleEvent(data)
                }
            },
            onStatus: { [weak self] ok in
                Task { @MainActor in
                    self?.isAgentLive = ok
                    if !ok { self?.agentWorking = false }
                }
            }
        )
    }

    func refreshAll() async {
        do {
            let ws = try await client.fetchWorkspace()
            self.workspace = ws
            self.isConnected = true
            if !ws.sources.contains(where: { $0.market == marketOf(selectedSymbol) }),
               let m = ws.markets.first {
                selectedSymbol = m.defaultBenchmark
            }
            self.factors = try await client.fetchFactors()
            if selectedFactorId == nil {
                selectedFactorId = factors.first?.id
            }
            self.runs = try await client.fetchRuns()
            if selectedRunId == nil {
                selectedRunId = runs.first?.runId
            }
            if let rid = selectedRunId {
                await loadEquity(runId: rid)
            }
            if let fid = selectedFactorId {
                await evaluateSelectedFactor(factorId: fid)
            }
            await loadChart()
        } catch {
            self.isConnected = false
            self.statusBanner = "无法连接引擎 (\(client.baseURL.absoluteString))：\(error.localizedDescription)"
        }
    }

    func loadEquity(runId: String) async {
        if let eq = try? await client.fetchEquityCurve(runId: runId) {
            equityCurves[runId] = eq
        }
    }

    /// Whether a run's universe can contain the instrument (same market; listed, for a fixed list).
    func runCanHold(_ run: BacktestRunSummary, _ instrumentId: String) -> Bool {
        guard let u = workspace?.universe(run.universeId) else { return run.universeId == nil }
        if u.market != marketOf(instrumentId) { return false }
        return u.kind != "static" || u.symbols.contains(instrumentId)
    }

    func marketOf(_ instrumentId: String) -> String? {
        instrumentId.split(separator: ":").first.map(String.init)
    }

    func loadSources() async {
        isLoadingSources = true
        defer { isLoadingSources = false }
        if let list = try? await client.fetchSources(probe: true) {
            sources = list
        }
    }

    func evaluateSelectedFactor(factorId: String) async {
        selectedFactorId = factorId
        isEvaluating = true
        defer { isEvaluating = false }
        do {
            factorEval = try await client.evaluateFactor(
                id: factorId,
                universeId: evalUniverseId,
                sourceId: evalSourceId,
                window: evalWindow.range(endingAt: workspaceDataEnd)
            )
            factorEvalError = nil
        } catch {
            factorEval = nil
            factorEvalError = error.localizedDescription
        }
        await syncUiContext()
    }

    func correlateFactors(_ ids: [String]) async {
        compareFactorIds = ids
        isCorrelating = true
        defer { isCorrelating = false }
        do {
            let r = try await client.factorCorrelation(
                ids: ids,
                universeId: evalUniverseId,
                sourceId: evalSourceId,
                window: evalWindow.range(endingAt: workspaceDataEnd)
            )
            guard compareFactorIds == ids else { return }
            factorCorr = r
            factorCorrError = nil
        } catch {
            guard compareFactorIds == ids else { return }
            factorCorr = nil
            factorCorrError = error.localizedDescription
        }
    }

    func compareRuns(_ ids: [String]) async {
        compareRunIds = ids
        for id in ids where equityCurves[id] == nil {
            await loadEquity(runId: id)
        }
    }

    /// Latest date any registered source has (for relative windows); falls back to today.
    private var workspaceDataEnd: String {
        let ends = (sources.isEmpty ? workspace?.sources ?? [] : sources).compactMap { $0.coverage?.dateRange.last }
        return ends.max() ?? QB.dateParser.string(from: Date())
    }

    func loadChart() async {
        guard !selectedSymbol.isEmpty else { return }
        // Cross-sectional sub-chart factors need a universe: the run's, else the evaluation universe.
        let universe = selectedRun?.universeId.flatMap { $0.isEmpty ? nil : $0 } ?? effectiveEvalUniverse?.id
        isLoadingChart = true
        defer { isLoadingChart = false }
        do {
            chartBundle = try await client.fetchChartBundle(
                instrumentId: selectedSymbol,
                sourceId: chartSourceId,
                universeId: universe,
                runId: selectedRunId,
                factorId: chartFactorId
            )
            chartError = nil
        } catch {
            chartError = error.localizedDescription
        }
        await syncUiContext()
    }

    /// Jump to an instrument's K-line (from ⌘K search or an Agent).
    func openInstrument(_ id: String, sourceId: String?) {
        selectedSymbol = id
        chartSourceId = sourceId
        if let run = selectedRun, !runCanHold(run, id) { selectedRunId = nil }
        selectedTab = .chart
        Task { await loadChart() }
    }

    func focusTrade(_ trade: TradeRecord) {
        selectedTradeId = trade.id
        if let date = ISO8601DateFormatter.yyyyMMdd.date(from: trade.date) {
            let cal = Calendar.current
            if let from = cal.date(byAdding: .day, value: -45, to: date),
               let to = cal.date(byAdding: .day, value: 45, to: date) {
                chartFocusRange = [
                    ISO8601DateFormatter.yyyyMMdd.string(from: from),
                    ISO8601DateFormatter.yyyyMMdd.string(from: to)
                ]
            }
        }
        Task { await syncUiContext() }
    }

    func syncUiContext() async {
        let ctx = UiContext(
            activeTab: selectedTab.rawValue,
            sourceId: chartBundle?.sourceId ?? chartSourceId,
            universeId: selectedRun?.universeId ?? effectiveEvalUniverse?.id,
            activeRunId: selectedRunId,
            activeFactorId: selectedFactorId,
            instrumentId: selectedSymbol,
            visibleRange: visibleRange,
            brushedRange: brushedRange,
            selectedTradeId: selectedTradeId
        )
        await client.pushUiContext(ctx)
    }

    private func handleEvent(_ data: Data) {
        guard let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let type = obj["type"] as? String else { return }
        switch type {
        case "factor_registered":
            recentAgentLog.insert("Agent 注册了新因子", at: 0)
            Task { await refreshAll() }
        case "run_completed":
            recentAgentLog.insert("收到新回测结果", at: 0)
            Task {
                self.runs = (try? await client.fetchRuns()) ?? self.runs
                if let first = self.runs.first {
                    self.selectedRunId = first.runId
                    await self.loadEquity(runId: first.runId)
                    await self.loadChart()
                }
            }
        case "annotation_added":
            recentAgentLog.insert("Agent 添加了 K 线批注", at: 0)
            Task { await loadChart() }
        case "agent_activity":
            agentActivity(tool: obj["tool"] as? String, active: obj["active"] as? Bool ?? false)
            return
        case "ui_focus":
            guard allowAgentControl else { return }
            if let cmdObj = obj["command"],
               let cmdData = try? JSONSerialization.data(withJSONObject: cmdObj),
               let cmd = try? JSONDecoder().decode(UiFocusCommand.self, from: cmdData) {
                applyFocusCommand(cmd)
            }
        default:
            break
        }
        if recentAgentLog.count > 20 {
            recentAgentLog = Array(recentAgentLog.prefix(20))
        }
    }

    /// Calls overlap (an Agent may run several tools at once); the glow stays until all are done
    /// and a short pause has passed, so it doesn't flicker between consecutive calls.
    private func agentActivity(tool: String?, active: Bool) {
        if active {
            agentCalls += 1
            agentTool = tool
            agentIdle?.cancel()
            if !agentWorking { agentWorking = true }
        } else {
            agentCalls = max(0, agentCalls - 1)
            guard agentCalls == 0 else { return }
            agentIdle?.cancel()
            agentIdle = Task { @MainActor [weak self] in
                try? await Task.sleep(for: .seconds(4))
                guard let self, !Task.isCancelled, self.agentCalls == 0 else { return }
                self.agentWorking = false
                self.agentTool = nil
            }
        }
    }

    private func applyFocusCommand(_ cmd: UiFocusCommand) {
        if let tabStr = cmd.tab, let tab = SidebarTab(agentName: tabStr) {
            selectedTab = tab
        }
        if let src = cmd.sourceId { chartSourceId = src }
        if let rid = cmd.runId { selectedRunId = rid }
        if let fid = cmd.factorId { chartFactorId = fid }
        if let sym = cmd.instrumentId { selectedSymbol = sym }

        if let tid = cmd.highlightTradeId { selectedTradeId = tid }
        if let ids = cmd.compareFactorIds, ids.count >= 2 {
            if cmd.tab == nil { selectedTab = .factors }
            Task { await correlateFactors(ids) }
        }
        if let ids = cmd.compareRunIds, ids.count >= 2 {
            if cmd.tab == nil { selectedTab = .strategies }
            Task { await compareRuns(ids) }
        }
        if let msg = cmd.message {
            statusBanner = "Agent: \(msg)"
            recentAgentLog.insert("Focus: \(msg)", at: 0)
        }
        // Zoom after the new data is in, so the chart's fit-to-data does not undo it.
        Task {
            await loadChart()
            if let range = cmd.visibleRange, range.count == 2 { chartFocusRange = range }
        }
    }
}

/// Factor evaluation window, relative to the latest date in the data.
enum EvalWindow: String, CaseIterable, Identifiable {
    case all = "全部"
    case fiveYears = "近 5 年"
    case threeYears = "近 3 年"
    case oneYear = "近 1 年"

    var id: String { rawValue }

    func range(endingAt end: String) -> [String]? {
        let years: Int
        switch self {
        case .all: return nil
        case .fiveYears: years = 5
        case .threeYears: years = 3
        case .oneYear: years = 1
        }
        guard let e = QB.date(end), let s = Calendar.current.date(byAdding: .year, value: -years, to: e) else { return nil }
        return [QB.dateParser.string(from: s), end]
    }
}

extension ISO8601DateFormatter {
    static let yyyyMMdd: DateFormatter = {
        let f = DateFormatter()
        f.dateFormat = "yyyy-MM-dd"
        f.locale = Locale(identifier: "en_US_POSIX")
        return f
    }()
}

extension View {
    /// Content-layer card surface (NOT Liquid Glass — per Apple HIG & LiquidGlassReference,
    /// Liquid Glass is reserved strictly for navigation and floating control layers).
    func qbContentCard(cornerRadius: CGFloat = 16) -> some View {
        self
            .padding(16)
            .background(
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .fill(.background.secondary)
            )
            .overlay(
                RoundedRectangle(cornerRadius: cornerRadius, style: .continuous)
                    .strokeBorder(.primary.opacity(0.06), lineWidth: 1)
            )
    }
}
