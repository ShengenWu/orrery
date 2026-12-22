import SwiftUI

/// Rail item ids: the four pages, settings, and the bottom-left Agent ring.
enum RailItem: Hashable {
    case tab(SidebarTab)
    case settings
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
    enum Part { case content, chart, viewport, detailContent, detailViewport, detailBody, strategyRecipe }

    static let defaultValue: [Part: Anchor<CGRect>] = [:]
    static func reduce(value: inout [Part: Anchor<CGRect>], nextValue: () -> [Part: Anchor<CGRect>]) {
        value.merge(nextValue()) { $1 }
    }
}

struct ContentView: View {
    @EnvironmentObject var appState: AppState
    @Environment(\.openSettings) private var openSettings
    @AppStorage("settingsTab") private var settingsTab: String = SettingsTab.general.rawValue
    @State private var showInspector: Bool
    @State private var chartVisited = false
    private let chartReplay: ChartReplayView

    static let minimumWindowWidth: CGFloat = 1180
    /// Rail is 64 wide, inset 12: content starts after it and never changes width.
    static let railWidth: CGFloat = 64
    static let railInset: CGFloat = 12
    static let railButtonInset: CGFloat = 8
    static let contentLeading: CGFloat = railWidth + railInset * 2

    init(showInspector: Bool = false, chartReplay: ChartReplayView = ChartReplayView()) {
        _showInspector = State(initialValue: showInspector)
        self.chartReplay = chartReplay
    }

    var body: some View {
        ZStack(alignment: .topLeading) {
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
            .padding(.leading, Self.contentLeading)

            FloatingRailOverlay(openSettingsAt: openSettings(at:))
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
        .navigationTitle(appState.introFinished ? "Orrery · \(appState.selectedTab.title)" : "Orrery")
        .inspector(isPresented: Binding(
            get: { showInspector && appState.selectedTab == .chart },
            set: { showInspector = $0 }
        )) {
            InspectorPanel()
                .id(appState.workspaceGeneration)
                .inspectorColumnWidth(min: 260, ideal: 300, max: 360)
        }
        .toolbar {
            ToolbarItem(placement: .principal) {
                Button {
                    appState.showSymbolSearch = true
                } label: {
                    Label("搜索标的", systemImage: "magnifyingglass")
                        .labelStyle(.titleAndIcon)
                        .frame(minWidth: 180, alignment: .leading)
                        .foregroundStyle(.secondary)
                }
                .keyboardShortcut("k", modifiers: .command)
                .help("搜索标的并打开 K 线（⌘K）")
                .opacity(appState.introFinished ? 1 : 0)
            }
            .sharedBackgroundVisibility(appState.introFinished ? .automatic : .hidden)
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
                    Button { appState.showRegisterUniverse = true } label: { Text("新建标的池") }
                    Button { appState.showRegisterSource = true } label: { Label("注册数据源", systemImage: "plus") }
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
                if appState.selectedTab == .chart {
                    Button {
                        withAnimation(.snappy) { showInspector.toggle() }
                    } label: {
                        Label("Agent 批注", systemImage: "sidebar.right")
                    }
                    .help(showInspector ? String(localized: "隐藏 Agent 批注") : String(localized: "显示 Agent 批注与动态"))
                }
              }
            }
        }
        .onAppear {
            if appState.selectedTab == .chart { chartVisited = true }
        }
        .onChange(of: appState.workspaceGeneration) { _, _ in
            chartVisited = appState.selectedTab == .chart
            showInspector = false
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

    /// Mount only the active SwiftUI workspace so offscreen charts and tables consume zero CPU,
    /// while keeping `ChartReplayView` (`WKWebView`) warm once visited so returning to K-line never reloads HTML.
    private var page: some View {
        ProposalFillLayout {
            ZStack(alignment: .topLeading) {
                switch appState.selectedTab {
                case .factors:
                    FactorsView()
                case .strategies:
                    StrategiesView()
                case .data:
                    DataView()
                case .chart:
                    Color.clear.allowsHitTesting(false)
                }
            }
            .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.content] = $1 }
        }
        .background(alignment: .topLeading) {
            if chartVisited || appState.selectedTab == .chart {
                chartReplay.shown(appState.selectedTab == .chart)
                    .anchorPreference(key: PageBoundsKey.self, value: .bounds) { [.chart: $0] }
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

/// Floating rail, Agent ring and card, and the launch wordmark.
private struct FloatingRailOverlay: View {
    @EnvironmentObject var appState: AppState
    let openSettingsAt: (SettingsTab?) -> Void
    @State private var hovered: RailItem?
    @State private var introCompleted = false
    @State private var landingPulseToken: Int?

    var body: some View {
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
                rail
                    .padding(.leading, ContentView.railInset)
                Spacer(minLength: 16)
                agentOrb
                    .padding(.leading, AgentRingButton.hitTargetLeading)
                    .opacity(introCompleted ? 1 : 0)
            }
            .padding(.top, ContentView.railInset)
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

                    if let item = hovered, !appState.showAgentCard, introCompleted,
                       item != .agent || !showToast, let anchor = anchors[item] {
                        let rect = proxy[anchor]
                        let centerY = item == .agent ? agentCenter?.y ?? rect.midY : rect.midY
                        RailTooltip(title: title(of: item), shortcut: shortcut(of: item))
                            .fixedSize()
                            .alignmentGuide(.top) { d in d.height / 2 - centerY }
                            .alignmentGuide(.leading) { _ in -(rect.maxX + ContentView.railInset + 6) }
                            .transition(.opacity)
                    }

                    if !introCompleted {
                        LaunchWordmarkIntro(
                            targetCenter: agentCenter,
                            isLit: appState.hasConfiguredAgentMCP || appState.agentWorking,
                            isReady: appState.initialLoadDone,
                            onFinished: { landed in
                                introCompleted = true
                                if landed {
                                    let token = appState.gazePulseToken + 1
                                    landingPulseToken = token
                                    appState.gazePulseToken = token
                                }
                                withAnimation(.easeOut(duration: 0.4)) { appState.introFinished = true }
                            }
                        )
                    }
                }
                .allowsHitTesting(false)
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
            hovered = nil
            appState.showAgentCard = false
        }
        .onChange(of: appState.workspaceGeneration) { _, _ in
            hovered = nil
            appState.showAgentCard = false
        }
    }

