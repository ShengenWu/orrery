import SwiftUI

/// Shell items measured by the launch intro and the windowless layout tests.
enum RailItem: Hashable {
    case tab(SidebarTab)
    case agent
}

struct RailAnchorKey: PreferenceKey {
    static let defaultValue: [RailItem: Anchor<CGRect>] = [:]
    static func reduce(value: inout [RailItem: Anchor<CGRect>], nextValue: () -> [RailItem: Anchor<CGRect>]) {
        value.merge(nextValue()) { $1 }
    }
}

/// Layout bounds read by the windowless overflow tests.
struct PageBoundsKey: PreferenceKey {
    enum Part { case content, chart, chartControls, chartCanvas, viewport, detailBody, strategyHeader, strategyArchive, strategyRecipe }

    static let defaultValue: [Part: Anchor<CGRect>] = [:]
    static func reduce(value: inout [Part: Anchor<CGRect>], nextValue: () -> [Part: Anchor<CGRect>]) {
        value.merge(nextValue()) { $1 }
    }
}

struct ContentView: View {
    @EnvironmentObject var appState: AppState
    @Environment(\.openSettings) private var openSettings
    @AppStorage("settingsTab") private var settingsTab: String = SettingsTab.general.rawValue
    @State private var chartVisited = false
    @State private var columns = NavigationSplitViewVisibility.automatic
    @State private var classicLibrary = ClassicFactorLibrary()
    @State private var dataState = DataPageState()
    private let chartReplay: ChartReplayView

    static let minimumWindowWidth: CGFloat = 1180
    static let sidebarWidth: ClosedRange<CGFloat> = 240...420
    static let sidebarIdealWidth: CGFloat = 280

    init(chartReplay: ChartReplayView = ChartReplayView()) {
        self.chartReplay = chartReplay
    }

    var body: some View {
        ZStack(alignment: .topLeading) {
            NavigationSplitView(columnVisibility: $columns) {
                PageSidebar(classicLibrary: classicLibrary, dataState: dataState, openSettingsAt: openSettings(at:))
                    .navigationSplitViewColumnWidth(min: Self.sidebarWidth.lowerBound, ideal: Self.sidebarIdealWidth,
                                                    max: Self.sidebarWidth.upperBound)
            } detail: {
                detail
            }

            AgentOverlay(showsRing: columns != .detailOnly)
        }
        .disabled(appState.isSwitchingWorkspace)
        .overlay {
            if appState.isSwitchingWorkspace {
                ProgressView("正在切换工作区…")
                    .padding(20)
                    .background(.background, in: RoundedRectangle(cornerRadius: 12))
            }
        }
        .overlay {
            if appState.agentWorking {
                AgentGlow().transition(.opacity)
            }
        }
        .modifier(LiveResize())
        .animation(.easeInOut(duration: 0.7), value: appState.agentWorking)
        .onAppear {
            if appState.selectedTab == .chart { chartVisited = true }
        }
        .onChange(of: appState.workspaceGeneration) { _, _ in
            chartVisited = appState.selectedTab == .chart
            classicLibrary = ClassicFactorLibrary()
            dataState = DataPageState()
        }
        .onChange(of: appState.selectedTab) { _, newTab in
            if newTab == .chart { chartVisited = true }
            let generation = appState.workspaceGeneration
            Task {
                guard appState.isCurrentGeneration(generation) else { return }
                if newTab == .chart, appState.replayBundle == nil {
                    await appState.loadChart()
                } else if newTab == .factors, appState.compareFactorIds.count >= 2,
                          appState.factorCorr == nil, !appState.isCorrelating {
                    await appState.correlateFactors(appState.compareFactorIds)
                }
                if appState.isCurrentGeneration(generation) { await appState.syncUiContext() }
            }
        }
        .sheet(isPresented: $appState.showSymbolSearch) {
            InstrumentSearchSheet().id(appState.workspaceGeneration)
        }
        .sheet(isPresented: $appState.showTrustSheet) {
            if let review = appState.trustReview {
                WorkspaceTrustSheet(review: review)
            }
        }
        .alert("Orrery 正在隔离路径中运行", isPresented: Binding(
            get: { appState.showTranslocationNotice && appState.introFinished && !appState.showTrustSheet },
            set: { appState.showTranslocationNotice = $0 }
        )) {
            Button("打开『应用程序』文件夹") {
                NSWorkspace.shared.open(AgentMCPManager.applicationsFolderURL)
            }
            Button("稍后", role: .cancel) {}
        } message: {
            Text(AgentMCPManager.moveToApplications)
        }
        .alert("取消在途任务并切换工作区？", isPresented: Binding(
            get: { appState.pendingWorkspaceSwitch != nil },
            set: { if !$0 { appState.pendingWorkspaceSwitch = nil } }
        ), presenting: appState.pendingWorkspaceSwitch) { request in
            Button("取消并切换", role: .destructive) { appState.confirmWorkspaceSwitch(request) }
            Button("继续等待", role: .cancel) { appState.pendingWorkspaceSwitch = nil }
        } message: { request in
            Text(request.counts.summaryText()).monospacedDigit()
        }
    }

