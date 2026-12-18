import AppKit
import SwiftUI

final class AppDelegate: NSObject, NSApplicationDelegate {
    var onWillTerminate: (() -> Void)?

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

    func applicationWillTerminate(_ notification: Notification) {
        onWillTerminate?()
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
                .onAppear { appDelegate.onWillTerminate = { appState.shutdownEngine() } }
                .task {
                    await appState.bootstrap()
                }
        }
        .windowStyle(.titleBar)
        .windowToolbarStyle(.unified)
        .commands {
            CommandGroup(after: .newItem) {
                Button("打开工作区…") { appState.openWorkspacePanel() }
                    .keyboardShortcut("o", modifiers: .command)
                Button("在 Finder 中显示工作区") { appState.revealWorkspaceInFinder() }
            }
        }

        Settings {
            SettingsView()
                .environmentObject(appState)
                .preferredColorScheme(currentAppearance.preferredColorScheme)
        }
    }
}

@MainActor
final class AppState: ObservableObject {
    private var factorEvalGen: UInt64 = 0
    private var factorCorrGen: UInt64 = 0
    let client: EngineClient
    let engineManager = EngineProcessManager()
    private let explicitExternalEngineURL: URL?
    private var didBootstrap = false
    private var isShuttingDown = false
    private var didRetryDisconnect = false
    private var isRecoveringEngine = false

    @Published private(set) var engineMode: EngineMode = .managed
    @Published private(set) var engineStartError: String?
    @Published private(set) var workspaceURL: URL

    var mcpTarget: (workspacePath: String?, engineURL: String) {
        let path = explicitExternalEngineURL == nil ? workspaceURL.path : nil
        return (path, (explicitExternalEngineURL ?? client.baseURL).absoluteString)
    }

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
    @Published var showRegisterSource = false
    @Published var showRegisterUniverse = false

    /// Coding Agents on this Mac and whether each has `quant-bench` MCP configured.
    @Published var agentMCPStatuses: [AgentMCPStatus] = []
    /// Incremented when the human updates a Shared Gaze selection (e.g. K-line brush) so the Agent Ring pulses.
    @Published var gazePulseToken: Int = 0
    @Published var recentAgentActions: [AgentActionEvent] = []

    /// Set once the first workspace load has finished, whether or not it succeeded.
    @Published var initialLoadDone = false
    /// The launch intro has landed; window chrome shows from here on.
    @Published var introFinished = false

    var hasConfiguredAgentMCP: Bool {
        agentMCPStatuses.contains(where: \.isMCPConfigured)
    }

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
    @Published private(set) var runSymbols: [String: [RunSymbolSummary]] = [:]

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
    /// Not `@Published`: no SwiftUI view renders `visibleRange`; keeping it non-published avoids full-app re-renders while panning the K-line.
    var visibleRange: [String]?
    /// Range the human selected on the K-line (Shift-drag or 框选 mode); the Agent reads it from the UI context.
    @Published var brushedRange: [String]?
    private var uiContextSyncTask: Task<Void, Never>?

    @Published var recentAgentLog: [String] = []

    init() {
        let env = ProcessInfo.processInfo.environment
        explicitExternalEngineURL = Self.httpURL(env["QB_ENGINE_URL"])
            ?? Self.httpURL(UserDefaults.standard.string(forKey: "engineURL"))
        var path = UserDefaults.standard.string(forKey: "workspacePath")
        #if DEBUG
        if let override = env["QB_WORKSPACE"], !override.isEmpty { path = override }
        #endif
        if let path, !path.isEmpty {
            workspaceURL = URL(fileURLWithPath: path, isDirectory: true)
        } else {
            workspaceURL = EngineProcessManager.defaultWorkspaceURL
        }
        client = EngineClient()
    }

    private static func httpURL(_ value: String?) -> URL? {
        guard let text = value?.trimmingCharacters(in: .whitespacesAndNewlines),
              let url = URL(string: text), let scheme = url.scheme?.lowercased(),
              ["http", "https"].contains(scheme), let host = url.host, !host.isEmpty else { return nil }
        return url
    }

    func openWorkspacePanel() {
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.directoryURL = workspaceURL
        guard panel.runModal() == .OK, let chosen = panel.url else { return }
        UserDefaults.standard.set(chosen.path, forKey: "workspacePath")
        statusBanner = "已选择工作区，重启应用后生效"
    }

    func revealWorkspaceInFinder() {
        NSWorkspace.shared.activateFileViewerSelecting([workspaceURL])
    }