    private var rail: some View {
        GlassEffectContainer(spacing: 8) {
            VStack(spacing: 12) {
                ForEach(SidebarTab.allCases) { tab in
                    RailButton(
                        systemImage: tab.systemImage,
                        customGlyph: RailButton.Glyph(tab: tab),
                        isSelected: appState.selectedTab == tab,
                        isHovered: hovered == .tab(tab)
                    ) {
                        appState.selectedTab = tab
                    }
                    .keyboardShortcut(tab.shortcut, modifiers: .command)
                    .accessibilityLabel(tab.title)
                    .onHover { inside in hover(.tab(tab), inside) }
                    .anchorPreference(key: RailAnchorKey.self, value: .bounds) { [.tab(tab): $0] }
                }

                Capsule()
                    .fill(Color(nsColor: .separatorColor))
                    .frame(width: 26, height: 1)
                    .padding(.vertical, 2)

                RailButton(systemImage: "gearshape", isSelected: false, isHovered: hovered == .settings) {
                    openSettingsAt(appState.isConnected ? nil : .engine)
                }
                .overlay(alignment: .topTrailing) {
                    if !appState.isConnected {
                        Circle().fill(QB.statusError).frame(width: 8, height: 8).offset(x: -8, y: 8)
                    }
                }
                .accessibilityLabel("设置")
                .onHover { inside in hover(.settings, inside) }
                .anchorPreference(key: RailAnchorKey.self, value: .bounds) { [.settings: $0] }
            }
            .padding(.vertical, 12)
            .padding(.horizontal, ContentView.railButtonInset)
            .glassEffect(.regular.interactive(), in: .capsule)
            .overlay {
                Capsule()
                    .strokeBorder(
                        LinearGradient(colors: [.white.opacity(0.34), .white.opacity(0.08), .white.opacity(0.16)],
                                       startPoint: .top, endPoint: .bottom),
                        lineWidth: 1
                    )
                    .allowsHitTesting(false)
            }
            .shadow(color: .black.opacity(0.35), radius: 18, y: 10)
        }
        .frame(width: ContentView.railWidth)
    }

