import SwiftUI

/// Rail item ids: the three pages plus the settings button, so one tooltip mechanism serves all.
enum RailItem: Hashable {
    case tab(SidebarTab)
    case settings
}

struct RailAnchorKey: PreferenceKey {
    static let defaultValue: [RailItem: Anchor<CGRect>] = [:]
    static func reduce(value: inout [RailItem: Anchor<CGRect>], nextValue: () -> [RailItem: Anchor<CGRect>]) {
        value.merge(nextValue()) { $1 }
    }
}

struct ContentView: View {
    @EnvironmentObject var appState: AppState
    @Environment(\.openSettings) private var openSettings
    @AppStorage("settingsTab") private var settingsTab: String = SettingsTab.general.rawValue
    @State private var hovered: RailItem?
    @State private var showInspector = false

    /// Rail is 64 wide, inset 12: content starts after it and never changes width.
    static let railWidth: CGFloat = 64
    static let railInset: CGFloat = 12
    static let contentLeading: CGFloat = railWidth + railInset * 2

    var body: some View {
        ZStack(alignment: .topLeading) {
            page
                .frame(maxWidth: .infinity, maxHeight: .infinity)
                .padding(.leading, Self.contentLeading)

            rail
                .padding(.leading, Self.railInset)
                .padding(.top, Self.railInset)

            if let banner = appState.statusBanner {
                StatusBanner(text: banner) {
                    withAnimation(.snappy) { appState.statusBanner = nil }
                }
                .padding(.top, 10)
                .frame(maxWidth: .infinity)
                .transition(.move(edge: .top).combined(with: .opacity))
            }
        }
        .overlayPreferenceValue(RailAnchorKey.self) { anchors in
            GeometryReader { proxy in
                ZStack(alignment: .topLeading) {
                    Color.clear
                    if let item = hovered, let anchor = anchors[item] {
                        let rect = proxy[anchor]
                        // Vertically centered on the hovered button, starting just right of the rail.
                        RailTooltip(title: title(of: item), shortcut: shortcut(of: item))
                            .fixedSize()
                            .alignmentGuide(.top) { d in d.height / 2 - rect.midY }
                            .alignmentGuide(.leading) { _ in -(rect.maxX + Self.railInset + 6) }
                            .transition(.opacity)
                    }
                }
                .allowsHitTesting(false)
            }
        }
        .overlay {
            if appState.agentWorking {
                AgentGlow().transition(.opacity)
            }
        }
        .animation(.easeInOut(duration: 0.7), value: appState.agentWorking)
        .navigationTitle(appState.selectedTab.title)
        .inspector(isPresented: Binding(
            get: { showInspector && appState.selectedTab == .chart },
            set: { showInspector = $0 }
        )) {
            InspectorPanel()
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
            }
            ToolbarItemGroup(placement: .primaryAction) {
                switch appState.selectedTab {
                case .factors:
                    Button { appState.showNewFactor = true } label: { Label("新建因子", systemImage: "plus") }
                case .strategies:
                    Button { appState.showComposer = true } label: { Label("新建回测", systemImage: "plus") }
                case .chart:
                    EmptyView()
                }
                if !appState.isConnected {
                    Button {
                        openSettings(at: .engine)
                    } label: {
                        Label("引擎未连接", systemImage: "exclamationmark.triangle.fill")
                            .labelStyle(.titleAndIcon)
                            .foregroundStyle(QB.loss)
                    }
                    .help("打开设置查看引擎连接")
                }
                if appState.selectedTab == .chart {
                    Button {
                        withAnimation(.snappy) { showInspector.toggle() }
                    } label: {
                        Label("Agent 批注", systemImage: "sidebar.right")
                    }
                    .help(showInspector ? "隐藏 Agent 批注" : "显示 Agent 批注与动态")
                }
            }
        }
        .onChange(of: appState.selectedTab) { _, _ in
            hovered = nil
            Task { await appState.syncUiContext() }
        }
        .sheet(isPresented: $appState.showSymbolSearch) {
            InstrumentSearchSheet()
        }
    }

    /// All three pages stay alive; switching only changes which one is shown, so nothing reloads
    /// (the K-line web view, the charts) and the switch is instant.
    private var page: some View {
        ZStack {
            FactorsView().shown(appState.selectedTab == .factors)
            StrategiesView().shown(appState.selectedTab == .strategies)
            ChartReplayView().shown(appState.selectedTab == .chart)
        }
    }

    // MARK: Rail

    /// A short glass pill sized to its items, like a Dock: three pages, a hairline, settings.
    private var rail: some View {
        GlassEffectContainer(spacing: 8) {
            VStack(spacing: 12) {
                ForEach(SidebarTab.allCases) { tab in
                    RailButton(
                        systemImage: tab.systemImage,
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
                    .fill(.white.opacity(0.12))
                    .frame(width: 26, height: 1)
                    .padding(.vertical, 2)

                RailButton(systemImage: "gearshape", isSelected: false, isHovered: hovered == .settings) {
                    openSettings(at: appState.isConnected ? nil : .engine)
                }
                .overlay(alignment: .topTrailing) {
                    if !appState.isConnected {
                        Circle().fill(QB.loss).frame(width: 8, height: 8).offset(x: -8, y: 8)
                    }
                }
                .accessibilityLabel("设置")
                .onHover { inside in hover(.settings, inside) }
                .anchorPreference(key: RailAnchorKey.self, value: .bounds) { [.settings: $0] }
            }
            .padding(.vertical, 12)
            .padding(.horizontal, 8)
            .glassEffect(.regular.interactive(), in: .capsule)
            // Thickness: a bright rim on top fading down, like the edge of a glass slab catching light.
            .overlay {
                Capsule()
                    .strokeBorder(
                        LinearGradient(colors: [.white.opacity(0.34), .white.opacity(0.08), .white.opacity(0.16)],
                                       startPoint: .top, endPoint: .bottom),
                        lineWidth: 1
                    )
                    .allowsHitTesting(false)
            }
            // Lift: it floats above the page.
            .shadow(color: .black.opacity(0.35), radius: 18, y: 10)
        }
        .frame(width: Self.railWidth)
    }

    private func hover(_ item: RailItem, _ inside: Bool) {
        withAnimation(.easeOut(duration: 0.12)) {
            if inside { hovered = item } else if hovered == item { hovered = nil }
        }
    }

    private func title(of item: RailItem) -> String {
        switch item {
        case .tab(let t): return t.title
        case .settings: return appState.isConnected ? "设置" : "设置 · 引擎未连接"
        }
    }

    private func shortcut(of item: RailItem) -> String {
        switch item {
        case .tab(let t): return "⌘\(t.shortcut.character)"
        case .settings: return "⌘,"
        }
    }

    private func openSettings(at tab: SettingsTab?) {
        if let tab { settingsTab = tab.rawValue }
        openSettings()
    }
}

private struct RailButton: View {
    let systemImage: String
    let isSelected: Bool
    let isHovered: Bool
    let action: () -> Void

    /// Soft tint of the accent: a calm solid disc, not a saturated system-blue button.
    static let selectedFill = Color.accentColor.mix(with: .white, by: 0.55)

    var body: some View {
        Button(action: action) {
            Image(systemName: systemImage)
                .font(.system(size: 18, weight: .medium))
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
    let shortcut: String

    var body: some View {
        HStack(spacing: 10) {
            Text(title).font(.body.weight(.medium))
            Text(shortcut)
                .font(.callout.monospaced())
                .foregroundStyle(.secondary)
                .padding(.horizontal, 7)
                .padding(.vertical, 2)
                .background(.fill.tertiary, in: RoundedRectangle(cornerRadius: 6, style: .continuous))
        }
        .padding(.leading, 16)
        .padding(.trailing, 10)
        .padding(.vertical, 8)
        .glassEffect(.regular, in: .capsule)
        .overlay {
            Capsule().strokeBorder(.white.opacity(0.18), lineWidth: 1)
        }
        .shadow(color: .black.opacity(0.3), radius: 12, y: 6)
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
