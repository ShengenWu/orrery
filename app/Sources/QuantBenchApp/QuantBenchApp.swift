import AppKit
import SwiftUI

final class AppDelegate: NSObject, NSApplicationDelegate {
    var onWillTerminate: (() -> Void)?
    var onReopenMainWindow: (() -> Void)?

    func applicationDidFinishLaunching(_ notification: Notification) {
        NSApplication.shared.setActivationPolicy(.regular)
        NSApplication.shared.activate(ignoringOtherApps: true)
        DispatchQueue.main.asyncAfter(deadline: .now() + 0.1) {
            NSApplication.shared.activate(ignoringOtherApps: true)
            NSApplication.shared.windows.first?.makeKeyAndOrderFront(nil)
        }
    }

    func applicationShouldTerminateAfterLastWindowClosed(_ sender: NSApplication) -> Bool {
        false
    }

    func applicationShouldHandleReopen(_ sender: NSApplication, hasVisibleWindows flag: Bool) -> Bool {
        guard !flag, let onReopenMainWindow else { return true }
        onReopenMainWindow()
        return false
    }

    func applicationWillTerminate(_ notification: Notification) {
        onWillTerminate?()
    }
}

@main
struct QuantBenchApp: App {
    @NSApplicationDelegateAdaptor(AppDelegate.self) var appDelegate
    @Environment(\.openWindow) private var openWindow
    @StateObject private var appState = AppState()
    @AppStorage("appearanceMode") private var appearanceRaw: String = AppearanceMode.dark.rawValue

    init() {
        // Scroll bars appear only while scrolling, also with a mouse. AppKit reads this from the App's domain first.
        UserDefaults.standard.set("WhenScrolling", forKey: "AppleShowScrollBars")
        NSApplication.shared.setActivationPolicy(.regular)
    }

    private var currentAppearance: AppearanceMode {
        AppearanceMode(rawValue: appearanceRaw) ?? .dark
    }