    private var agentOrb: some View {
        AgentRingButton(isHovered: hovered == .agent, landingPulseToken: landingPulseToken, showCard: $appState.showAgentCard)
            .accessibilityLabel(title(of: .agent))
            .onHover { inside in hover(.agent, inside) }
    }

    private func hover(_ item: RailItem, _ inside: Bool) {
        withAnimation(.easeOut(duration: 0.12)) {
            if inside { hovered = item } else if hovered == item { hovered = nil }
        }
    }

    private func title(of item: RailItem) -> String {
        switch item {
        case .tab(let t): return t.title
        case .settings: return appState.isConnected ? String(localized: "设置") : String(localized: "设置 · 引擎未连接")
        case .agent:
            if appState.agentWorking {
                return String(localized: "Agent 正在工作\(appState.agentTool.map { " · \($0)" } ?? "")")
            }
            let count = appState.agentMCPStatuses.filter(\.isMCPConfigured).count
            return count > 0 ? String(localized: "Agent 已就绪 · 已添加 \(count) 个客户端") : String(localized: "接入 Coding Agent")
        }
    }

    private func shortcut(of item: RailItem) -> String? {
        switch item {
        case .tab(let t): return "⌘\(t.shortcut.character)"
        case .settings: return "⌘,"
        case .agent: return nil
        }
    }
}

private struct RailButton: View {
    enum Glyph {
        case system
        case candlestick
        case database

        init(tab: SidebarTab) {
            switch tab {
            case .chart: self = .candlestick
            case .data: self = .database
            default: self = .system
            }
        }
    }

    let systemImage: String
    var customGlyph: Glyph = .system
    let isSelected: Bool
    let isHovered: Bool
    let action: () -> Void

    /// Soft tint of the accent: a calm solid disc, not a saturated system-blue button.
    static let selectedFill = Color.accentColor.mix(with: .white, by: 0.55)

    var body: some View {
        Button(action: action) {
            Group {
                switch customGlyph {
                case .candlestick:
                    CandlestickGlyph(size: 19)
                case .database:
                    DatabaseGlyph(size: 19)
                case .system:
                    Image(systemName: systemImage)
                        .font(.system(size: 18, weight: .medium))
                }
            }
            .frame(width: 48, height: 48)
            .foregroundStyle(isSelected ? Color.black.opacity(0.82) : Color.primary.opacity(isHovered ? 1 : 0.7))
            .background {
                Circle()
                    .fill(isSelected ? AnyShapeStyle(Self.selectedFill) : AnyShapeStyle(.white.opacity(0.08)))
                    .opacity(isSelected || isHovered ? 1 : 0)
            }
            .contentShape(Circle())
            .animation(.snappy(duration: 0.18), value: isSelected)
        }
        .buttonStyle(.plain)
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
    let shortcut: String?

    var body: some View {
        HStack(spacing: 10) {
            Text(title).font(.body.weight(.medium))
            if let shortcut {
                Text(shortcut)
                    .font(.callout.monospaced())
                    .foregroundStyle(.secondary)
                    .padding(.horizontal, 7)
                    .padding(.vertical, 2)
                    .background(.fill.tertiary, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
            }
        }
        .padding(.leading, 16)
        .padding(.trailing, shortcut == nil ? 16 : 10)
        .padding(.vertical, 8)
        .glassEffect(.regular, in: .capsule)
        .overlay {
            Capsule().strokeBorder(.white.opacity(0.18), lineWidth: 1)
        }
        .shadow(color: .black.opacity(0.3), radius: 12, y: 6)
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

struct InspectorPanel: View {
    @EnvironmentObject var appState: AppState

    var body: some View {
        Form {
            if let bundle = appState.replayBundle, !bundle.annotations.isEmpty {
                Section("Agent 批注 · \(bundle.symbol)") {
                    ForEach(bundle.annotations) { ann in
                        VStack(alignment: .leading, spacing: 3) {
                            HStack {
                                Text(verbatim: ann.title).font(.callout.weight(.medium))
                                Spacer()
                                Text(verbatim: ann.time).font(.caption.monospacedDigit()).foregroundStyle(.secondary)
                            }
                            Text(verbatim: ann.body).font(.callout).foregroundStyle(.secondary)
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
