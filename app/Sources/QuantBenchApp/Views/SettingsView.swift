import AppKit
import SwiftUI

enum SettingsTab: String, CaseIterable, Identifiable {
    case general, engine, research
    var id: String { rawValue }
}

struct SettingsBoundsKey: PreferenceKey {
    enum Part { case content, workspacePath, revealWorkspace, openWorkspace, revokeTrust }

    static let defaultValue: [Part: Anchor<CGRect>] = [:]
    static func reduce(value: inout [Part: Anchor<CGRect>], nextValue: () -> [Part: Anchor<CGRect>]) {
        value.merge(nextValue()) { $1 }
    }
}

/// Appearance, workspace, Agent, and cache settings.
struct SettingsView: View {
    @EnvironmentObject private var appState: AppState
    @AppStorage("settingsTab") private var tab: String = SettingsTab.general.rawValue

    var body: some View {
        TabView(selection: $tab) {
            GeneralSettings(language: appState.languageSettings, engineManager: appState.engineManager)
                .tabItem { Label("通用", systemImage: "gearshape") }
                .tag(SettingsTab.general.rawValue)
            EngineSettings()
                .tabItem { Label("工作区", systemImage: "folder") }
                .tag(SettingsTab.engine.rawValue)
            ResearchSettings()
                .tabItem { Label("研究", systemImage: "checkmark.seal") }
                .tag(SettingsTab.research.rawValue)
        }
        // One size for every tab: switching tabs must not make the window jump.
        .frame(width: 640, height: 460)
    }
}

private struct GeneralSettings: View {
    @ObservedObject var language: AppLanguageSettings
    let engineManager: EngineProcessManager
    @State private var isRestarting = false
    @AppStorage("appearanceMode") private var appearanceRaw: String = AppearanceMode.dark.rawValue
    @AppStorage("priceColorMode") private var priceColorRaw: String = PriceColorMode.greenUp.rawValue

    var body: some View {
        Form {
            Picker("外观", selection: $appearanceRaw) {
                ForEach(AppearanceMode.allCases) { mode in
                    Text(mode.label).tag(mode.rawValue)
                }
            }
            .pickerStyle(.segmented)

            Picker("涨跌配色", selection: $priceColorRaw) {
                ForEach(PriceColorMode.allCases) { mode in
                    Text(mode.label).tag(mode.rawValue)
                }
            }
            .pickerStyle(.segmented)

            Picker("语言", selection: Binding(get: { language.selection }, set: language.select)) {
                ForEach(AppLanguage.allCases) { choice in
                    Text(verbatim: choice.label).tag(choice)
                }
            }
            if language.needsRestart {
                LabeledContent("重启后生效") {
                    Button("立即重启 Orrery", action: restart)
                        .disabled(isRestarting)
                }
            }

            Section("致谢") {
                LabeledContent("K 线图") {
                    Link("TradingView Lightweight Charts™", destination: URL(string: "https://www.tradingview.com/lightweight-charts/")!)
                }
                ForEach(BundledLicense.available(), id: \.name) { license in
                    LabeledContent {
                        Button("查看") {
                            let workspace = NSWorkspace.shared
                            guard let editor = workspace.urlForApplication(withBundleIdentifier: "com.apple.TextEdit") else { return }
                            workspace.open([license.url], withApplicationAt: editor, configuration: NSWorkspace.OpenConfiguration())
                        }
                        .accessibilityLabel("查看 \(String(localized: license.title))")
                    } label: {
                        Text(license.title)
                    }
                }
            }
            Button("重播开场动画") {
                NotificationCenter.default.post(name: FloatingRailOverlay.replayIntroNotification, object: nil)
            }.buttonStyle(.link)
        }
        .formStyle(.grouped)
    }

    private func restart() {
        isRestarting = true
        do {
            try AppRestart.request(
                appPID: getpid(), managedEnginePID: engineManager.managedEnginePID,
                bundlePath: Bundle.main.bundlePath,
                launch: { try $0.run() }, terminate: { NSApp.terminate(nil) }
            )
        } catch {
            isRestarting = false
            NSApp.presentError(error)
        }
    }
}

