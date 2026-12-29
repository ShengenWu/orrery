import SwiftUI

/// The window's sidebar: the four pages, then what the open page lists.
struct PageSidebar: View {
    @EnvironmentObject private var appState: AppState
    let classicLibrary: ClassicFactorLibrary
    let dataState: DataPageState
    let openSettingsAt: (SettingsTab?) -> Void

    var body: some View {
        // The pages and footer stay outside the list, so rows never scroll behind them.
        VStack(spacing: 0) {
            pages
            Group {
                if appState.isWorkspaceHandoff {
                    Color.clear
                } else {
                    switch appState.selectedTab {
                    case .factors: FactorsSidebar(classicLibrary: classicLibrary)
                    case .strategies: StrategiesSidebar()
                    case .data: DataSidebar(state: dataState)
                    case .chart: Color.clear
                    }
                }
            }
            .id(appState.workspaceGeneration)
            .frame(maxWidth: .infinity, maxHeight: .infinity)
            footer
        }
    }

    private var pages: some View {
        VStack(spacing: 2) {
            ForEach(SidebarTab.allCases) { tab in
                PageRow(tab: tab, isSelected: appState.selectedTab == tab) { appState.selectedTab = tab }
                    .anchorPreference(key: RailAnchorKey.self, value: .bounds) { [.tab(tab): $0] }
            }
        }
        .padding(.horizontal, 10)
        .padding(.bottom, 6)
    }

    /// The Agent ring sits in this row's leading corner, drawn by `AgentOverlay` so the launch intro can land on it.
    private var footer: some View {
        HStack {
            Spacer()
            Button {
                openSettingsAt(appState.isConnected ? nil : .engine)
            } label: {
                Image(systemName: "gearshape")
                    .foregroundStyle(.secondary)
                    .frame(width: 28, height: 28)
                    .contentShape(Rectangle())
                    .overlay(alignment: .topTrailing) {
                        if !appState.isConnected {
                            Circle().fill(QB.statusError).frame(width: 7, height: 7)
                        }
                    }
            }
            .buttonStyle(.plain)
            .help(title)
            .accessibilityLabel(title)
        }
        .padding(.horizontal, 10)
        .frame(height: 40)
    }

    private var title: String {
        appState.isConnected ? String(localized: "设置") : String(localized: "设置（引擎未连接）")
    }
}

private struct PageRow: View {
    let tab: SidebarTab
    let isSelected: Bool
    let action: () -> Void
    @State private var isHovered = false

    var body: some View {
        Button(action: action) {
            HStack(spacing: 8) {
                Group {
                    switch tab {
                    case .chart: CandlestickGlyph(size: 15)
                    case .data: DatabaseGlyph(size: 15)
                    default: Image(systemName: tab.systemImage)
                    }
                }
                .frame(width: 22)
                Text(verbatim: tab.title)
                Spacer(minLength: 0)
            }
            .fontWeight(isSelected ? .semibold : .regular)
            .padding(.horizontal, 8)
            .frame(height: 30)
            .background(isSelected ? AnyShapeStyle(.fill.tertiary) : AnyShapeStyle(.fill.quaternary.opacity(isHovered ? 1 : 0)),
                        in: RoundedRectangle(cornerRadius: 8, style: .continuous))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .onHover { isHovered = $0 }
        .accessibilityAddTraits(isSelected ? .isSelected : [])
    }
}