    var body: some Scene {
        Window("Orrery", id: "main") {
            OrreryRootView(appState: appState)
                .preferredColorScheme(currentAppearance.preferredColorScheme)
                .onAppear {
                    appDelegate.onWillTerminate = { appState.shutdownEngine() }
                    appDelegate.onReopenMainWindow = { openWindow(id: "main") }
                    // Startup belongs to the app and can outlast a closed window.
                    Task { await appState.bootstrap() }
                }
        }
        .windowStyle(.titleBar)
        .windowToolbarStyle(.unified)
        .commands {
            SidebarCommands()
            CommandGroup(before: .sidebar) {
                ForEach(SidebarTab.allCases) { tab in
                    Button(tab.title) { appState.selectedTab = tab }
                        .keyboardShortcut(tab.shortcut, modifiers: .command)
                }
                Divider()
            }
            CommandGroup(after: .windowArrangement) {
                Button("Orrery") { openWindow(id: "main") }
            }
            CommandGroup(after: .newItem) {
                Button("打开工作区…") { appState.openWorkspacePanel() }
                    .keyboardShortcut("o", modifiers: .command)
                    .disabled(appState.isExternalEngine || appState.isSwitchingWorkspace)
                Button("打开示例工作区") { appState.openDemoWorkspace() }
                    .disabled(!appState.canOpenDemoWorkspace)
                Menu("最近工作区") {
                    ForEach(appState.recentWorkspaces) { entry in
                        let path = (entry.path as NSString).abbreviatingWithTildeInPath
                        let label = String(localized: "\(entry.name)（\(path)）")
                        if appState.isExternalEngine {
                            Text(verbatim: label).foregroundStyle(.secondary)
                        } else if appState.recentWorkspaceValidity[entry.path] == true {
                            Button { appState.openRecentWorkspace(entry) } label: {
                                Text(verbatim: label)
                            }
                                .disabled(appState.isCurrentWorkspace(entry.url))
                        } else {
                            Menu {
                                Button("移除") { appState.removeRecentWorkspace(entry.path) }
                            } label: {
                                Text(verbatim: label).foregroundStyle(.secondary)
                            }
                        }
                    }
                }
                .disabled(appState.isExternalEngine || appState.isSwitchingWorkspace || appState.recentWorkspaces.isEmpty)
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

struct OrreryRootView: View {
    let appState: AppState

    var body: some View {
        ProposalFillLayout(minWidth: ContentView.minimumWindowWidth, minHeight: 740) {
            ContentView().environmentObject(appState)
        }
    }
}

struct InFlightTaskCounts: Equatable {
    var backtests = 0
    var sweeps = 0
    var subprocesses = 0
    var agentCalls = 0

    var total: Int { backtests + sweeps + subprocesses + agentCalls }

    func summaryText() -> String {
        [(String(localized: "回测"), backtests), (String(localized: "Sweep"), sweeps), (String(localized: "子进程"), subprocesses), (String(localized: "Agent 调用"), agentCalls)]
            .filter { $0.1 > 0 }
            .map { String(localized: "\($0.0) \($0.1) 项") }
            .joined(separator: String(localized: "、"))
    }
}

struct PendingWorkspaceSwitch {
    let url: URL
    let recentPath: String?
    let counts: InFlightTaskCounts
}

struct WorkspaceTrustReview: Equatable {
    struct Key: Equatable {
        let path: String
        let sha256: String?
    }

    let path: String
    let info: WorkspaceTrustInfo

    var key: Key { Key(path: path, sha256: info.registrySha256) }
}

struct FactorEvaluationScope: Hashable {
    let workspaceGeneration: UInt64
    let dataRevision: UInt64
    let universeId: String?
    let sourceId: String
    let window: [String]?
}

struct FactorEvaluationKey: Hashable {
    let scope: FactorEvaluationScope
    let factorId: String
    let quantiles = 5
    var forwardDays: Int { 5 }
}

struct DisplayedFactorEvaluation {
    let key: FactorEvaluationKey
    let result: FactorHorizonBatch
    let factorName: String
    let universeName: String
    let window: EvalWindow
}

enum DataCreateTab: Hashable, Identifiable {
    case source, universe
    var id: Self { self }
}

struct EngineRecoveryState {
    private(set) var recoveryEpoch: UInt64 = 0
    private(set) var isInterrupted = false
    private var attempts: [URL: [ContinuousClock.Instant]] = [:]
    private var needsStableConnection = false
    private var connectedSince: ContinuousClock.Instant?

    mutating func resetConnection() {
        isInterrupted = false
        needsStableConnection = false
        connectedSince = nil
    }

    mutating func beginConnection() {
        isInterrupted = false
    }

    mutating func didConnect(at now: ContinuousClock.Instant) {
        if connectedSince == nil { connectedSince = now }
    }

    mutating func disconnect(workspace: URL, at now: ContinuousClock.Instant, canRecover: Bool) -> Bool {
        guard !isInterrupted else { return false }
        isInterrupted = true
        let wasStable = connectedSince.map { now - $0 >= .seconds(30) } ?? false
        connectedSince = nil
        guard canRecover, !needsStableConnection || wasStable else { return false }

        // Retain recent attempts across handoffs so revisiting a workspace keeps its budget.
        let cutoff = now - .seconds(600)
        attempts = attempts.compactMapValues { times in
            let recent = times.filter { $0 > cutoff }
            return recent.isEmpty ? nil : recent
        }
        guard attempts[workspace, default: []].count < 3 else { return false }
        attempts[workspace, default: []].append(now)
        needsStableConnection = true
        recoveryEpoch &+= 1
        return true
    }
}

@MainActor
final class AppState: ObservableObject {
    private static let factorEvaluationCacheCapacity = 32
    private var factorEvalGen: UInt64 = 0
    private var factorCorrGen: UInt64 = 0
    private(set) var dataRevision: UInt64 = 0
    /// Most recently displayed results come first.
    private(set) var cachedFactorEvaluations: [(key: FactorEvaluationKey, result: FactorHorizonBatch)] = []
    let client: EngineClient
    @Published var alpaca: AlpacaSession?
    let engineManager: EngineProcessManager
    private let preferences: UserDefaults
    let languageSettings: AppLanguageSettings
    private let recentStore: RecentWorkspacesStore
    private let defaultWorkspaceURL: URL
    private let isSandboxed: Bool
    private let detectMCPStatuses: () -> [AgentMCPStatus]
    private var activeSecurityScopedURL: URL?
    private var recoveryTask: Task<Void, Never>?
    private var backtests = Set<UUID>()
    private var backtestDrain: CheckedContinuation<Void, Never>?
    private let explicitExternalEngineURL: URL?
    private let activeWorkspacePointer: ActiveWorkspacePointer
    private var didBootstrap = false
    private var isShuttingDown = false
    private var recovery = EngineRecoveryState()
    private var recoveryEpoch: UInt64 { recovery.recoveryEpoch }

    @Published private(set) var engineMode: EngineMode = .managed
    @Published private(set) var engineStartError: String?
    @Published var showTranslocationNotice = false
    @Published private(set) var workspaceURL: URL
    @Published private(set) var workspaceGeneration: UInt64 = 0
    @Published var demoSeedInProgress: UInt64?
    var demoSeedAttempt: UInt64?
    var demoSeedTask: Task<Void, Never>?
    var demoSeedConnectionEpoch: UInt64 { recoveryEpoch }
    @Published private(set) var isSwitchingWorkspace = false
    @Published private(set) var isWorkspaceHandoff = false
    @Published private(set) var recentWorkspaces: [RecentWorkspace] = []
    @Published private(set) var recentWorkspaceValidity: [String: Bool] = [:]
    @Published var pendingWorkspaceSwitch: PendingWorkspaceSwitch?
    @Published private(set) var workspaceTrust: WorkspaceTrustInfo?
    @Published private(set) var trustReview: WorkspaceTrustReview?
    @Published private(set) var trustError: String?
    @Published private(set) var isChangingTrust = false
    @Published var showTrustSheet = false
    @Published var showSettingsTrustSheet = false
    private var declinedTrustReview: WorkspaceTrustReview.Key?
    private var isShowingTrustReview: Bool { showTrustSheet || showSettingsTrustSheet }

    var isExternalEngine: Bool { engineMode == .external || explicitExternalEngineURL != nil }
    var inFlightTasks: InFlightTaskCounts { InFlightTaskCounts(backtests: backtests.count, agentCalls: agentCalls) }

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
    @Published private(set) var engineConflict: EngineConflict?
    private var statusBannerRevision = 0
    @Published var statusBanner: String? {
        didSet {
            statusBannerRevision &+= 1
            engineConflict = nil
        }
    }
    @Published private(set) var agentToast: AgentToast?
    @Published var showAgentCard = false {
        didSet { if showAgentCard { agentToast = nil } }
    }
    @Published var showNewFactor = false
    @Published var showComposer = false
    @Published var dataCreateTab: DataCreateTab? = nil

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
    @Published var factorPageSection: FactorPageSection = .mine

    /// Sources with fields and coverage (probing starts adapters, so this loads with the 数据 page).
    @Published var sources: [SourceInfo] = []
    @Published var isLoadingSources = false
    @Published private(set) var isReloadingRegistry = false
    private var sourceLoadGeneration: UInt64 = 0

    @Published var factors: [FactorSpec] = []
    @Published var labels: [LabelKey: ResearchLabel] = [:]
    private struct PendingLabelEdits {
        var confirmed: ResearchLabel?
        var edits: [LabelEdit]
    }
    private var pendingLabelEdits: [LabelKey: PendingLabelEdits] = [:]
    private var labelRevision: UInt64 = 0
    private var labelWriteRevisions: [LabelKey: UInt64] = [:]
    private var latestLabelLoad: UInt64 = 0
    @Published var selectedFactorId: String?
    @Published private(set) var displayedFactorEvaluation: DisplayedFactorEvaluation?
    @Published private var activeFactorEvaluation: (key: FactorEvaluationKey, startedAt: ContinuousClock.Instant)?
    @Published private var failedFactorEvaluation: (key: FactorEvaluationKey, message: String)?
    var factorEval: FactorHorizonBatch? { displayedFactorEvaluation?.result }
    var factorEvalError: String? {
        guard let failure = failedFactorEvaluation, failure.key == selectedFactorEvaluationKey else { return nil }
        return failure.message
    }
    var factorEvaluationStartedAt: ContinuousClock.Instant? {
        guard let active = activeFactorEvaluation, active.key == selectedFactorEvaluationKey else { return nil }
        return active.startedAt
    }
    var isEvaluating: Bool { factorEvaluationStartedAt != nil }
    /// Factor evaluation scope: nil means the workspace default universe / the market's primary source.
    @Published var evalUniverseId: String? {
        didSet { if oldValue != evalUniverseId { evalRequiresSource = false } }
    }
    @Published var evalSourceId: String?
    @Published private var evalRequiresSource = false
    @Published var evalWindow: EvalWindow = .all
    /// Two or more factors selected: the factor page compares them instead of evaluating one.
    @Published var compareFactorIds: [String] = []
    @Published var factorCorr: FactorCorrelation?
    @Published var factorCorrError: String?
    @Published var isCorrelating = false
    /// Two or more runs selected: the strategy page compares them.
    @Published var compareRunIds: [String] = []

    @Published var runs: [BacktestRunSummary] = []
    @Published var selectedRunId: String? {
        didSet { if selectedRunId != oldValue { chartTimeframeOverride = nil } }
    }
    @Published var equityCurves: [String: [EquityPoint]] = [:]
    @Published private(set) var runSymbols: [String: [RunSymbolSummary]] = [:]

    /// Global instrument id shown on the K-line page.
    @Published var segmentSelection: SegmentSelection?
    @Published var segmentReselection: String?
    @Published var selectedSymbol: String = "US:SPY" {
        didSet { if oldValue != selectedSymbol { segmentSelection = nil } }
    }
    /// nil: the run's source, else the market's primary source.
    @Published var chartSourceId: String? {
        didSet { if chartSourceId != oldValue { chartTimeframeOverride = nil; segmentSelection = nil } }
    }
    @Published private var chartTimeframeOverride: String?
    @Published private var chartRequiresSource = false
    private var chartLoadGeneration: UInt64 = 0
    private var loadedChartRequest: ChartRequest?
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
    private static let agentFocusLogPrefix = "Focus: "

    var recentAgentFocusMessages: [String] {
        recentAgentLog.lazy
            .filter { $0.hasPrefix(Self.agentFocusLogPrefix) }
            .prefix(3)
            .map { String($0.dropFirst(Self.agentFocusLogPrefix.count)) }
    }

    init(preferences: UserDefaults = .standard, recentStore: RecentWorkspacesStore = RecentWorkspacesStore(),
         engineManager: EngineProcessManager? = nil, client: EngineClient? = nil,
         defaultWorkspaceURL: URL = EngineProcessManager.defaultWorkspaceURL,
         environment: [String: String] = ProcessInfo.processInfo.environment,
         detectMCPStatuses: @escaping () -> [AgentMCPStatus] = AgentMCPManager.detectAll) {
        self.preferences = preferences
        self.languageSettings = AppLanguageSettings(preferences: preferences)
        self.recentStore = recentStore
        self.engineManager = engineManager ?? EngineProcessManager()
        self.client = client ?? EngineClient()
        self.defaultWorkspaceURL = defaultWorkspaceURL
        self.detectMCPStatuses = detectMCPStatuses
        activeWorkspacePointer = ActiveWorkspacePointer(environment: environment)
        isSandboxed = RecentWorkspacesStore.isSandboxed(environment: environment)
        explicitExternalEngineURL = Self.httpURL(environment["QB_ENGINE_URL"])
            ?? Self.httpURL(preferences.string(forKey: "engineURL"))
        var path = preferences.string(forKey: "workspacePath")
        #if DEBUG
        if let override = environment["QB_WORKSPACE"], !override.isEmpty { path = override }
        #endif
        if let path, !path.isEmpty {
            workspaceURL = URL(fileURLWithPath: path, isDirectory: true).standardizedFileURL
        } else {
            workspaceURL = defaultWorkspaceURL
        }
    }

    #if DEBUG
    func setWorkspaceTrustForTesting(_ trust: WorkspaceTrustInfo) {
        workspaceTrust = trust
    }
    #endif

    private static func httpURL(_ value: String?) -> URL? {
        guard let text = value?.trimmingCharacters(in: .whitespacesAndNewlines),
              let url = URL(string: text), let scheme = url.scheme?.lowercased(),
              ["http", "https"].contains(scheme), let host = url.host, !host.isEmpty else { return nil }
        return url
    }

    func openWorkspacePanel() {
        guard !isExternalEngine, !isSwitchingWorkspace else { return }
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.directoryURL = workspaceURL
        guard panel.runModal() == .OK, let chosen = panel.url else { return }
        requestSwitchWorkspace(to: chosen)
    }

    var canOpenDemoWorkspace: Bool {
        !isExternalEngine && !isSwitchingWorkspace && !isChangingTrust && !isShuttingDown
            && pendingWorkspaceSwitch == nil && DemoWorkspace.bundledURL() != nil
    }

    func openDemoWorkspace() {
        guard canOpenDemoWorkspace, let bundled = DemoWorkspace.bundledURL() else { return }
        do {
            let demo = try DemoWorkspace.prepare(destinationRoot: EngineProcessManager.workspacesRoot, bundledDemoURL: bundled)
            requestSwitchWorkspace(to: demo)
        } catch {
            statusBanner = String(localized: "打开示例工作区失败：\(error.localizedDescription)")
        }
    }

    func isCurrentWorkspace(_ url: URL) -> Bool {
        canUseWorkspace && EngineProcessManager.canonical(url) == EngineProcessManager.canonical(workspaceURL)
    }

    func openRecentWorkspace(_ entry: RecentWorkspace) {
        guard !isExternalEngine else {
            statusBanner = String(localized: "外连引擎模式不支持热切换工作区")
            return
        }
        requestSwitchWorkspace(to: entry.url, recentPath: entry.path)
    }

    func removeRecentWorkspace(_ path: String) {
        guard !isExternalEngine else { return }
        recentWorkspaces = recentStore.remove(path: path)
        recentWorkspaceValidity = recentStore.validateAll()
    }

    private func refreshRecentWorkspaces() {
        recentWorkspaces = recentStore.load()
        recentWorkspaceValidity = isExternalEngine ? [:] : recentStore.validateAll()
    }

    private func accessWorkspace(_ url: URL) -> URL? {
        isSandboxed && url.startAccessingSecurityScopedResource() ? url : nil
    }

    func requestSwitchWorkspace(to url: URL, recentPath: String? = nil) {
        if isExternalEngine {
            statusBanner = String(localized: "外连引擎模式不支持热切换工作区")
            return
        }
        guard !isSwitchingWorkspace, !isChangingTrust, !isShuttingDown, pendingWorkspaceSwitch == nil,
              !isCurrentWorkspace(url) else { return }
        let scoped = accessWorkspace(url)
        defer { scoped?.stopAccessingSecurityScopedResource() }
        guard RecentWorkspacesStore.isValidWorkspace(at: url) else {
            refreshRecentWorkspaces()
            statusBanner = String(localized: "工作区目录或 quant-bench.toml 不存在")
            return
        }
        let counts = inFlightTasks
        if counts.total > 0 {
            pendingWorkspaceSwitch = PendingWorkspaceSwitch(url: url, recentPath: recentPath, counts: counts)
        } else {
            Task { await performWorkspaceSwitch(to: url, recentPath: recentPath) }
        }
    }

    func confirmWorkspaceSwitch(_ request: PendingWorkspaceSwitch) {
        pendingWorkspaceSwitch = nil
        Task { await performWorkspaceSwitch(to: request.url, recentPath: request.recentPath, confirmed: true) }
    }

    func performWorkspaceSwitch(to target: URL, recentPath: String? = nil, confirmed: Bool = false) async {
        guard !isExternalEngine, !isSwitchingWorkspace, !isChangingTrust,
              !isShuttingDown, !isCurrentWorkspace(target) else { return }
        let counts = inFlightTasks
        if !confirmed, counts.total > 0 {
            pendingWorkspaceSwitch = PendingWorkspaceSwitch(url: target, recentPath: recentPath, counts: counts)
            return
        }
        isSwitchingWorkspace = true
        defer {
            isWorkspaceHandoff = false
            isSwitchingWorkspace = false
        }
        var scoped = accessWorkspace(target)
        defer { scoped?.stopAccessingSecurityScopedResource() }
        let result = await engineManager.switchWorkspace(to: target, initIfMissing: false) {
            alpaca?.stop()
            alpaca = nil
            isWorkspaceHandoff = true
            workspaceGeneration &+= 1
            demoSeedTask?.cancel()
            isConnected = false
            isAgentLive = false
            agentWorking = false
            recoveryTask?.cancel()
            recoveryTask = nil
            uiContextSyncTask?.cancel()
            uiContextSyncTask = nil
            agentIdle?.cancel()
            agentIdle = nil
            recovery.resetConnection()
            await client.cancelInFlightRequests()
            await drainBacktests()
        }
        guard !isShuttingDown else { return }
        switch result {
        case .success(let connection):
            activeSecurityScopedURL?.stopAccessingSecurityScopedResource()
            activeSecurityScopedURL = scoped
            scoped = nil
            resetWorkspaceState()
            workspaceURL = target.standardizedFileURL
            applyConnection(connection)
            preferences.set(workspaceURL.path, forKey: "workspacePath")
            recentWorkspaces = recentStore.recordOpened(target, replacing: recentPath)
            let generation = workspaceGeneration
            let epoch = recoveryEpoch
            await refreshAll()
            guard isCurrentConnection(generation: generation, epoch: epoch), isConnected else { return }
            attachEvents()
            refreshAgentMCPStatuses()
            recentWorkspaces = recentStore.recordOpened(target, name: workspace?.name)
            recentWorkspaceValidity = recentStore.validateAll()
        case .failure(let error):
            if isWorkspaceHandoff {
                resetWorkspaceState()
                engineStartError = error.message
                initialLoadDone = true
            }
            statusBanner = error.message
            engineConflict = error.conflict
            refreshRecentWorkspaces()
        }
    }

    func beginBacktest() -> UUID? {
        guard canUseWorkspace, !isWorkspaceHandoff else { return nil }
        let id = UUID()
        backtests.insert(id)
        return id
    }

    func endBacktest(_ id: UUID) {
        guard backtests.remove(id) != nil, backtests.isEmpty else { return }
        backtestDrain?.resume()
        backtestDrain = nil
    }

    private func drainBacktests() async {
        guard !backtests.isEmpty else { return }
        await withCheckedContinuation { backtestDrain = $0 }
    }

    private func resetWorkspaceState() {
        cachedFactorEvaluations.removeAll()
        workspace = nil
        workspaceTrust = nil
        trustReview = nil
        declinedTrustReview = nil
        trustError = nil
        closeTrustReview()
        sources = []
        isLoadingSources = false
        isReloadingRegistry = false
        factors = []
        labels = [:]
        pendingLabelEdits = [:]
        labelWriteRevisions = [:]
        selectedFactorId = nil
        factorPageSection = .mine
        displayedFactorEvaluation = nil
        invalidateFactorEvaluation()
        evalUniverseId = nil
        evalSourceId = nil
        evalRequiresSource = false
        evalWindow = .all
        compareFactorIds = []
        factorCorr = nil
        factorCorrError = nil
        isCorrelating = false
        compareRunIds = []
        runs = []
        selectedRunId = nil
        equityCurves = [:]
        runSymbols = [:]
        segmentSelection = nil
        segmentReselection = nil
        selectedSymbol = "US:SPY"
        chartSourceId = nil
        chartRequiresSource = false
        chartTimeframeOverride = nil
        loadedChartRequest = nil
        chartError = nil
        isLoadingChart = false
        chartFactorId = nil
        chartBundle = nil
        chartFocusRange = nil
        selectedTradeId = nil
        visibleRange = nil
        brushedRange = nil
        recentAgentLog = []
        recentAgentActions = []
        agentToast = nil
        showAgentCard = false
        agentCalls = 0
        agentWorking = false
        agentTool = nil
        gazePulseToken = 0
        showSymbolSearch = false
        showNewFactor = false
        showComposer = false
        dataCreateTab = nil
    }

    func revealWorkspaceInFinder() {
        NSWorkspace.shared.activateFileViewerSelecting([workspaceURL])
    }

    func openEngineLog() {
        let log = engineManager.engineLogURL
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

    private var latestSources: [SourceInfo] { sources.isEmpty ? (workspace?.sources ?? []) : sources }

    /// Active sources usable with a market.
    func sources(forMarket market: String?) -> [SourceInfo] {
        latestSources.filter { $0.isActive && $0.market == market }
    }

    /// Every source of a market, intraday included (the K-line page can show any of them).
    func chartSources(forMarket market: String?) -> [SourceInfo] {
        sources(forMarket: market)
    }

    func primarySource(forMarket market: String?) -> String? {
        guard let primary = workspace?.market(market)?.primarySource else { return nil }
        return chartSources(forMarket: market).contains(where: { $0.id == primary }) ? primary : nil
    }

    var defaultEvalSourceId: String? {
        guard !evalRequiresSource else { return nil }
        let market = effectiveEvalUniverse?.market
        let primary = primarySource(forMarket: market)
        return sources(forMarket: market).first(where: { $0.id == primary })?.id
    }

    private var chartRun: BacktestRunSummary? {
        guard let run = runs.first(where: { $0.runId == selectedRunId }) else { return nil }
        let runMarket = workspace?.universe(run.universeId)?.market
            ?? latestSources.first(where: { $0.id == run.sourceId })?.market
        return runMarket == nil || runMarket == marketOf(selectedSymbol) ? run : nil
    }

    private var historicalChartSourceId: String? {
        chartRun?.sourceId.flatMap { $0.isEmpty ? nil : $0 }
    }

    var defaultChartSourceId: String? {
        let market = marketOf(selectedSymbol)
        if let historicalChartSourceId {
            return chartSources(forMarket: market).first(where: { $0.id == historicalChartSourceId })?.id
        }
        return chartRequiresSource ? nil : primarySource(forMarket: market)
    }

    struct ChartRequest: Equatable {
        let symbol: String
        let sourceId: String
        let universeId: String?
        let runId: String?
        let factorId: String?
        let timeframe: String

        var segment: SegmentSelection?

        var apiTimeframe: String? {
            ["4h", "1d", "1w"].contains(timeframe) ? timeframe : nil
        }
    }

    private var effectiveChartSourceId: String? {
        historicalChartSourceId ?? chartSourceId ?? defaultChartSourceId
    }

    var chartRunTimeframe: String? { chartRun.map { $0.timeframe ?? "1d" } }

    var chartTimeframes: [String] {
        guard let sourceId = effectiveChartSourceId,
              let frequency = latestSources.first(where: { $0.id == sourceId })?.frequency else { return [] }
        let supported = ["1m", "5m", "1h", "4h", "1d", "1w"]
        guard let index = supported.firstIndex(of: frequency) else { return [frequency] }
        return [frequency] + supported.dropFirst(index + 1).filter { ["4h", "1d", "1w"].contains($0) }
    }

    var chartTimeframe: String {
        let choices = chartTimeframes
        if let override = chartTimeframeOverride, choices.contains(override) { return override }
        if let runTimeframe = chartRunTimeframe, choices.contains(runTimeframe) { return runTimeframe }
        return choices.first ?? chartRunTimeframe ?? "1d"
    }

    var chartRequest: ChartRequest? {
        guard let sourceId = effectiveChartSourceId else { return nil }
        return ChartRequest(
            symbol: selectedSymbol, sourceId: sourceId,
            universeId: chartRun?.universeId.flatMap { $0.isEmpty ? nil : $0 } ?? effectiveEvalUniverse?.id,
            runId: chartRun?.runId, factorId: chartFactorId, timeframe: chartTimeframe,
            segment: chartRun == nil && segmentSelection?.source == sourceId ? segmentSelection : nil
        )
    }

    var replayBundle: ChartBundle? {
        chartRequest == loadedChartRequest ? chartBundle : nil
    }

    func selectChartTimeframe(_ timeframe: String) {
        guard chartTimeframes.contains(timeframe), timeframe != chartTimeframe else { return }
        chartTimeframeOverride = timeframe
        selectedTradeId = nil
        chartFocusRange = nil
        brushedRange = nil
        visibleRange = nil
    }

    func universeName(_ id: String?) -> String {
        guard let id, !id.isEmpty else { return "—" }
        return workspace?.universe(id)?.name ?? id
    }

    func sourceName(_ id: String?) -> String {
        guard let id, !id.isEmpty else { return String(localized: "未选择") }
        return latestSources.first(where: { $0.id == id })?.name ?? id
    }

    func sourceTimezone(_ id: String?) -> String {
        sources.first(where: { $0.id == id })?.timezone ?? workspace?.source(id)?.timezone ?? "UTC"
    }

    var selectedRun: BacktestRunSummary? {
        runs.first(where: { $0.runId == selectedRunId }) ?? runs.first(where: { $0.sweepId == nil })
    }

    private var canUseWorkspace: Bool { !isShuttingDown && client.isReady && engineStartError == nil }

    func isCurrentGeneration(_ generation: UInt64) -> Bool {
        canUseWorkspace && workspaceGeneration == generation && !Task.isCancelled
    }

    private var canInitializeWorkspace: Bool {
        EngineProcessManager.canonical(workspaceURL) == EngineProcessManager.canonical(defaultWorkspaceURL)
    }

    func bootstrap() async {
        guard !didBootstrap, !isShuttingDown else { return }
        didBootstrap = true
        showTranslocationNotice = engineManager.isTranslocated
        let generation = workspaceGeneration
        engineManager.syncStableQbSymlink()
        refreshAgentMCPStatuses()
        refreshRecentWorkspaces()
        NotificationCenter.default.addObserver(
            forName: NSApplication.didBecomeActiveNotification,
            object: nil,
            queue: .main
        ) { [weak self] _ in
            Task { @MainActor in
                guard let self, !self.isShuttingDown else { return }
                self.refreshAgentMCPStatuses()
                self.refreshRecentWorkspaces()
            }
        }
        if let explicitExternalEngineURL {
            applyConnection(EngineConnection(baseURL: explicitExternalEngineURL, mode: .external))
            await refreshAll()
            if isCurrentGeneration(generation) { attachEvents() }
            return
        }

        let savedPath = workspaceURL.path
        let target = recentWorkspaces.first { $0.path == savedPath }?.url ?? workspaceURL
        var scoped = accessWorkspace(target)
        defer { scoped?.stopAccessingSecurityScopedResource() }
        let initialize = EngineProcessManager.canonical(target) == EngineProcessManager.canonical(defaultWorkspaceURL)
        let result = await engineManager.startIfNeeded(workspace: target, explicitURL: nil,
                                                       initIfMissing: initialize)
        guard !isShuttingDown, workspaceGeneration == generation else { return }
        switch result {
        case .success(let connection):
            workspaceURL = target.standardizedFileURL
            activeSecurityScopedURL = scoped
            scoped = nil
            applyConnection(connection)
        case .failure(let error):
            reportStartFailure(error)
            return
        }

        let epoch = recoveryEpoch
        await refreshAll()
        guard isCurrentConnection(generation: generation, epoch: epoch), isConnected else { return }
        if RecentWorkspacesStore.isValidWorkspace(at: target), let workspace {
            recentWorkspaces = recentStore.recordOpened(target, name: workspace.name, replacing: savedPath)
            recentWorkspaceValidity = recentStore.validateAll()
            if workspaceURL.path != savedPath { preferences.set(workspaceURL.path, forKey: "workspacePath") }
        }
        attachEvents()
    }

    private func applyConnection(_ connection: EngineConnection) {
        if workspace != nil { factorDataDidChange() }
        client.connect(to: connection.baseURL)
        engineMode = connection.mode
        alpaca?.stop()
        let session = AlpacaSession(client: client, workspace: workspaceURL, preferences: preferences,
                                    send: connection.mode == .managed ? engineManager.alpacaSender() : nil)
        session.onPublication = { [weak self, weak session] in
            guard let self, self.alpaca === session else { return }
            await self.refreshAll()
            if self.alpaca === session { await self.loadSources() }
        }
        alpaca = session
        session.start()
        engineStartError = nil
        statusBanner = nil
        recovery.beginConnection()
        let generation = workspaceGeneration
        let epoch = recoveryEpoch
        engineManager.onManagedExit = { [weak self] _ in
            self?.handleManagedDisconnect(generation: generation, epoch: epoch)
        }
    }

    private func reportStartFailure(_ error: EngineStartError) {
        engineStartError = error.message
        isConnected = false
        statusBanner = error.message
        engineConflict = error.conflict
        initialLoadDone = true
    }

    func stopConflictingEngine(_ conflict: EngineConflict) async {
        guard !isShuttingDown, !isSwitchingWorkspace, engineConflict == conflict else { return }
        let scoped = accessWorkspace(conflict.workspace)
        defer { scoped?.stopAccessingSecurityScopedResource() }
        statusBanner = String(localized: "正在核实引擎进程…")
        let revision = statusBannerRevision
        let sent = await EngineProcessManager.stopConflictingEngine(conflict)
        guard !isShuttingDown, statusBannerRevision == revision else { return }
        statusBanner = sent ? String(localized: "已请求停止引擎，请在进程退出后重新打开工作区。")
                            : String(localized: "无法确认或停止该工作区的引擎，请检查进程后重新打开工作区。")
    }

    private func isCurrentConnection(generation: UInt64, epoch: UInt64) -> Bool {
        isCurrentGeneration(generation) && recoveryEpoch == epoch && !recovery.isInterrupted
    }

    private func attachEvents() {
        if isConnected {
            activeWorkspacePointer.publish(workspace: workspaceURL, externalEngine: explicitExternalEngineURL)
        }
        let generation = workspaceGeneration
        let epoch = recoveryEpoch
        client.connectEvents(
            onEvent: { [weak self] data in
                guard let self, self.isCurrentConnection(generation: generation, epoch: epoch) else { return }
                self.handleEvent(data)
            },
            onStatus: { [weak self] ok in
                guard let self, self.isCurrentConnection(generation: generation, epoch: epoch) else { return }
                self.isAgentLive = ok
                if ok, self.isConnected {
                    self.recovery.didConnect(at: ContinuousClock().now)
                } else if !ok, self.isExternalEngine {
                    self.clearAgentActivity()
                } else if !ok {
                    self.handleManagedDisconnect(generation: generation, epoch: epoch)
                }
            }
        )
    }

    private func handleManagedDisconnect(generation: UInt64, epoch: UInt64) {
        guard isCurrentConnection(generation: generation, epoch: epoch), !isExternalEngine else { return }
        isConnected = false
        isAgentLive = false
        alpaca?.stop()
        clearAgentActivity()
        initialLoadDone = true
        client.disconnectEvents()
        guard recovery.disconnect(workspace: EngineProcessManager.canonical(workspaceURL),
                                  at: ContinuousClock().now, canRecover: recoveryTask == nil) else { return }

        recoveryTask = Task { [weak self] in
            guard let self, self.isCurrentGeneration(generation) else { return }
            defer { if self.workspaceGeneration == generation { self.recoveryTask = nil } }
            await self.recoverEngine(generation: generation)
        }
    }

    private func clearAgentActivity() {
        agentWorking = false
        agentTool = nil
        agentCalls = 0
        agentIdle?.cancel()
    }

    private func recoverEngine(generation: UInt64) async {
        let epoch = recoveryEpoch
        let result = await engineManager.startIfNeeded(workspace: workspaceURL, explicitURL: nil,
                                                       initIfMissing: canInitializeWorkspace)
        guard isCurrentGeneration(generation), recoveryEpoch == epoch else { return }
        switch result {
        case .success(let connection):
            applyConnection(connection)
            await refreshAll()
            if isCurrentConnection(generation: generation, epoch: epoch), isConnected { attachEvents() }
        case .failure(let error):
            reportStartFailure(error)
        }
    }

    func shutdownEngine() {
        isShuttingDown = true
        workspaceGeneration &+= 1
        demoSeedTask?.cancel()
        recoveryTask?.cancel()
        uiContextSyncTask?.cancel()
        agentIdle?.cancel()
        client.disconnectEvents()
        alpaca?.stop()
        engineManager.stopManagedEngine()
        activeSecurityScopedURL?.stopAccessingSecurityScopedResource()
        activeSecurityScopedURL = nil
    }

    func refreshAll() async {
        guard canUseWorkspace, !recovery.isInterrupted else { return }
        let generation = workspaceGeneration
        let epoch = recoveryEpoch
        labelRevision &+= 1
        let labelLoad = labelRevision
        do {
            async let wsReq = client.fetchWorkspace()
            async let facReq = client.fetchFactors()
            async let runsReq = client.fetchRuns()
            // Core workspace loading also supports engines that predate labels.
            async let labelsReq = try? client.fetchLabels()
            let (ws, fetchedFactors, fetchedRuns) = try await (wsReq, facReq, runsReq)
            guard isCurrentConnection(generation: generation, epoch: epoch) else { return }

            let symbol = selectedSymbol
            let fallback = await benchmarkFallback(for: symbol, in: ws)
            let fetchedLabels = await labelsReq
            guard isCurrentConnection(generation: generation, epoch: epoch) else { return }

            let priorEval = evalSourceId ?? defaultEvalSourceId
            let priorChart = chartSourceId ?? defaultChartSourceId
            if let workspace, workspace.universes != ws.universes || workspace.sources != ws.sources
                || workspace.defaultUniverse != ws.defaultUniverse || workspace.markets != ws.markets
                || factors != fetchedFactors {
                factorDataDidChange()
            }
            self.workspace = ws
            syncWorkspaceTrust(ws)
            sourceLoadGeneration &+= 1
            sources = []
            isLoadingSources = false
            let didFallback = selectedSymbol == symbol && fallback != nil
            if selectedSymbol == symbol, let fallback {
                selectedSymbol = fallback
                chartSourceId = nil
                chartRequiresSource = false
            }
            reconcileSourceSelections(priorEval: priorEval, priorChart: didFallback ? nil : priorChart)
            self.isConnected = true
            self.factors = fetchedFactors
            if selectedFactorId == nil {
                selectedFactorId = fetchedFactors.first?.id
            }
            self.runs = fetchedRuns
            if selectedRunId == nil {
                selectedRunId = fetchedRuns.first { $0.sweepId == nil }?.runId
            }

            if let fetchedLabels, labelLoad > latestLabelLoad {
                latestLabelLoad = labelLoad
                var merged = Dictionary(fetchedLabels.map { ($0.key, $0) }, uniquingKeysWith: { _, last in last })
                // A GET that overlapped an edit cannot replace its optimistic or acknowledged value.
                for key in Set(pendingLabelEdits.keys).union(labelWriteRevisions.keys.filter {
                    labelWriteRevisions[$0, default: 0] > labelLoad
                }) {
                    merged[key] = labels[key]
                }
                labels = merged
            }

            // Load only what the active tab immediately shows; other tabs load lazily when visited.
            switch selectedTab {
            case .factors:
                await refreshFactorPage()
            case .strategies:
                if let rid = selectedRunId {
                    await loadEquity(runId: rid)
                    if isCurrentConnection(generation: generation, epoch: epoch) { await loadRunSymbols(runId: rid) }
                }
            case .chart:
                await loadChart()
            case .data:
                await loadSources()
            }
        } catch {
            guard isCurrentConnection(generation: generation, epoch: epoch) else { return }
            self.isConnected = false
            self.statusBanner = String(localized: "无法连接引擎 (\(client.baseURL.absoluteString))：\(error.localizedDescription)")
        }
        if isCurrentConnection(generation: generation, epoch: epoch) {
            initialLoadDone = true
            if isConnected { seedDemoWorkspace(automatically: true) }
        }
    }

    func editLabel(_ key: LabelKey, _ edit: LabelEdit) throws {
        guard canUseWorkspace, !recovery.isInterrupted, !isSwitchingWorkspace else {
            statusBanner = String(localized: "无法保存标签")
            return
        }
        let original = labels[key]
        let current = original ?? emptyLabel(key)
        let updated = try edit.applying(to: current)
        guard updated != current else { return }
        labels[key] = updated
        labelRevision &+= 1
        labelWriteRevisions[key] = labelRevision
        if pendingLabelEdits[key] != nil {
            pendingLabelEdits[key]?.edits.append(edit)
        } else {
            pendingLabelEdits[key] = PendingLabelEdits(confirmed: original, edits: [edit])
            let generation = workspaceGeneration
            let epoch = recoveryEpoch
            Task { await sendLabelEdits(key, generation: generation, epoch: epoch) }
        }
    }

    private func emptyLabel(_ key: LabelKey) -> ResearchLabel {
        ResearchLabel(kind: key.kind, id: key.id, tags: [], archived: false)
    }

    private func sendLabelEdits(_ key: LabelKey, generation: UInt64, epoch: UInt64) async {
        // Send one edit at a time per label. Reapply later edits to the last acknowledged label.
        while workspaceGeneration == generation, let pending = pendingLabelEdits[key],
              let edit = pending.edits.first {
            var confirmed = pending.confirmed
            do {
                guard isCurrentConnection(generation: generation, epoch: epoch) else { throw CancellationError() }
                let next = try edit.applying(to: confirmed ?? emptyLabel(key))
                switch edit {
                case .add, .remove:
                    confirmed = try await client.setLabels(kind: key.kind, id: key.id, tags: next.tags, archived: nil)
                case .archive:
                    confirmed = try await client.setLabels(kind: key.kind, id: key.id, tags: nil, archived: next.archived)
                }
            } catch {
                if isCurrentConnection(generation: generation, epoch: epoch) {
                    statusBanner = String(localized: "无法保存标签：\(error.localizedDescription)")
                }
            }
            guard workspaceGeneration == generation, !isShuttingDown, var remaining = pendingLabelEdits[key] else { return }
            if !isCurrentConnection(generation: generation, epoch: epoch) {
                labels[key] = pending.confirmed
                pendingLabelEdits[key] = nil
                return
            }
            remaining.confirmed = confirmed
            remaining.edits.removeFirst()
            labelRevision &+= 1
            labelWriteRevisions[key] = labelRevision
            pendingLabelEdits[key] = remaining.edits.isEmpty ? nil : remaining
            labels[key] = remaining.edits.reduce(confirmed) { label, edit in
                (try? edit.applying(to: label ?? emptyLabel(key))) ?? label
            }
        }
    }

    private func benchmarkFallback(for symbol: String, in workspace: WorkspaceInfo) async -> String? {
        let market = marketOf(symbol)
        let activeSources = workspace.sources.filter(\.isActive)
        let marketSources = activeSources.filter { $0.market == market }
        guard !marketSources.isEmpty else {
            let defaultMarket = workspace.universe(workspace.defaultUniverse)?.market
            let availableMarkets = workspace.markets.filter { market in
                activeSources.contains { $0.market == market.market }
            }
            return (availableMarkets.first { $0.market == defaultMarket } ?? availableMarkets.first)?.defaultBenchmark
        }

        guard let benchmark = workspace.market(market)?.defaultBenchmark, benchmark != symbol,
              !workspace.universes.contains(where: { $0.market == market && $0.symbols.contains(symbol) }),
              let code = symbol.split(separator: ":").last else { return nil }
        // A source failure leaves membership unknown. Only an exact miss from every source
        // establishes that an instrument outside the loaded universes is unavailable.
        return await withTaskGroup(of: Bool?.self) { group in
            for source in marketSources {
                group.addTask {
                    let hits = try? await self.client.searchInstruments(sourceId: source.id, query: String(code), limit: 1)
                    return hits.map { $0.contains { $0.id == symbol } }
                }
            }
            for await exists in group where exists != false {
                group.cancelAll()
                return nil
            }
            return benchmark
        }
    }

    func loadEquity(runId: String) async {
        guard canUseWorkspace else { return }
        let generation = workspaceGeneration
        if let eq = try? await client.fetchEquityCurve(runId: runId), isCurrentGeneration(generation) {
            equityCurves[runId] = eq
        }
    }

    func loadRunSymbols(runId: String) async {
        guard canUseWorkspace else { return }
        let generation = workspaceGeneration
        if runSymbols[runId] == nil,
           let symbols = try? await client.fetchRunSymbols(runId: runId, sortBy: "pnl"),
           isCurrentGeneration(generation) {
            runSymbols[runId] = symbols
        }
    }

    func setRunVerdict(runId: String, verdict: String, reason: String = "") async {
        guard canUseWorkspace else { return }
        let generation = workspaceGeneration
        do {
            let updated = try await client.updateVerdict(runId: runId, verdict: verdict, reason: reason)
            guard isCurrentGeneration(generation) else { return }
            if let idx = runs.firstIndex(where: { $0.runId == runId }) {
                runs[idx] = updated
            }
        } catch {
            if isCurrentGeneration(generation) { statusBanner = error.localizedDescription }
        }
    }

    /// Open K-line for a specific run and instrument (or pick the run's most actively traded instrument if nil).
    func openChartForRun(_ run: BacktestRunSummary, symbol: String? = nil) {
        guard canUseWorkspace else { return }
        selectedRunId = run.runId
        chartSourceId = nil
        if let symbol {
            selectedSymbol = symbol
        } else if let rows = runSymbols[run.runId],
                  let first = RunSymbolSummary.orderedByTradeCount(rows).first {
            selectedSymbol = first.symbol
        }
        selectedTab = .chart
        workspaceTask { _ in await self.loadChart() }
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
        guard canUseWorkspace, !isLoadingSources else { return }
        let generation = workspaceGeneration
        let sourceGeneration = sourceLoadGeneration
        isLoadingSources = true
        let list = try? await client.fetchSources(probe: true)
        guard workspaceGeneration == generation, sourceLoadGeneration == sourceGeneration else { return }
        isLoadingSources = false
        guard let list, isCurrentGeneration(generation) else { return }
        applySources(list)
        if selectedTab == .factors { await refreshFactorPage() }
    }

    private func applySources(_ list: [SourceInfo]) {
        if list != sources { factorDataDidChange() }
        let priorEval = evalSourceId ?? defaultEvalSourceId
        let priorChart = chartSourceId ?? defaultChartSourceId
        sources = list
        workspace?.sources = list
        reconcileSourceSelections(priorEval: priorEval, priorChart: priorChart)
    }

    private func reconcileSourceSelections(priorEval: String?, priorChart: String?) {
        if let priorEval, !sources(forMarket: effectiveEvalUniverse?.market).contains(where: { $0.id == priorEval }) {
            evalSourceId = nil
            evalRequiresSource = true
            factorCorrGen &+= 1
            invalidateFactorEvaluation()
            factorCorr = nil
            isCorrelating = false
        }
        if let priorChart, !chartSources(forMarket: marketOf(selectedSymbol)).contains(where: { $0.id == priorChart }) {
            chartSourceId = nil
            chartRequiresSource = true
            chartBundle = nil
            chartLoadGeneration &+= 1
            isLoadingChart = false
        }
    }

    func reloadRegistry() async {
        guard canUseWorkspace, !isReloadingRegistry else { return }
        let generation = workspaceGeneration
        isReloadingRegistry = true
        defer { if workspaceGeneration == generation { isReloadingRegistry = false } }
        do {
            try await client.reloadRegistry()
            guard isCurrentGeneration(generation) else { return }
            factorDataDidChange()
            await refreshAll()
            if isCurrentGeneration(generation), selectedTab != .data { await loadSources() }
        } catch {
            if isCurrentGeneration(generation) { statusBanner = error.localizedDescription }
        }
    }

    private func syncWorkspaceTrust(_ workspace: WorkspaceInfo) {
        workspaceTrust = workspace.trust
        guard let trust = workspace.trust, !trust.trusted, !isExternalEngine else {
            if !isChangingTrust { closeTrustReview() }
            return
        }
        let review = WorkspaceTrustReview(path: workspace.rootDir, info: trust)
        if declinedTrustReview != review.key { declinedTrustReview = nil }
        if !isShowingTrustReview, !isChangingTrust, declinedTrustReview == nil, !trust.customAdapters.isEmpty {
            trustError = nil
            trustReview = review
            showTrustSheet = true
        }
    }

    func openWorkspaceTrustSheet(inSettings: Bool = false) {
        guard !isExternalEngine, !isSwitchingWorkspace, !isChangingTrust, !isShowingTrustReview,
              let workspace, let trust = workspaceTrust, !trust.trusted else { return }
        trustError = nil
        trustReview = WorkspaceTrustReview(path: workspace.rootDir, info: trust)
        if inSettings {
            showSettingsTrustSheet = true
        } else {
            showTrustSheet = true
        }
    }

    private func closeTrustReview() {
        showTrustSheet = false
        showSettingsTrustSheet = false
    }

    func declineWorkspaceTrust(_ review: WorkspaceTrustReview) {
        guard !isChangingTrust, trustReview == review else { return }
        declinedTrustReview = review.key
        closeTrustReview()
    }

    func trustCurrentWorkspace(_ review: WorkspaceTrustReview) async {
        guard !isExternalEngine, !isSwitchingWorkspace, !isChangingTrust, !isReloadingRegistry,
              isShowingTrustReview, trustReview == review, workspace?.rootDir == review.path else { return }
        let generation = workspaceGeneration
        isChangingTrust = true
        trustError = nil
        defer { isChangingTrust = false }
        let result = await engineManager.runWorkspaceTrust(.trust(expectedSha256: review.info.registrySha256),
                                                           workspacePath: review.path)
        guard isCurrentGeneration(generation) else { return }
        if result.exitCode == 0 {
            await reloadRegistry()
            if isCurrentGeneration(generation) { closeTrustReview() }
        } else if result.stderr.contains("registry.toml changed") {
            await reloadRegistry()
            guard isCurrentGeneration(generation) else { return }
            if let workspace, let trust = workspaceTrust, workspace.rootDir == review.path {
                trustReview = WorkspaceTrustReview(path: workspace.rootDir, info: trust)
            }
            trustError = String(localized: "registry.toml 已变更，请重新核对命令后再确认")
        } else {
            trustError = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
        }
    }

    func untrustCurrentWorkspace() async {
        guard !isExternalEngine, !isSwitchingWorkspace, !isChangingTrust, !isReloadingRegistry,
              let workspace, let trust = workspaceTrust, trust.trusted else { return }
        let generation = workspaceGeneration
        isChangingTrust = true
        defer { isChangingTrust = false }
        let result = await engineManager.runWorkspaceTrust(.untrust, workspacePath: workspace.rootDir)
        guard isCurrentGeneration(generation) else { return }
        if result.exitCode == 0 {
            declinedTrustReview = WorkspaceTrustReview(path: workspace.rootDir, info: trust).key
            await reloadRegistry()
        } else {
            statusBanner = result.stderr.trimmingCharacters(in: .whitespacesAndNewlines)
        }
    }

    func backtestSource(_ id: String?, market: String?) -> SourceInfo? {
        latestSources.first { $0.id == id && (market == nil || $0.market == market) }
    }

    func recheckBacktestSource(_ id: String, market: String?) async throws -> Bool {
        let generation = workspaceGeneration
        let list = try await client.fetchSources(probe: false)
        guard isCurrentGeneration(generation) else { return false }
        let active = list.contains { $0.id == id && (market == nil || $0.market == market) && $0.isActive }
        if !active { applySources(list) }
        return active
    }

    func factorDataDidChange() {
        dataRevision &+= 1
        invalidateFactorEvaluation()
        factorCorr = nil
        factorCorrError = nil
        isCorrelating = false
    }

    func applyClassicAdoption(_ factor: FactorSpec) {
        if let index = factors.firstIndex(where: { $0.id == factor.id }) {
            if factors[index] != factor { factors[index] = factor }
        } else {
            factors.append(factor)
            factors.sort { $0.id < $1.id }
        }
    }

    private func invalidateFactorEvaluation() {
        factorEvalGen &+= 1
        activeFactorEvaluation = nil
        failedFactorEvaluation = nil
    }

    private var factorEvaluationScope: FactorEvaluationScope? {
        guard let sourceId = evalSourceId ?? defaultEvalSourceId else { return nil }
        return FactorEvaluationScope(workspaceGeneration: workspaceGeneration, dataRevision: dataRevision,
                                     universeId: effectiveEvalUniverse?.id, sourceId: sourceId,
                                     window: evalWindow.range(endingAt: workspaceDataEnd))
    }

    var selectedFactorEvaluationKey: FactorEvaluationKey? {
        guard let id = selectedFactorId, !id.isEmpty, let scope = factorEvaluationScope else { return nil }
        return FactorEvaluationKey(scope: scope, factorId: id)
    }

    func warmSelectedFactorIfNeeded() async {
        guard canUseWorkspace, selectedTab == .factors, factorPageSection == .mine, compareFactorIds.count < 2,
              let key = selectedFactorEvaluationKey, activeFactorEvaluation?.key != key else { return }
        if displayCachedEvaluation(for: key) { return }
        await evaluateSelectedFactor(factorId: key.factorId)
    }

    private func refreshFactorPage() async {
        guard factorPageSection == .mine else { return }
        if compareFactorIds.count >= 2 {
            await correlateFactors(compareFactorIds)
        } else if let selectedFactorId {
            await evaluateSelectedFactor(factorId: selectedFactorId)
        }
    }

    func evaluateSelectedFactor(factorId: String) async {
        guard canUseWorkspace, !Task.isCancelled else { return }
        if selectedFactorId != factorId { selectedFactorId = factorId }
        guard let key = selectedFactorEvaluationKey else { return }
        guard activeFactorEvaluation?.key != key, !displayCachedEvaluation(for: key) else { return }
        invalidateFactorEvaluation()
        let gen = factorEvalGen
        let scope = key.scope
        let generation = scope.workspaceGeneration
        activeFactorEvaluation = (key, .now)
        defer {
            if workspaceGeneration == generation, factorEvalGen == gen { activeFactorEvaluation = nil }
        }
        do {
            let result = try await client.evaluateFactorHorizons(
                id: factorId,
                universeId: scope.universeId,
                sourceId: scope.sourceId,
                window: scope.window,
                primaryHorizon: key.forwardDays,
                quantiles: key.quantiles
            )
            guard isCurrentGeneration(generation), factorEvalGen == gen, selectedFactorEvaluationKey == key else { return }
            cachedFactorEvaluations.insert((key, result), at: 0)
            if cachedFactorEvaluations.count > Self.factorEvaluationCacheCapacity {
                cachedFactorEvaluations.removeLast()
            }
            displayEvaluation(result, for: key)
        } catch {
            guard isCurrentGeneration(generation), factorEvalGen == gen, selectedFactorEvaluationKey == key else { return }
            failedFactorEvaluation = (key, error.localizedDescription)
        }
        activeFactorEvaluation = nil
        await syncUiContext()
    }

    private func displayCachedEvaluation(for key: FactorEvaluationKey) -> Bool {
        guard let index = cachedFactorEvaluations.firstIndex(where: { $0.key == key }) else { return false }
        let hit = cachedFactorEvaluations.remove(at: index)
        cachedFactorEvaluations.insert(hit, at: 0)
        invalidateFactorEvaluation()
        displayEvaluation(hit.result, for: key)
        return true
    }

    private func displayEvaluation(_ result: FactorHorizonBatch, for key: FactorEvaluationKey) {
        displayedFactorEvaluation = DisplayedFactorEvaluation(
            key: key, result: result,
            factorName: factors.first { $0.id == key.factorId }?.name ?? key.factorId,
            universeName: universeName(key.scope.universeId ?? result.universeId),
            window: key.scope.window == nil ? .all : evalWindow
        )
    }

    func correlateFactors(_ ids: [String]) async {
        guard canUseWorkspace else { return }
        let generation = workspaceGeneration
        if compareFactorIds != ids { compareFactorIds = ids }
        factorCorrGen &+= 1
        let gen = factorCorrGen
        guard let scope = factorEvaluationScope else {
            factorCorr = nil
            factorCorrError = nil
            isCorrelating = false
            return
        }
        factorCorr = nil
        factorCorrError = nil
        isCorrelating = true
        defer { if workspaceGeneration == generation, factorCorrGen == gen { isCorrelating = false } }
        do {
            let r = try await client.factorCorrelation(
                ids: ids,
                universeId: scope.universeId,
                sourceId: scope.sourceId,
                window: scope.window
            )
            guard isCurrentGeneration(generation), factorCorrGen == gen, compareFactorIds == ids,
                  factorEvaluationScope == scope else { return }
            factorCorr = r
        } catch {
            guard isCurrentGeneration(generation), factorCorrGen == gen, compareFactorIds == ids,
                  factorEvaluationScope == scope else { return }
            factorCorrError = error.localizedDescription
        }
        await syncUiContext()
    }

    func compareRuns(_ ids: [String]) async {
        guard canUseWorkspace else { return }
        let generation = workspaceGeneration
        if compareRunIds != ids { compareRunIds = ids }
        for id in ids where equityCurves[id] == nil {
            guard isCurrentGeneration(generation) else { return }
            await loadEquity(runId: id)
        }
    }

    func toggleCompareFactor(_ id: String) {
        guard canUseWorkspace else { return }
        var set: Set<String> = compareFactorIds.count >= 2
            ? Set(compareFactorIds)
            : (selectedFactorId.map { [$0] } ?? [])
        if set.contains(id) {
            set.remove(id)
        } else {
            set.insert(id)
        }
        let ordered = FactorCategory.groups(factors).flatMap(\.factors).map(\.id).filter(set.contains)
        if ordered.count >= 2 {
            if compareFactorIds != ordered { compareFactorIds = ordered }
            workspaceTask { _ in await self.correlateFactors(ordered) }
        } else {
            if !compareFactorIds.isEmpty { compareFactorIds = [] }
            if factorCorr != nil { factorCorr = nil }
            if factorCorrError != nil { factorCorrError = nil }
            if let remaining = ordered.first {
                if selectedFactorId != remaining { selectedFactorId = remaining }
                workspaceTask { _ in
                    guard self.selectedFactorId == remaining else { return }
                    await self.evaluateSelectedFactor(factorId: remaining)
                }
            }
        }
    }

    func toggleCompareRun(_ id: String) {
        guard canUseWorkspace else { return }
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
            workspaceTask { _ in await self.compareRuns(ordered) }
        } else {
            if !compareRunIds.isEmpty { compareRunIds = [] }
            if let remaining = ordered.first {
                if selectedRunId != remaining { selectedRunId = remaining }
                workspaceTask { generation in
                    await self.loadEquity(runId: remaining)
                    if self.isCurrentGeneration(generation) { await self.loadChart() }
                }
            }
        }
    }

    /// Latest date any registered source has (for relative windows); falls back to today.
    var workspaceDataEnd: String {
        let ends = (sources.isEmpty ? workspace?.sources ?? [] : sources).compactMap { $0.coverage?.dateRange.last }
        return ends.max() ?? QB.localToday()
    }

    func loadChart() async {
        guard canUseWorkspace, !selectedSymbol.isEmpty else { return }
        let generation = workspaceGeneration
        chartLoadGeneration &+= 1
        let load = chartLoadGeneration
        if let chartSourceId, !chartSources(forMarket: marketOf(selectedSymbol)).contains(where: { $0.id == chartSourceId }) {
            self.chartSourceId = nil
            chartRequiresSource = true
        }
        guard let request = chartRequest else {
            loadedChartRequest = nil
            chartBundle = nil
            chartError = nil
            isLoadingChart = false
            return
        }
        chartError = nil
        isLoadingChart = true
        defer { if workspaceGeneration == generation, chartLoadGeneration == load { isLoadingChart = false } }
        do {
            let bundle: ChartBundle
            if let segment = request.segment {
                bundle = try await client.segmentBundle(segment, timeframe: request.timeframe,
                                                        timezone: sourceTimezone(request.sourceId), factor: request.factorId)
            } else {
                bundle = try await client.fetchChartBundle(
                    instrumentId: request.symbol,
                    sourceId: request.sourceId,
                    universeId: request.universeId,
                    // The API serves native 1m/5m/1h through an omitted timeframe and run_id.
                    runId: request.apiTimeframe == nil ? nil : request.runId,
                    factorId: request.factorId,
                    timeframe: request.apiTimeframe
                )
            }
            guard isCurrentGeneration(generation), chartLoadGeneration == load, chartRequest == request else { return }
            loadedChartRequest = request
            chartBundle = bundle
            chartError = nil
        } catch {
            guard isCurrentGeneration(generation), chartLoadGeneration == load, chartRequest == request else { return }
            loadedChartRequest = nil
            chartBundle = nil
            let failure = error as NSError
            if request.segment != nil, failure.domain == "QuantBenchEngine", failure.code == 409 {
                chartError = String(localized: "行情已更新，请重新选择标的")
                segmentReselection = request.symbol
                showSymbolSearch = true
            } else {
                chartError = error.localizedDescription
            }
        }
        await syncUiContext()
    }

    func selectChartSource(_ id: String?) {
        chartRequiresSource = id == nil && defaultChartSourceId == nil
        chartSourceId = id
        if let id, let historicalChartSourceId, historicalChartSourceId != id {
            selectedRunId = nil
        }
    }

    /// Jump to an instrument's K-line (from ⌘K search or an Agent).
    func openInstrument(_ id: String, sourceId: String?, segment: SegmentSelection? = nil) {
        guard canUseWorkspace else { return }
        selectedSymbol = id
        selectChartSource(sourceId)
        segmentSelection = segment
        segmentReselection = nil
        if segment != nil {
            selectedRunId = nil
            clearSegmentFocus()
        }
        if let run = selectedRun, !runCanHold(run, id) { selectedRunId = nil }
        selectedTab = .chart
        workspaceTask { _ in await self.loadChart() }
    }

    func showCurrentSegment() {
        guard segmentSelection?.current == true else { return }
        segmentSelection?.currentOnly = true
        clearSegmentFocus()
    }

    private func clearSegmentFocus() {
        selectedTradeId = nil
        chartFocusRange = nil
        brushedRange = nil
        visibleRange = nil
    }

    func focusTrade(_ trade: TradeRecord) {
        guard canUseWorkspace else { return }
        selectedTradeId = trade.id
        chartFocusRange = Self.tradeFocusRange(date: trade.date, timeframe: chartTimeframe,
                                              market: marketOf(selectedSymbol))
        workspaceTask { _ in await self.syncUiContext() }
    }

    static func tradeFocusRange(date raw: String, timeframe: String, market: String?) -> [String]? {
        guard let date = QB.parseBarTime(raw) ?? Double(raw).flatMap({ seconds in
            seconds.isFinite ? Date(timeIntervalSince1970: seconds) : nil
        }) else { return nil }

        // Match the engine's daily and session-anchored 4h annualization. For native
        // intraday bars, estimate from the regular session length and bar duration.
        let tradingDays: Double
        let sessionMinutes: Double
        switch market {
        case "CRYPTO": (tradingDays, sessionMinutes) = (365, 1440)
        case "CN": (tradingDays, sessionMinutes) = (242, 240)
        case "HK": (tradingDays, sessionMinutes) = (246, 330)
        default: (tradingDays, sessionMinutes) = (252, 390)
        }
        let barsPerYear: Double
        switch timeframe {
        case "1w": barsPerYear = 52
        case "4h": barsPerYear = tradingDays * (market == "CRYPTO" ? 6 : 2)
        case "1h": barsPerYear = tradingDays * ceil(sessionMinutes / 60)
        case "5m": barsPerYear = tradingDays * sessionMinutes / 5
        case "1m": barsPerYear = tradingDays * sessionMinutes
        default: barsPerYear = tradingDays
        }
        let span = 60 * 365 * 86400 / barsPerYear
        let bounds = [date.addingTimeInterval(-span), date.addingTimeInterval(span)]
        if timeframe == "1d" || timeframe == "1w" {
            return bounds.map { QB.dateParser.string(from: $0) }
        }
        return bounds.map { $0.ISO8601Format() }
    }

    func syncUiContext() async {
        guard canUseWorkspace else { return }
        let generation = workspaceGeneration
        uiContextSyncTask?.cancel()
        uiContextSyncTask = Task { @MainActor [weak self] in
            try? await Task.sleep(for: .milliseconds(250))
            guard let self, self.isCurrentGeneration(generation) else { return }
            let ctx = UiContext(
                activeTab: self.selectedTab.rawValue,
                sourceId: self.chartRequest?.sourceId,
                universeId: self.selectedTab == .factors ? self.effectiveEvalUniverse?.id
                    : self.selectedRun?.universeId ?? self.effectiveEvalUniverse?.id,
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
        agentMCPStatuses = detectMCPStatuses()
    }

    func jumpToAgentAction(_ action: AgentActionEvent) {
        guard canUseWorkspace else { return }
        switch action.target {
        case .factor(let id):
            compareFactorIds = []
            factorPageSection = .mine
            selectedTab = .factors
            workspaceTask { _ in await self.evaluateSelectedFactor(factorId: id) }
        case .run(let id):
            compareRunIds = []
            selectedRunId = id
            selectedTab = .strategies
            workspaceTask { generation in
                await self.loadEquity(runId: id)
                if self.isCurrentGeneration(generation) { await self.loadChart() }
            }
        case .chart(let symbol, let date):
            selectedSymbol = symbol
            selectedTab = .chart
            workspaceTask { generation in
                await self.loadChart()
                guard self.isCurrentGeneration(generation) else { return }
                if let date, let d = QB.date(date) {
                    let cal = Calendar.current
                    if let from = cal.date(byAdding: .day, value: -35, to: d),
                       let to = cal.date(byAdding: .day, value: 35, to: d) {
                        self.chartFocusRange = [QB.dateParser.string(from: from), QB.dateParser.string(from: to)]
                    }
                }
            }
        }
    }

    private func workspaceTask(_ operation: @escaping @MainActor (UInt64) async -> Void) {
        let generation = workspaceGeneration
        Task { [weak self] in
            guard self?.isCurrentGeneration(generation) == true else { return }
            await operation(generation)
        }
    }

    private func reloadRuns(selectFirst: Bool) {
        workspaceTask { generation in
            guard let runs = try? await self.client.fetchRuns(), self.isCurrentGeneration(generation) else { return }
            self.runs = runs
            guard selectFirst, let first = runs.first(where: { $0.sweepId == nil }) else { return }
            self.selectedRunId = first.runId
            await self.loadEquity(runId: first.runId)
            guard self.isCurrentGeneration(generation) else { return }
            await self.loadRunSymbols(runId: first.runId)
            if self.isCurrentGeneration(generation) { await self.loadChart() }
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
            recentAgentLog.insert(String(localized: "注册因子 \(fname)"), at: 0)
            if !fid.isEmpty {
                recordAgentAction(AgentActionEvent(label: fname, iconName: "function", target: .factor(fid)))
            }
            if fid.hasPrefix("classic."), let fObj,
               let data = try? JSONSerialization.data(withJSONObject: fObj),
               let factor = try? JSONDecoder().decode(FactorSpec.self, from: data) {
                applyClassicAdoption(factor)
            } else {
                factorDataDidChange()
                workspaceTask { _ in await self.refreshAll() }
            }
        case "run_completed":
            let rObj = obj["run"] as? [String: Any]
            let rid = (rObj?["run_id"] as? String) ?? ""
            let rname = (rObj?["strategy_name"] as? String) ?? String(localized: "新回测")
            recentAgentLog.insert(String(localized: "完成回测 \(rname)"), at: 0)
            if !rid.isEmpty {
                recordAgentAction(AgentActionEvent(label: rname, iconName: "chart.line.uptrend.xyaxis", target: .run(rid)))
            }
            reloadRuns(selectFirst: rObj?["sweep_id"] as? String == nil)
        case "verdict_updated":
            reloadRuns(selectFirst: false)
        case "annotation_added":
            let aObj = obj["annotation"] as? [String: Any]
            let sym = (aObj?["symbol"] as? String) ?? selectedSymbol
            let time = aObj?["time"] as? String
            let title = (aObj?["title"] as? String) ?? String(localized: "K 线批注")
            recentAgentLog.insert(String(localized: "批注 \(sym)：\(title)"), at: 0)
            let label = String(localized: "\(sym)：\(title)")
            recordAgentAction(AgentActionEvent(label: label, iconName: "text.bubble", target: .chart(symbol: sym, date: time)))
            workspaceTask { _ in await self.loadChart() }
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

    var agentWorkingLabel: String {
        if let agentTool { return String(localized: "Agent 正在工作：\(agentTool)") }
        return String(localized: "Agent 正在工作")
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
            let generation = workspaceGeneration
            agentIdle = Task { @MainActor [weak self] in
                try? await Task.sleep(for: .seconds(4))
                guard let self, self.isCurrentGeneration(generation), self.agentCalls == 0 else { return }
                self.agentWorking = false
                self.agentTool = nil
            }
        }
    }

    func recordAgentFocusMessage(_ message: String, at now: ContinuousClock.Instant = .now) {
        recentAgentLog.insert(Self.agentFocusLogPrefix + message, at: 0)
        guard !showAgentCard else { return }
        agentToast = AgentToast(message: message, isHovered: agentToast?.isPaused == true, at: now)
    }

    func setAgentToastHovered(_ hovered: Bool, at now: ContinuousClock.Instant = .now) {
        guard var toast = agentToast else { return }
        toast.setHovered(hovered, at: now)
        agentToast = toast.hasExpired(at: now) ? nil : toast
    }

    func expireAgentToast(_ toast: AgentToast, at now: ContinuousClock.Instant = .now) {
        guard agentToast == toast, toast.hasExpired(at: now) else { return }
        agentToast = nil
    }

    private func applyFocusCommand(_ cmd: UiFocusCommand) {
        if let tabStr = cmd.tab, let tab = SidebarTab(agentName: tabStr) {
            selectedTab = tab
        }
        if let rid = cmd.runId {
            selectedRunId = rid
            chartSourceId = nil
        } else if let src = cmd.sourceId {
            selectChartSource(src)
        }
        if let fid = cmd.factorId { chartFactorId = fid }
        if let sym = cmd.instrumentId { selectedSymbol = sym }

        if let tid = cmd.highlightTradeId { selectedTradeId = tid }
        if let ids = cmd.compareFactorIds, ids.count >= 2 {
            if cmd.tab == nil { selectedTab = .factors }
            if selectedTab == .factors { factorPageSection = .mine }
            workspaceTask { _ in await self.correlateFactors(ids) }
        }
        if let ids = cmd.compareRunIds, ids.count >= 2 {
            if cmd.tab == nil { selectedTab = .strategies }
            workspaceTask { _ in await self.compareRuns(ids) }
        }
        if let msg = cmd.message {
            recordAgentFocusMessage(msg)
        }
        // Zoom after the new data is in, so the chart's fit-to-data does not undo it.
        workspaceTask { generation in
            await self.loadChart()
            if self.isCurrentGeneration(generation), let range = cmd.visibleRange, range.count == 2 {
                self.chartFocusRange = range
            }
        }
    }
}

struct AgentToast: Hashable {
    static let lifetime: Duration = .seconds(6)

    let id = UUID()
    let message: String
    private(set) var remaining = Self.lifetime
    private(set) var deadline: ContinuousClock.Instant?

    init(message: String, isHovered: Bool, at now: ContinuousClock.Instant) {
        self.message = message
        deadline = isHovered ? nil : now.advanced(by: remaining)
    }

    var isPaused: Bool { deadline == nil }

    func isVisible(introCompleted: Bool, cardOpen: Bool) -> Bool {
        introCompleted && !cardOpen
    }

    func hasExpired(at now: ContinuousClock.Instant) -> Bool {
        deadline.map { now >= $0 } ?? (remaining == .zero)
    }

    mutating func setHovered(_ hovered: Bool, at now: ContinuousClock.Instant) {
        if hovered, let deadline {
            remaining = max(.zero, now.duration(to: deadline))
            self.deadline = nil
        } else if !hovered, deadline == nil {
            deadline = now.advanced(by: remaining)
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

    var label: String { label(in: .main) }

    func label(in bundle: Bundle) -> String {
        switch self {
        case .all: return String(localized: "全部", bundle: bundle)
        case .fiveYears: return String(localized: "近 5 年", bundle: bundle)
        case .threeYears: return String(localized: "近 3 年", bundle: bundle)
        case .oneYear: return String(localized: "近 1 年", bundle: bundle)
        }
    }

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
