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
        .windowToolbarStyle(.unified(showsTitle: false))

        Settings {
            SettingsView()
                .preferredColorScheme(currentAppearance.preferredColorScheme)
        }
    }
}

@MainActor
final class AppState: ObservableObject {
    let client: EngineClient

    @Published var isConnected = false
    @Published var isAgentLive = false
    @Published var allowAgentControl = true
    @Published var statusBanner: String?

    @Published var workspace: WorkspaceInfo?
    @Published var selectedDatasetId: String = ""
    @Published var selectedTab: SidebarTab = .overview

    @Published var factors: [FactorSpec] = []
    @Published var selectedFactorId: String?
    @Published var factorEval: FactorEvaluation?

    @Published var runs: [BacktestRunSummary] = []
    @Published var selectedRunId: String?
    @Published var equityCurves: [String: [EquityPoint]] = [:]

    @Published var selectedSymbol: String = "SPY"
    @Published var chartFactorId: String?
    @Published var chartBundle: ChartBundle?
    @Published var chartFocusRange: [String]?
    @Published var selectedTradeId: String?
    @Published var visibleRange: [String]?

    @Published var recentAgentLog: [String] = []

    init() {
        let url = ProcessInfo.processInfo.environment["QB_ENGINE_URL"] ?? "http://127.0.0.1:17321"
        self.client = EngineClient(baseURLString: url)
    }

    var currentDataset: DatasetInfo? {
        workspace?.datasets.first(where: { $0.id == selectedDatasetId }) ?? workspace?.datasets.first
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
                }
            }
        )
    }

    func refreshAll() async {
        do {
            let ws = try await client.fetchWorkspace()
            self.workspace = ws
            self.isConnected = true
            if selectedDatasetId.isEmpty, let first = ws.datasets.first {
                selectedDatasetId = first.id
                if let bench = first.symbols.first(where: { $0 == ws.defaultBenchmark }) ?? first.symbols.first {
                    selectedSymbol = bench
                }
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
            if let fid = selectedFactorId, !selectedDatasetId.isEmpty {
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

    func evaluateSelectedFactor(factorId: String) async {
        guard !selectedDatasetId.isEmpty else { return }
        selectedFactorId = factorId
        if let ev = try? await client.evaluateFactor(id: factorId, datasetId: selectedDatasetId) {
            self.factorEval = ev
        }
        await syncUiContext()
    }

    func loadChart() async {
        guard !selectedDatasetId.isEmpty, !selectedSymbol.isEmpty else { return }
        if let bundle = try? await client.fetchChartBundle(
            datasetId: selectedDatasetId,
            symbol: selectedSymbol,
            runId: selectedRunId,
            factorId: chartFactorId
        ) {
            self.chartBundle = bundle
        }
        await syncUiContext()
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
            activeDatasetId: selectedDatasetId.isEmpty ? nil : selectedDatasetId,
            activeRunId: selectedRunId,
            activeFactorId: selectedFactorId,
            symbol: selectedSymbol,
            visibleRange: visibleRange,
            brushedRange: nil,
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

    private func applyFocusCommand(_ cmd: UiFocusCommand) {
        if let tabStr = cmd.tab, let tab = SidebarTab(rawValue: tabStr) {
            selectedTab = tab
        }
        if let ds = cmd.datasetId { selectedDatasetId = ds }
        if let rid = cmd.runId { selectedRunId = rid }
        if let fid = cmd.factorId { chartFactorId = fid }
        if let sym = cmd.symbol { selectedSymbol = sym.uppercased() }
        if let range = cmd.visibleRange, range.count == 2 { chartFocusRange = range }
        if let tid = cmd.highlightTradeId { selectedTradeId = tid }
        if let msg = cmd.message {
            statusBanner = "Agent: \(msg)"
            recentAgentLog.insert("Focus: \(msg)", at: 0)
        }
        Task { await loadChart() }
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