    func openEngineLog() {
        let log = EngineProcessManager.logURL
        if FileManager.default.fileExists(atPath: log.path) {
            NSWorkspace.shared.open(log)
        } else {
            let directory = log.deletingLastPathComponent()
            try? FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
            NSWorkspace.shared.activateFileViewerSelecting([directory])
        }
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
        guard !didBootstrap, !isShuttingDown else { return }
        didBootstrap = true
        engineManager.onManagedExit = { [weak self] _ in
            Task { @MainActor in await self?.recoverEngineOnce() }
        }
        _ = EngineProcessManager.syncStableQbSymlink()
        refreshAgentMCPStatuses()
        NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor in
                self?.refreshAgentMCPStatuses()
            }
        }
        let result = await engineManager.startIfNeeded(workspace: workspaceURL, explicitURL: explicitExternalEngineURL)
        guard !isShuttingDown else { return }
        switch result {
        case .success(let connection):
            client.baseURL = connection.baseURL
            engineMode = connection.mode
            engineStartError = nil
        case .failure(let error):
            engineStartError = error.message
            isConnected = false
            statusBanner = error.message
            initialLoadDone = true
            return
        }

        await refreshAll()
        guard !isShuttingDown, !didRetryDisconnect else { return }
        attachEvents()
    }

    private func attachEvents() {
        let isRetryConnection = didRetryDisconnect
        client.connectEvents(
            onEvent: { [weak self] data in
                Task { @MainActor in
                    guard let self, !self.isShuttingDown,
                          self.didRetryDisconnect == isRetryConnection else { return }
                    self.handleEvent(data)
                }
            },
            onStatus: { [weak self] ok in
                Task { @MainActor in
                    guard let self, !self.isShuttingDown,
                          self.didRetryDisconnect == isRetryConnection else { return }
                    self.isAgentLive = ok
                    guard !ok else { return }
                    self.agentWorking = false
                    if self.isConnected && self.engineMode != .external
                        && !self.isRecoveringEngine && !self.didRetryDisconnect {
                        Task { [weak self] in await self?.recoverEngineOnce() }
                    }
                    if self.engineMode != .external { self.isConnected = false }
                }
            }
        )
    }

    private func recoverEngineOnce() async {
        guard !isShuttingDown, !isRecoveringEngine, !didRetryDisconnect,
              engineMode != .external else { return }
        isRecoveringEngine = true
        didRetryDisconnect = true
        defer { isRecoveringEngine = false }
        isConnected = false
        isAgentLive = false
        agentWorking = false
        client.disconnectEvents()

        let result = await engineManager.startIfNeeded(workspace: workspaceURL, explicitURL: nil)
        guard !isShuttingDown else { return }
        switch result {
        case .success(let connection):
            client.baseURL = connection.baseURL
            engineMode = connection.mode
            engineStartError = nil
            statusBanner = nil
            await refreshAll()
            if !isShuttingDown && isConnected { attachEvents() }
        case .failure(let error):
            engineStartError = error.message
            isConnected = false
            statusBanner = error.message
            initialLoadDone = true
        }
    }

    func shutdownEngine() {
        isShuttingDown = true
        client.disconnectEvents()
        engineManager.stopManagedEngine()
    }

    func refreshAll() async {
        guard engineStartError == nil else { return }
        let startedAfterRetry = didRetryDisconnect
        do {
            async let wsReq = client.fetchWorkspace()
            async let facReq = client.fetchFactors()
            async let runsReq = client.fetchRuns()
            let (ws, fetchedFactors, fetchedRuns) = try await (wsReq, facReq, runsReq)
            guard !isShuttingDown, didRetryDisconnect == startedAfterRetry else { return }

            self.workspace = ws
            self.isConnected = true
            if !ws.sources.contains(where: { $0.market == marketOf(selectedSymbol) }),
               let m = ws.markets.first {
                selectedSymbol = m.defaultBenchmark
            }
            self.factors = fetchedFactors
            if selectedFactorId == nil {
                selectedFactorId = fetchedFactors.first?.id
            }
            self.runs = fetchedRuns
            if selectedRunId == nil {
                selectedRunId = fetchedRuns.first?.runId
            }

            // Load only what the active tab immediately shows; other tabs load lazily when visited.
            switch selectedTab {
            case .factors:
                if let fid = selectedFactorId {
                    await evaluateSelectedFactor(factorId: fid)
                }
            case .strategies:
                if let rid = selectedRunId {
                    await loadEquity(runId: rid)
                    await loadRunSymbols(runId: rid)
                }
            case .chart:
                await loadChart()
            case .data:
                await loadSources()
            }
        } catch {
            guard !isShuttingDown, didRetryDisconnect == startedAfterRetry else { return }
            self.isConnected = false
            self.statusBanner = "无法连接引擎 (\(client.baseURL.absoluteString))：\(error.localizedDescription)"
        }
        initialLoadDone = true
    }

    func loadEquity(runId: String) async {
        if let eq = try? await client.fetchEquityCurve(runId: runId) {
            equityCurves[runId] = eq
        }
    }

    func loadRunSymbols(runId: String) async {
        if runSymbols[runId] == nil,
           let symbols = try? await client.fetchRunSymbols(runId: runId, sortBy: "pnl") {
            runSymbols[runId] = symbols
        }
    }

    func setRunVerdict(runId: String, verdict: String, reason: String = "") async {
        do {
            let updated = try await client.updateVerdict(runId: runId, verdict: verdict, reason: reason)
            if let idx = runs.firstIndex(where: { $0.runId == runId }) {
                runs[idx] = updated
            }
        } catch {
            statusBanner = error.localizedDescription
        }
    }

    /// Open K-line for a specific run and instrument (or pick the run's most actively traded instrument if nil).
    func openChartForRun(_ run: BacktestRunSummary, symbol: String? = nil) {
        selectedRunId = run.runId
        if let src = run.sourceId, !src.isEmpty {
            chartSourceId = src
        }
        if let symbol {
            selectedSymbol = symbol
        } else if let rows = runSymbols[run.runId],
                  let first = RunSymbolSummary.orderedByTradeCount(rows).first {
            selectedSymbol = first.symbol
        }
        selectedTab = .chart
        Task { await loadChart() }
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
        if selectedFactorId != factorId { selectedFactorId = factorId }
        factorEvalGen &+= 1
        let gen = factorEvalGen
        isEvaluating = true
        defer { if factorEvalGen == gen { isEvaluating = false } }
        do {
            let result = try await client.evaluateFactor(
                id: factorId,
                universeId: evalUniverseId,
                sourceId: evalSourceId,
                window: evalWindow.range(endingAt: workspaceDataEnd)
            )
            guard factorEvalGen == gen && selectedFactorId == factorId else { return }
            factorEval = result
            factorEvalError = nil
        } catch {
            guard factorEvalGen == gen && selectedFactorId == factorId else { return }
            factorEval = nil
            factorEvalError = error.localizedDescription
        }
        await syncUiContext()
    }

    func correlateFactors(_ ids: [String]) async {
        if compareFactorIds != ids { compareFactorIds = ids }
        factorCorrGen &+= 1
        let gen = factorCorrGen
        isCorrelating = true
        defer { if factorCorrGen == gen { isCorrelating = false } }
        do {
            let r = try await client.factorCorrelation(
                ids: ids,
                universeId: evalUniverseId,
                sourceId: evalSourceId,
                window: evalWindow.range(endingAt: workspaceDataEnd)
            )
            guard factorCorrGen == gen && compareFactorIds == ids else { return }
            factorCorr = r
            factorCorrError = nil
        } catch {
            guard factorCorrGen == gen && compareFactorIds == ids else { return }
            factorCorr = nil
            factorCorrError = error.localizedDescription
        }
    }

    func compareRuns(_ ids: [String]) async {
        if compareRunIds != ids { compareRunIds = ids }
        for id in ids where equityCurves[id] == nil {
            await loadEquity(runId: id)
        }
    }

    func toggleCompareFactor(_ id: String) {
        var set: Set<String> = compareFactorIds.count >= 2
            ? Set(compareFactorIds)
            : (selectedFactorId.map { [$0] } ?? [])
        if set.contains(id) {
            set.remove(id)
        } else {
            set.insert(id)
        }
        let ordered = factors.map(\.id).filter(set.contains)
        if ordered.count >= 2 {
            if compareFactorIds != ordered { compareFactorIds = ordered }
            Task { await correlateFactors(ordered) }
        } else {
            if !compareFactorIds.isEmpty { compareFactorIds = [] }
            if factorCorr != nil { factorCorr = nil }
            if factorCorrError != nil { factorCorrError = nil }
            if let remaining = ordered.first {
                if selectedFactorId != remaining { selectedFactorId = remaining }
                Task { await evaluateSelectedFactor(factorId: remaining) }
            }
        }
    }

    func toggleCompareRun(_ id: String) {
        var set: Set<String> = compareRunIds.count >= 2
            ? Set(compareRunIds)
            : (selectedRunId.map { [$0] } ?? [])
        if set.contains(id) {
            set.remove(id)
        } else {
            set.insert(id)
        }
        let ordered = runs.map(\.runId).filter(set.contains)
        if ordered.count >= 2 {
            if compareRunIds != ordered { compareRunIds = ordered }
            Task { await compareRuns(ordered) }
        } else {
            if !compareRunIds.isEmpty { compareRunIds = [] }
            if let remaining = ordered.first {
                if selectedRunId != remaining { selectedRunId = remaining }
                Task {
                    await loadEquity(runId: remaining)
                    await loadChart()
                }
            }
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
        uiContextSyncTask?.cancel()
        uiContextSyncTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(250))
            guard let self, !Task.isCancelled else { return }
            let ctx = UiContext(
                activeTab: self.selectedTab.rawValue,
                sourceId: self.chartBundle?.sourceId ?? self.chartSourceId,
                universeId: self.selectedRun?.universeId ?? self.effectiveEvalUniverse?.id,
                activeRunId: self.selectedRunId,
                activeFactorId: self.selectedFactorId,
                instrumentId: self.selectedSymbol,
                visibleRange: self.visibleRange,
                brushedRange: self.brushedRange,
                selectedTradeId: self.selectedTradeId
            )
            await self.client.pushUiContext(ctx)
        }
    }

    func refreshAgentMCPStatuses() {
        agentMCPStatuses = AgentMCPManager.detectAll()
    }

    func jumpToAgentAction(_ action: AgentActionEvent) {
        switch action.target {
        case .factor(let id):
            compareFactorIds = []
            selectedTab = .factors
            Task { await evaluateSelectedFactor(factorId: id) }
        case .run(let id):
            compareRunIds = []
            selectedRunId = id
            selectedTab = .strategies
            Task {
                await loadEquity(runId: id)
                await loadChart()
            }
        case .chart(let symbol, let date):
            selectedSymbol = symbol
            selectedTab = .chart
            Task {
                await loadChart()
                if let date, let d = QB.date(date) {
                    let cal = Calendar.current
                    if let from = cal.date(byAdding: .day, value: -35, to: d),
                       let to = cal.date(byAdding: .day, value: 35, to: d) {
                        chartFocusRange = [QB.dateParser.string(from: from), QB.dateParser.string(from: to)]
                    }
                }
            }
        }
    }

    private func recordAgentAction(_ action: AgentActionEvent) {
        recentAgentActions.insert(action, at: 0)
        if recentAgentActions.count > 12 {
            recentAgentActions = Array(recentAgentActions.prefix(12))
        }
    }

    private static let ignoredContextMarker = Data("\"ui_context_updated\"".utf8)

    private func handleEvent(_ data: Data) {
        if data.range(of: Self.ignoredContextMarker) != nil { return }
        guard let obj = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
              let type = obj["type"] as? String else { return }
        switch type {
        case "factor_registered":
            let fObj = obj["factor"] as? [String: Any]
            let fid = (fObj?["id"] as? String) ?? ""
            let fname = (fObj?["name"] as? String) ?? fid
            recentAgentLog.insert("注册因子 \(fname)", at: 0)
            if !fid.isEmpty {
                recordAgentAction(AgentActionEvent(label: fname, iconName: "function", target: .factor(fid)))
            }
            Task { await refreshAll() }
        case "run_completed":
            let rObj = obj["run"] as? [String: Any]
            let rid = (rObj?["run_id"] as? String) ?? ""
            let rname = (rObj?["strategy_name"] as? String) ?? "新回测"
            recentAgentLog.insert("完成回测 \(rname)", at: 0)
            if !rid.isEmpty {
                recordAgentAction(AgentActionEvent(label: rname, iconName: "chart.line.uptrend.xyaxis", target: .run(rid)))
            }
            Task {
                self.runs = (try? await client.fetchRuns()) ?? self.runs
                if let first = self.runs.first {
                    self.selectedRunId = first.runId
                    await self.loadEquity(runId: first.runId)
                    await self.loadRunSymbols(runId: first.runId)
                    await self.loadChart()
                }
            }
        case "verdict_updated":
            Task {
                self.runs = (try? await client.fetchRuns()) ?? self.runs
            }
        case "annotation_added":
            let aObj = obj["annotation"] as? [String: Any]
            let sym = (aObj?["symbol"] as? String) ?? selectedSymbol
            let time = aObj?["time"] as? String
            let title = (aObj?["title"] as? String) ?? "K 线批注"
            recentAgentLog.insert("批注 \(sym)：\(title)", at: 0)
            recordAgentAction(AgentActionEvent(label: "\(sym) · \(title)", iconName: "text.bubble", target: .chart(symbol: sym, date: time)))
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

/// Clickable entity action recorded from live Engine events so the user can jump to what the Agent touched.
struct AgentActionEvent: Identifiable {
    enum Target {
        case factor(String)
        case run(String)
        case chart(symbol: String, date: String?)
    }

    let id = UUID()
    let label: String
    let iconName: String
    let target: Target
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