    private var detail: some View {
        Group {
            if !appState.isWorkspaceHandoff { page.id(appState.workspaceGeneration) }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .safeAreaInset(edge: StatusBanner.insetEdge, spacing: 0) {
            if let banner = appState.statusBanner {
                let conflict = appState.engineConflict
                StatusBanner(
                    text: banner,
                    actionTitle: conflict != nil ? String(localized: "停止该引擎") : (appState.engineStartError == nil ? nil : String(localized: "打开日志")),
                    onAction: {
                        if let conflict {
                            Task { await appState.stopConflictingEngine(conflict) }
                        } else {
                            appState.openEngineLog()
                        }
                    }
                ) {
                    withAnimation(.snappy) { appState.statusBanner = nil }
                }
                .frame(maxWidth: StatusBanner.maximumWidth)
                .padding(.horizontal, 12)
                .padding(.top, 10)
                .padding(.bottom, 8)
                .frame(maxWidth: .infinity)
            }
        }
        .navigationTitle(appState.selectedTab.title)
        // The sidebar already shows which page is open.
        .toolbar(removing: .title)
        .toolbar {
            if appState.introFinished, appState.selectedTab == .factors {
                ToolbarItem(placement: .navigation) {
                    Picker("因子范围", selection: $appState.factorPageSection) {
                        Text("我的").tag(FactorPageSection.mine)
                        Text("经典库").tag(FactorPageSection.classic)
                    }
                    .pickerStyle(.segmented)
                }
            }
            // Without a title nothing pushes the actions to the trailing edge.
            ToolbarSpacer(.flexible)
            if appState.introFinished {
                ToolbarItem(placement: .primaryAction) {
                    Button {
                        appState.showSymbolSearch = true
                    } label: {
                        Label("搜索标的", systemImage: "magnifyingglass")
                            .labelStyle(.titleAndIcon)
                    }
                    .keyboardShortcut("k", modifiers: .command)
                    .help("搜索标的并打开 K 线（⌘K）")
                }
                ToolbarSpacer(.fixed, placement: .primaryAction)
            }
            ToolbarItemGroup(placement: .primaryAction) {
              if appState.introFinished {
                switch appState.selectedTab {
                case .factors:
                    Button { appState.showNewFactor = true } label: { Label("新建因子", systemImage: "plus") }
                case .strategies:
                    Button { appState.showComposer = true } label: { Label("新建回测", systemImage: "plus") }
                case .chart:
                    EmptyView()
                case .data:
                    Button { appState.dataCreateTab = .source } label: { Label("新建", systemImage: "plus") }
                        .labelStyle(.iconOnly)
                        .help("注册数据源或新建标的池")
                }
                if appState.initialLoadDone && !appState.isConnected {
                    Button {
                        openSettings(at: .engine)
                    } label: {
                        Label(appState.engineStartError == nil ? String(localized: "引擎未连接") : String(localized: "引擎启动失败"),
                              systemImage: "exclamationmark.triangle.fill")
                            .labelStyle(.titleAndIcon)
                            .foregroundStyle(QB.statusError)
                    }
                    .help("打开设置查看引擎连接")
                }
              }
            }
        }
    }

    /// Mount only the active SwiftUI workspace so offscreen charts and tables consume zero CPU,
    /// while keeping `ChartReplayView` (`WKWebView`) warm once visited so returning to K-line never reloads HTML.
    private var page: some View {
        ProposalFillLayout {
            ZStack(alignment: .topLeading) {
                switch appState.selectedTab {
                case .factors:
                    FactorsView(classicLibrary: classicLibrary)
                case .strategies:
                    StrategiesView()
                case .data:
                    DataView(state: dataState)
                case .chart:
                    Color.clear.allowsHitTesting(false)
                }
            }
            .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.content] = $1 }
        }
        .background(alignment: .topLeading) {
            if chartVisited || appState.selectedTab == .chart {
                chartReplay
                    .softToolbarEdge()
                    .shown(appState.selectedTab == .chart)
                    .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.chart] = $1 }
            }
        }
        .clipShape(HorizontalClip())
        .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.viewport] = $1 }
    }

    private func openSettings(at tab: SettingsTab?) {
        if let tab { settingsTab = tab.rawValue }
        openSettings()
    }
}

