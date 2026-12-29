import Observation
import SwiftUI

/// What the 数据 sidebar and its detail share.
@MainActor
@Observable
final class DataPageState {
    enum Selection: Hashable {
        case source(String)
        case universe(String)
    }

    var selection: Selection?
    var pendingDeletion: Selection?
}

extension AppState {
    var dataSources: [SourceInfo] { sources.isEmpty ? (workspace?.sources ?? []) : sources }

    func alpacaJob(_ id: String) -> AlpacaStatus? { alpaca?.jobs.first { $0.id == id } }

    /// Downloads whose source is not registered yet.
    var unregisteredJobs: [AlpacaStatus] {
        alpaca?.jobs.filter { job in !dataSources.contains { $0.id == job.id } } ?? []
    }
}

/// 数据: registered sources and universes.
struct DataSidebar: View {
    @EnvironmentObject private var appState: AppState
    @Bindable var state: DataPageState

    var body: some View {
        List(selection: $state.selection) {
            Section {
                ForEach(appState.unregisteredJobs) { job in
                    DataRow(name: job.displayName, market: "US", facts: [job.settings.frequency], status: job.statusColor)
                        .tag(DataPageState.Selection.source(job.id))
                }
                ForEach(appState.dataSources) { s in
                    DataRow(
                        name: s.name, market: s.market,
                        facts: [s.frequency] + (s.coverage.map { [String(localized: "\($0.symbols) 只")] } ?? []),
                        badge: s.status.disabledLabel
                            ?? (appState.workspace?.market(s.market)?.primarySource == s.id ? String(localized: "默认") : nil),
                        status: appState.alpacaJob(s.id)?.statusColor ?? s.statusColor,
                        isEnabled: s.isActive
                    )
                    .contextMenu {
                        Button("删除…", role: .destructive) { state.pendingDeletion = .source(s.id) }
                    }
                    .tag(DataPageState.Selection.source(s.id))
                }
            } header: {
                HStack {
                    Text("数据源")
                    Spacer()
                    Button {
                        Task { await appState.reloadRegistry() }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                    }
                    .buttonStyle(.borderless)
                    .help("重载注册表")
                    .accessibilityLabel("重载注册表")
                    .disabled(appState.isReloadingRegistry)
                }
            }

            Section("标的池") {
                ForEach(appState.workspace?.universes ?? []) { u in
                    DataRow(
                        name: u.name, market: u.market,
                        facts: [u.kind == "static" ? String(localized: "\(u.symbols.count) 只") : u.kindLabel],
                        badge: appState.workspace?.defaultUniverse == u.id ? String(localized: "默认") : nil
                    )
                    .contextMenu {
                        if DataView.canDelete(u) {
                            Button("删除…", role: .destructive) { state.pendingDeletion = .universe(u.id) }
                        }
                    }
                    .tag(DataPageState.Selection.universe(u.id))
                }
            }
        }
        .listStyle(.sidebar)
        .safeAreaPadding(.top, 8)
    }
}

/// The one row shape for everything in the data sidebar.
private struct DataRow: View {
    let name: String
    let market: String
    let facts: [String]
    var badge: String? = nil
    var status: Color? = nil
    var isEnabled = true

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(spacing: 6) {
                Text(verbatim: name)
                    .font(.body.weight(.medium))
                    .foregroundStyle(isEnabled ? .primary : .secondary)
                    .lineLimit(1)
                Spacer(minLength: 0)
                if let badge {
                    Text(verbatim: badge).font(.caption).foregroundStyle(.secondary)
                }
                if let status {
                    Circle().fill(status).frame(width: 7, height: 7)
                }
            }
            HStack(spacing: 6) {
                Text(verbatim: market)
                ForEach(facts, id: \.self) { Text(verbatim: $0) }
            }
            .font(.caption)
            .foregroundStyle(.secondary)
            .lineLimit(1)
        }
        .padding(.vertical, 4)
    }
}
