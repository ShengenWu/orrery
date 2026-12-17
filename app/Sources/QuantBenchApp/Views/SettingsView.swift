import AppKit
import SwiftUI

enum SettingsTab: String, CaseIterable, Identifiable {
    case general, sources, universes, engine
    var id: String { rawValue }
}

/// The Settings window (⌘,): everything configured once and rarely touched —
/// appearance, registered data, and the engine / Agent connection.
struct SettingsView: View {
    @AppStorage("settingsTab") private var tab: String = SettingsTab.general.rawValue

    var body: some View {
        TabView(selection: $tab) {
            GeneralSettings()
                .tabItem { Label("通用", systemImage: "gearshape") }
                .tag(SettingsTab.general.rawValue)
            DataView(section: .sources)
                .tabItem { Label("数据源", systemImage: "cylinder.split.1x2") }
                .tag(SettingsTab.sources.rawValue)
            DataView(section: .universes)
                .tabItem { Label("标的池", systemImage: "square.stack.3d.up") }
                .tag(SettingsTab.universes.rawValue)
            EngineSettings()
                .tabItem { Label("引擎与 Agent", systemImage: "point.3.connected.trianglepath.dotted") }
                .tag(SettingsTab.engine.rawValue)
        }
        // One size for every tab: switching tabs must not make the window jump.
        .frame(width: 880, height: 600)
    }
}

private struct GeneralSettings: View {
    @AppStorage("appearanceMode") private var appearanceRaw: String = AppearanceMode.dark.rawValue

    var body: some View {
        Form {
            Picker("外观", selection: $appearanceRaw) {
                ForEach(AppearanceMode.allCases) { mode in
                    Text(mode.label).tag(mode.rawValue)
                }
            }
            .pickerStyle(.segmented)

            Section("致谢") {
                LabeledContent("K 线图") {
                    Link("TradingView Lightweight Charts™", destination: URL(string: "https://www.tradingview.com/lightweight-charts/")!)
                }
            }
        }
        .formStyle(.grouped)
    }
}

private struct EngineSettings: View {
    @EnvironmentObject var appState: AppState
    @AppStorage("engineURL") private var engineURL: String = ""
    @State private var copied = false

    private var effectiveURL: String { appState.client.baseURL.absoluteString }
    private var mcpCommand: String { "qb mcp --engine-url \(effectiveURL)" }

    var body: some View {
        Form {
            Section("连接") {
                LabeledContent("引擎") {
                    StatusDot(ok: appState.isConnected, text: appState.isConnected ? "已连接" : "未连接")
                }
                LabeledContent("Agent 通道") {
                    StatusDot(ok: appState.isAgentLive, text: appState.isAgentLive ? "已连接" : "未连接",
                              idleColor: QB.caution)
                }
                LabeledContent("当前地址") {
                    Text(effectiveURL).font(.callout.monospaced()).textSelection(.enabled)
                }
                TextField("引擎地址（重启生效）", text: $engineURL, prompt: Text("http://127.0.0.1:17321"))
                    .font(.body.monospaced())
            }

            Section("Agent") {
                Toggle("允许 Agent 操控界面", isOn: $appState.allowAgentControl)
                LabeledContent("MCP 启动命令") {
                    HStack {
                        Text(mcpCommand).font(.callout.monospaced()).textSelection(.enabled)
                        Button(copied ? "已复制" : "复制") {
                            NSPasteboard.general.clearContents()
                            NSPasteboard.general.setString(mcpCommand, forType: .string)
                            copied = true
                        }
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
        }
        .formStyle(.grouped)
    }
}

private struct StatusDot: View {
    let ok: Bool
    let text: String
    var idleColor: Color = QB.loss

    var body: some View {
        HStack(spacing: 6) {
            Circle().fill(ok ? QB.gain : idleColor).frame(width: 8, height: 8)
            Text(text)
        }
    }
}