/// Agent ring and card over the sidebar's bottom-left corner, and the launch wordmark.
struct AgentOverlay: View {
    @EnvironmentObject var appState: AppState
    /// The ring belongs to the sidebar and leaves with it.
    var showsRing = true
    @State private var ringHovered = false
    @AppStorage("launchIntroPlayed") private var launchIntroPlayed = false
    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @Environment(\.launchIntroTiming) private var launchIntroTiming
    @State private var introMode: LaunchWordmarkIntro.Mode?
    @State private var introCompleted = false
    @State private var landingPulseToken: Int?

    static func shouldPulse(completed: Bool, reduceMotion: Bool) -> Bool {
        completed && !reduceMotion
    }

    var body: some View {
        let introCompleted = self.introCompleted
        let toast = appState.agentToast
        let showToast = toast?.isVisible(introCompleted: introCompleted, cardOpen: appState.showAgentCard) == true

        ZStack(alignment: .topLeading) {
            Color.clear
                .allowsHitTesting(false)

            if let toast, showToast {
                Color.clear
                    .allowsHitTesting(false)
                    .overlay(alignment: .bottomLeading) {
                        AgentToastBubble(message: toast.message)
                            .onHover { appState.setAgentToastHovered($0) }
                            .padding(.leading, AgentToastBubble.leading)
                            .alignmentGuide(.bottom) { $0.height / 2 + AgentToastBubble.centerFromBottom }
                    }
            }

            VStack(alignment: .leading, spacing: 0) {
                Spacer(minLength: 0)
                agentOrb
                    .padding(.leading, AgentRingButton.hitTargetLeading)
                    .opacity(introCompleted && showsRing ? 1 : 0)
                    .allowsHitTesting(showsRing)
                    .accessibilityHidden(!showsRing)
            }
            .padding(.bottom, AgentRingButton.hitTargetBottom)

            if appState.showAgentCard {
                Color.black.opacity(0.001)
                    .ignoresSafeArea()
                    .onTapGesture {
                        withAnimation(.snappy(duration: 0.16)) {
                            appState.showAgentCard = false
                        }
                    }

                VStack {
                    Spacer()
                    HStack {
                        AgentFloatingCard(isPresented: $appState.showAgentCard)
                            .padding(.leading, AgentRingButton.cardLeading)
                            .padding(.bottom, 14)
                        Spacer()
                    }
                }
                .transition(.opacity.combined(with: .scale(scale: 0.96, anchor: .bottomLeading)))
            }
        }
        .overlayPreferenceValue(RailAnchorKey.self) { anchors in
            GeometryReader { proxy in
                let agentCenter: CGPoint? = anchors[.agent].map { a in
                    AgentRingButton.visibleCenter(in: proxy[a])
                }

                ZStack(alignment: .topLeading) {
                    Color.clear

                    if ringHovered, !appState.showAgentCard, introCompleted, !showToast, let agentCenter {
                        RailTooltip(title: ringTitle)
                            .fixedSize()
                            .alignmentGuide(.top) { d in d.height / 2 - agentCenter.y }
                            .alignmentGuide(.leading) { _ in -(AgentRingButton.hitTargetTrailing + 6) }
                            .transition(.opacity)
                    }

                    if !introCompleted, let introMode {
                        LaunchWordmarkIntro(
                            mode: introMode,
                            targetCenter: agentCenter,
                            isLit: appState.hasConfiguredAgentMCP || appState.agentWorking,
                            isReady: appState.initialLoadDone,
                            timing: launchIntroTiming,
                            onFinished: { completed in
                                if completed { launchIntroPlayed = true }
                                self.introCompleted = true
                                if Self.shouldPulse(completed: completed, reduceMotion: reduceMotion) {
                                    let token = appState.gazePulseToken + 1
                                    landingPulseToken = token
                                    appState.gazePulseToken = token
                                }
                                withAnimation(.easeOut(duration: 0.4)) { appState.introFinished = true }
                            }
                        )
                        .transition(.opacity)
                    }
                }
                .allowsHitTesting(false)
            }
        }
        .onAppear {
            if introMode == nil {
                introMode = launchIntroPlayed ? .quick : .guided
            }
        }
        .task(id: toast) {
            guard let toast, let deadline = toast.deadline else { return }
            do {
                try await ContinuousClock().sleep(until: deadline)
                appState.expireAgentToast(toast)
            } catch { return }
        }
        .onChange(of: appState.selectedTab) { _, _ in
            ringHovered = false
            appState.showAgentCard = false
        }
        .onChange(of: appState.workspaceGeneration) { _, _ in
            ringHovered = false
            appState.showAgentCard = false
        }
    }

