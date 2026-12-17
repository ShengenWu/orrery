import SwiftUI

struct ContentView: View {
    @EnvironmentObject var appState: AppState
    @State private var columnVisibility: NavigationSplitViewVisibility = .all
    @State private var showInspector = false

    var body: some View {
        NavigationSplitView(columnVisibility: $columnVisibility) {
            List(SidebarTab.allCases, selection: $appState.selectedTab) { tab in
                Label(tab.title, systemImage: tab.systemImage)
                    .tag(tab)
            }
            .listStyle(.sidebar)
            .safeAreaInset(edge: .bottom) {
                AgentStatusFooter()
                    .padding(.horizontal, 14)
                    .padding(.bottom, 12)
            }
            .navigationSplitViewColumnWidth(min: 180, ideal: 200, max: 240)
        } detail: {
            ZStack(alignment: .top) {
                Group {
                    switch appState.selectedTab {
                    case .overview: OverviewView()
                    case .factors: FactorsView()
                    case .strategies: StrategiesView()
                    case .chart: ChartReplayView()
                    case .lineage: LineageView()
                    }
                }
                .frame(maxWidth: .infinity, maxHeight: .infinity)

                if let banner = appState.statusBanner {
                    StatusBanner(text: banner) {
                        withAnimation(.snappy) { appState.statusBanner = nil }
                    }
                    .padding(.top, 10)
                    .transition(.move(edge: .top).combined(with: .opacity))
                }
            }
            .navigationTitle(appState.selectedTab.title)
            .inspector(isPresented: $showInspector) {
                InspectorPanel()
                    .inspectorColumnWidth(min: 260, ideal: 300, max: 360)
            }
        }
        .navigationSplitViewStyle(.balanced)
        .toolbar {
            ToolbarItem(placement: .navigation) {
                datasetMenu
            }
            ToolbarItemGroup(placement: .primaryAction) {
                Button {
                    Task { await appState.refreshAll() }
                } label: {
                    Label("刷新", systemImage: "arrow.clockwise")
                }
                .help("重新从引擎加载数据")

                Button {
                    withAnimation(.snappy) { showInspector.toggle() }
                } label: {
                    Label("检查器", systemImage: "sidebar.right")
                }
                .help(showInspector ? "隐藏检查器" : "显示检查器：策略摘要、Agent 批注与动态")
            }
        }
        .onChange(of: appState.selectedTab) { _, _ in
            Task { await appState.syncUiContext() }
        }
    }

    @ViewBuilder
    private var datasetMenu: some View {
        if let ws = appState.workspace, ws.datasets.count <= 1 {
            // Nothing to switch to: show where the data comes from, not a one-item menu.
            Text("\(ws.name) / \(appState.currentDataset?.name ?? appState.selectedDatasetId)")
                .foregroundStyle(.secondary)
                .padding(.horizontal, 8)
                .help(datasetHelp(appState.currentDataset))
        } else if let ws = appState.workspace {
            Menu {
                ForEach(ws.datasets) { ds in
                    Button {
                        appState.selectedDatasetId = ds.id
                        Task { await appState.refreshAll() }
                    } label: {
                        Text("\(ds.name)（\(ds.symbolCount) 个标的）")
                    }
                }
            } label: {
                Text("\(ws.name) / \(appState.currentDataset?.name ?? appState.selectedDatasetId)")
            }
            .help("切换行情数据集：因子评估、回测和 K 线都基于所选数据集")
        }
    }

    private func datasetHelp(_ ds: DatasetInfo?) -> String {
        guard let ds else { return "行情数据集" }
        let range = ds.dateRange.count == 2 ? "\(ds.dateRange[0]) 至 \(ds.dateRange[1])" : ""
        return "行情数据集：\(ds.symbolCount) 个标的，\(ds.frequency) 频率 \(range)\n因子评估、回测和 K 线都基于这份数据"
    }
}

/// Sidebar footer: connection state in words, plus the one Agent setting people actually change.
struct AgentStatusFooter: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            Divider()
            HStack(spacing: 6) {
                Circle()
                    .fill(statusColor)
                    .frame(width: 7, height: 7)
                Text(statusText)
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            .help(appState.recentAgentLog.first ?? "暂无 Agent 动态")

            Toggle("允许 Agent 操控界面", isOn: $appState.allowAgentControl)
                .toggleStyle(.switch)
                .controlSize(.mini)
                .font(.caption)
                .foregroundStyle(.secondary)
                .help("开启后，Agent 可通过 MCP 切换页面、选择标的并定位 K 线区间")
        }
    }

    private var statusText: String {
        if !appState.isConnected { return "引擎未连接" }
        return appState.isAgentLive ? "Agent 通道已连接" : "Agent 通道未连接"
    }

    private var statusColor: Color {
        if !appState.isConnected { return QB.loss }
        return appState.isAgentLive ? QB.gain : QB.caution
    }
}

struct StatusBanner: View {
    let text: String
    let onClose: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            Text(text)
                .font(.callout)
                .lineLimit(2)
            Button(action: onClose) {
                Image(systemName: "xmark")
                    .font(.caption.weight(.semibold))
            }
            .buttonStyle(.borderless)
            .help("关闭")
        }
        .padding(.horizontal, 14)
        .padding(.vertical, 8)
        .background(.regularMaterial, in: Capsule())
        .shadow(color: .black.opacity(0.15), radius: 8, y: 2)
    }
}

struct InspectorPanel: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        Form {
            if let run = appState.selectedRun {
                Section("当前策略") {
                    LabeledContent("名称", value: run.strategyName)
                    LabeledContent("结论") { VerdictLabel(verdict: run.verdict) }
                    LabeledContent("全区间年化", value: QB.pct(run.metrics.full.cagr))
                    LabeledContent("全区间夏普", value: QB.num(run.metrics.full.sharpe))
                    LabeledContent("最大回撤", value: QB.pct(run.metrics.full.maxDd))
                    LabeledContent("年化波动", value: QB.pct(run.metrics.full.annualVol))
                    LabeledContent("年换手", value: String(format: "%.2f 倍", run.metrics.full.turnoverAnnual))
                    LabeledContent("运行 ID") {
                        Text(run.runId).font(.caption.monospaced()).textSelection(.enabled)
                    }
                }
            }

            if let bundle = appState.chartBundle, !bundle.annotations.isEmpty {
                Section("Agent 批注 · \(bundle.symbol)") {
                    ForEach(bundle.annotations) { ann in
                        VStack(alignment: .leading, spacing: 3) {
                            HStack {
                                Text(ann.title).font(.callout.weight(.medium))
                                Spacer()
                                Text(ann.time).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                            }
                            Text(ann.body).font(.callout).foregroundStyle(.secondary)
                        }
                    }
                }
            }

            Section("Agent 动态") {
                if appState.recentAgentLog.isEmpty {
                    Text("暂无").foregroundStyle(.secondary)
                } else {
                    ForEach(Array(appState.recentAgentLog.prefix(8).enumerated()), id: \.offset) { _, line in
                        Text(line).font(.callout)
                    }
                }
            }
        }
        .formStyle(.grouped)
    }
}