enum AppRestart {
    static func request(appPID: pid_t, managedEnginePID: pid_t?, bundlePath: String,
                        launch: (Process) throws -> Void, terminate: () -> Void) throws {
        // Let the old app and its own engine release the workspace before reopening.
        let script = #"""
        i=0
        while { /bin/kill -0 "$1" || { [ -n "$2" ] && /bin/kill -0 "$2"; }; } 2>/dev/null && [ $i -lt 150 ]; do
            /bin/sleep 0.2
            i=$((i+1))
        done
        exec /usr/bin/open -n "$3"
        """#
        let helper = Process()
        helper.executableURL = URL(fileURLWithPath: "/bin/sh")
        helper.arguments = ["-c", script, "sh", String(appPID), managedEnginePID.map(String.init) ?? "", bundlePath]
        helper.standardInput = FileHandle.nullDevice
        helper.standardOutput = FileHandle.nullDevice
        helper.standardError = FileHandle.nullDevice
        try launch(helper)
        terminate()
    }
}

struct BundledLicense {
    let name: String
    let title: LocalizedStringResource
    let url: URL

    static func available(in bundle: Bundle = .main) -> [BundledLicense] {
        let titles = [
            ("LICENSE", LocalizedStringResource("开源许可（Apache 2.0）")),
            ("NOTICE", LocalizedStringResource("版权与署名声明")),
            ("THIRD_PARTY_LICENSES", LocalizedStringResource("第三方开源许可"))
        ]
        return titles.compactMap { name, title in
            bundle.url(forResource: name, withExtension: nil).map { BundledLicense(name: name, title: title, url: $0) }
        }
    }
}

private struct EngineSettings: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("engineURL") private var engineURL: String = ""
    @State private var copied = false
    @State private var cache: ReadCacheStats?
    @State private var clearing = false
    @State private var showAdvanced = false

    private var effectiveURL: String { appState.client.baseURL.absoluteString }
    private var mcpCommand: String {
        let target = appState.mcpTarget
        return AgentMCPManager.launchCommand(workspacePath: target.workspacePath, engineURL: target.engineURL)
    }

    var body: some View {
        let path = appState.workspace?.rootDir ?? appState.workspaceURL.path
        Form {
            Section("工作区") {
                HStack(spacing: 12) {
                    VStack(alignment: .leading, spacing: 3) {
                        Text("当前工作区")
                        Text(verbatim: (path as NSString).abbreviatingWithTildeInPath)
                            .font(.caption.monospaced())
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                            .truncationMode(.middle)
                            .help(path)
                            .anchorPreference(key: SettingsBoundsKey.self, value: .bounds) { [.workspacePath: $0] }
                    }
                    .frame(maxWidth: .infinity, alignment: .leading)
                    Button("在 Finder 中显示") { appState.revealWorkspaceInFinder() }
                        .anchorPreference(key: SettingsBoundsKey.self, value: .bounds) { [.revealWorkspace: $0] }
                    Button("打开工作区…") { appState.openWorkspacePanel() }
                        .disabled(appState.isExternalEngine || appState.isSwitchingWorkspace || appState.isChangingTrust)
                        .anchorPreference(key: SettingsBoundsKey.self, value: .bounds) { [.openWorkspace: $0] }
                }
                if appState.isExternalEngine {
                    Label("外连引擎模式无法热切换", systemImage: "lock.fill")
                }
                if let trust = appState.workspaceTrust {
                    LabeledContent("工作区信任") {
                        HStack(spacing: 8) {
                            Text(trust.statusLabel).foregroundStyle(.secondary)
                            if !appState.isExternalEngine {
                                if trust.trusted {
                                    Button("撤销信任", role: .destructive) {
                                        Task { await appState.untrustCurrentWorkspace() }
                                    }
                                    .disabled(appState.isChangingTrust || appState.isReloadingRegistry)
                                    .anchorPreference(key: SettingsBoundsKey.self, value: .bounds) { [.revokeTrust: $0] }
                                } else {
                                    Button("信任此工作区") { appState.openWorkspaceTrustSheet(inSettings: true) }
                                        .disabled(appState.isChangingTrust)
                                }
                            }
                        }
                    }
                    if let sha256 = trust.registrySha256 {
                        LabeledContent("SHA-256") {
                            Text(verbatim: sha256)
                                .font(.callout.monospaced())
                                .foregroundStyle(.secondary)
                                .lineLimit(1)
                                .truncationMode(.middle)
                                .frame(minWidth: 0, maxWidth: .infinity, alignment: .trailing)
                                .help(sha256)
                        }
                    }
                    if appState.isExternalEngine {
                        Text("在运行 qb 的终端执行 qb workspace trust")
                    }
                }
            }
            .transformAnchorPreference(key: SettingsBoundsKey.self, value: .bounds) { $0[.content] = $1 }

            if !appState.recentWorkspaces.isEmpty {
                Section("最近工作区") {
                    ForEach(appState.recentWorkspaces) { entry in
                        recentWorkspaceRow(entry)
                    }
                }
            }

            Section("Agent") {
                Toggle("允许 Agent 操控界面", isOn: $appState.allowAgentControl)
                let cmd = mcpCommand
                VStack(alignment: .leading, spacing: 6) {
                    HStack {
                        Text("MCP 启动命令")
                        Spacer(minLength: 8)
                        Button(copied ? String(localized: "已复制") : String(localized: "复制")) {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(cmd, forType: .string)
                            copied = true
                        }
                    }
                    Text(verbatim: cmd)
                        .font(.caption.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .frame(maxWidth: .infinity, alignment: .leading)
                }
            }

            Section("缓存") {
                LabeledContent("读取缓存") {
                    HStack {
                        Text(cache.map { "\(bytes($0.bytes)) / \(bytes($0.maxBytes))" } ?? "—")
                            .monospacedDigit()
                        Button("清除") {
                            let generation = appState.workspaceGeneration
                            clearing = true
                            Task {
                                guard appState.isCurrentGeneration(generation) else { return }
                                let result = try? await appState.client.clearReadCache()
                                guard appState.isCurrentGeneration(generation) else { return }
                                cache = result
                                clearing = false
                            }
                        }
                        .disabled(appState.isSwitchingWorkspace || clearing || (cache?.files ?? 0) == 0)
                    }
                }
                if let c = cache, !c.path.isEmpty {
                    LabeledContent("位置") {
                        Text(c.path).font(.callout.monospaced()).lineLimit(1).truncationMode(.middle).textSelection(.enabled)
                    }
                }
            }

            Section("最近的 Agent 动态") {
                if appState.recentAgentLog.isEmpty {
                    Text("暂无").foregroundStyle(.secondary)
                } else {
                    ForEach(Array(appState.recentAgentLog.prefix(8).enumerated()), id: \.offset) { _, line in
                        Text(line).font(.callout)
                    }
                }
            }

            Section {
                DisclosureGroup("高级", isExpanded: $showAdvanced) {
                    LabeledContent("引擎") {
                        StatusDot(ok: appState.isConnected, text: appState.isConnected ? String(localized: "已连接") : String(localized: "未连接"))
                    }
                    LabeledContent("Agent 通道") {
                        StatusDot(ok: appState.isAgentLive, text: appState.isAgentLive ? String(localized: "已连接") : String(localized: "未连接"),
                                  idleColor: QB.caution)
                    }
                    LabeledContent("当前地址") {
                        Text(appState.isConnected || appState.engineMode == .external ? effectiveURL : "—")
                            .font(.callout.monospaced())
                            .textSelection(.enabled)
                    }
                    TextField("外部引擎地址", text: $engineURL, prompt: Text("留空自动托管（重启生效）"))
                        .font(.body.monospaced())
                    LabeledContent("引擎日志") {
                        Button("打开日志") { appState.openEngineLog() }
                    }
                    if let error = appState.engineStartError {
                        Label(error, systemImage: "exclamationmark.triangle")
                            .foregroundStyle(QB.statusError)
                            .font(.callout)
                            .textSelection(.enabled)
                    }
                }
            }
        }
        .sheet(isPresented: $appState.showSettingsTrustSheet) {
            if let review = appState.trustReview {
                WorkspaceTrustSheet(review: review)
            }
        }
        .formStyle(.grouped)
        .task(id: appState.isConnected ? appState.workspaceGeneration : nil) {
            cache = nil
            clearing = false
            guard appState.isConnected else { return }
            let generation = appState.workspaceGeneration
            let result = try? await appState.client.readCacheStats()
            if appState.isCurrentGeneration(generation) { cache = result }
        }
        .onChange(of: engineURL, initial: true) { _, value in
            if !value.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty { showAdvanced = true }
        }
        .onChange(of: appState.engineStartError, initial: true) { _, error in
            if error != nil { showAdvanced = true }
        }
    }

    @ViewBuilder
    private func recentWorkspaceRow(_ entry: RecentWorkspace) -> some View {
        if appState.isExternalEngine {
            recentWorkspaceLabel(entry).foregroundStyle(.secondary).disabled(true)
        } else {
            let isValid = appState.recentWorkspaceValidity[entry.path] == true
            let isCurrent = isValid && appState.isCurrentWorkspace(entry.url)
            HStack {
                if isValid {
                    Button { appState.openRecentWorkspace(entry) } label: { recentWorkspaceLabel(entry) }
                        .buttonStyle(.plain)
                        .disabled(isCurrent || appState.isSwitchingWorkspace)
                    Spacer()
                    if isCurrent { Image(systemName: "checkmark").accessibilityLabel("当前工作区") }
                } else {
                    recentWorkspaceLabel(entry).foregroundStyle(.secondary)
                    Spacer()
                    Button("移除") { appState.removeRecentWorkspace(entry.path) }
                        .disabled(appState.isSwitchingWorkspace)
                }
            }
        }
    }

    private func recentWorkspaceLabel(_ entry: RecentWorkspace) -> some View {
        VStack(alignment: .leading) {
            Text(verbatim: entry.name)
            Text((entry.path as NSString).abbreviatingWithTildeInPath)
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .truncationMode(.middle)
        }
    }

    private func bytes(_ n: Int64) -> String {
        let f = ByteCountFormatter()
        f.countStyle = .file
        f.allowsNonnumericFormatting = false
        return f.string(fromByteCount: n)
    }
}

private struct StatusDot: View {
    let ok: Bool
    let text: String
    var idleColor: Color = QB.statusError

    var body: some View {
        HStack(spacing: 6) {
            Circle().fill(ok ? QB.statusOk : idleColor).frame(width: 8, height: 8)
            Text(text)
        }
    }
}