    private var agentOrb: some View {
        AgentRingButton(isHovered: ringHovered, landingPulseToken: landingPulseToken, showCard: $appState.showAgentCard)
            .accessibilityLabel(ringTitle)
            .onHover { inside in withAnimation(.easeOut(duration: 0.12)) { ringHovered = inside } }
    }

    private var ringTitle: String {
        if appState.agentWorking {
            return appState.agentWorkingLabel
        }
        let count = appState.agentMCPStatuses.filter(\.isMCPConfigured).count
        return count > 0 ? String(localized: "Agent 已就绪：已添加 \(count) 个客户端") : String(localized: "接入 Coding Agent")
    }
}

private extension View {
    /// Keep the view mounted but out of sight, out of hit testing and out of accessibility.
    func shown(_ visible: Bool) -> some View {
        self.opacity(visible ? 1 : 0)
            .allowsHitTesting(visible)
            .accessibilityHidden(!visible)
            .zIndex(visible ? 1 : 0)
    }
}

private struct RailTooltip: View {
    let title: String

    var body: some View {
        Text(title)
            .font(.body.weight(.medium))
            .padding(.horizontal, 16)
            .padding(.vertical, 8)
            .glassEffect(.regular, in: .capsule)
    }
}

struct AgentToastBubble: View {
    static let leading = AgentRingButton.hitTargetTrailing + 8
    static let centerFromBottom = AgentRingButton.centerFromWindowBottom
    static let maximumWidth: CGFloat = 360
    static let maximumLines = 2

    let message: String

    var body: some View {
        Text("Agent: \(message)")
            .font(.callout)
            .lineLimit(Self.maximumLines)
            .fixedSize(horizontal: false, vertical: true)
            .padding(.horizontal, 14)
            .padding(.vertical, 8)
            .glassEffect(.regular, in: .capsule)
            .contentShape(Capsule())
            .frame(maxWidth: Self.maximumWidth, alignment: .leading)
    }
}

struct StatusBanner: View {
    static let maximumWidth: CGFloat = 720
    static let insetEdge: VerticalEdge = .top

    let text: String
    var actionTitle: String? = nil
    var onAction: (() -> Void)? = nil
    let onClose: () -> Void

    var body: some View {
        HStack(spacing: 10) {
            Text(text)
                .font(.callout)
                .lineLimit(2)
            if let actionTitle, let onAction {
                Button(actionTitle, action: onAction)
                    .buttonStyle(.borderless)
            }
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

#if DEBUG
struct LayoutProbe {
    let anchor: Anchor<CGRect>
    var titles: [String] = []
    var selected: String? = nil
    var value: Binding<Double>? = nil
    var range: ClosedRange<Double>? = nil
    var step: Double? = nil
}

struct LayoutProbeKey: PreferenceKey {
    static var defaultValue: [String: LayoutProbe] { [:] }
    static func reduce(value: inout [String: LayoutProbe], nextValue: () -> [String: LayoutProbe]) {
        value.merge(nextValue(), uniquingKeysWith: { _, new in new })
    }
}

extension View {
    func layoutProbe(_ id: String, titles: [String] = [], selected: String? = nil,
                     value: Binding<Double>? = nil, range: ClosedRange<Double>? = nil,
                     step: Double? = nil) -> some View {
        anchorPreference(key: LayoutProbeKey.self, value: .bounds) {
            [id: LayoutProbe(anchor: $0, titles: titles, selected: selected, value: value, range: range, step: step)]
        }
    }
}
#endif
