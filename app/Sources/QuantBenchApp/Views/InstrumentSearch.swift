import SwiftUI

/// ⌘K: search instruments across every active source, grouped by global id.
struct InstrumentSearchSheet: View {
    @EnvironmentObject var appState: AppState
    @Environment(\.dismiss) private var dismiss
    @State private var query = ""
    @State private var results: [Hit] = []
    @State private var selection: String?
    @State private var searchTask: Task<Void, Never>?
    @State private var isSearching = false
    @FocusState private var focused: Bool

    struct Hit: Identifiable, Hashable {
        let id: String
        let name: String?
        struct Source: Hashable {
            let id: String
            let name: String
            let frequency: String

            var label: String { "\(name) (\(frequency))" }
        }

        let sources: [Source]
        let range: String
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                TextField("代码或名称，例如 AAPL、SPY、Nvidia", text: $query)
                    .textFieldStyle(.plain)
                    .font(.title3)
                    .focused($focused)
                    .onSubmit { open(selection ?? results.first?.id) }
            }
            .padding(14)
            Divider()
            List(results, selection: $selection) { hit in
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    Text(verbatim: hit.id).font(.body.monospaced().weight(.medium))
                    Text(verbatim: hit.name ?? "").foregroundStyle(.secondary).lineLimit(1)
                    Spacer()
                    Text(verbatim: hit.sources.map(\.label).joined(separator: String(localized: "，")))
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .help(hit.range)
                }
                .tag(hit.id)
                .contentShape(Rectangle())
                .onTapGesture(count: 2) { open(hit.id) }
            }
            .listStyle(.plain)
            .overlay {
                if results.isEmpty {
                    if isSearching {
                        ProgressView("搜索中…").controlSize(.small)
                    } else {
                        Text(query.isEmpty ? "" : String(localized: "无结果"))
                            .foregroundStyle(.secondary)
                    }
                }
            }
            Divider()
            HStack {
                Spacer()
                Button("取消") { dismiss() }.keyboardShortcut(.cancelAction)
                Button("打开") { open(selection ?? results.first?.id) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(results.isEmpty)
            }
            .padding(12)
        }
        .frame(width: 620, height: 440)
        .onAppear { focused = true }
        .onChange(of: query) { _, q in schedule(q) }
    }

    private func schedule(_ q: String) {
        searchTask?.cancel()
        let trimmed = q.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty else {
            results = []
            selection = nil
            isSearching = false
            return
        }
        isSearching = true
        searchTask = Task {
            try? await Task.sleep(for: .milliseconds(150))
            guard !Task.isCancelled else { return }
            let hits = await search(trimmed)
            guard !Task.isCancelled else { return }
            isSearching = false
            results = hits
            selection = hits.first?.id
        }
    }

    private func search(_ q: String) async -> [Hit] {
        let allSources = appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
        let sources = allSources.filter(\.isActive)
        let generation = appState.workspaceGeneration
        let client = appState.client
        let instruments = await withTaskGroup(of: [InstrumentInfo].self) { group in
            for source in sources {
                group.addTask { (try? await client.searchInstruments(sourceId: source.id, query: q, limit: 15)) ?? [] }
            }
            var instruments: [InstrumentInfo] = []
            for await list in group { instruments.append(contentsOf: list) }
            return instruments
        }
        guard generation == appState.workspaceGeneration else { return [] }
        return Self.rankedHits(instruments, sources: sources, query: q,
                               primarySource: { appState.primarySource(forMarket: $0) })
    }

    static func rankedHits(_ instruments: [InstrumentInfo], sources: [SourceInfo], query: String,
                           primarySource: (String) -> String?) -> [Hit] {
        let bySource = Dictionary(sources.filter(\.isActive).map { ($0.id, $0) }, uniquingKeysWith: { first, _ in first })
        let byInstrument = Dictionary(grouping: instruments.filter { bySource[$0.sourceId] != nil }, by: \.id)
        let upper = query.uppercased()
        let ranked = byInstrument.keys.sorted { a, b in
            let ca = a.split(separator: ":").last.map(String.init) ?? a
            let cb = b.split(separator: ":").last.map(String.init) ?? b
            let ka = (ca == upper ? 0 : 1, ca.hasPrefix(upper) ? 0 : 1, ca.count, ca, a)
            let kb = (cb == upper ? 0 : 1, cb.hasPrefix(upper) ? 0 : 1, cb.count, cb, b)
            return ka < kb
        }
        return ranked.prefix(30).compactMap { id in
            let market = id.split(separator: ":").first.map(String.init) ?? ""
            let primary = primarySource(market)
            let matches = byInstrument[id, default: []].compactMap { instrument in
                bySource[instrument.sourceId].map { (instrument, $0) }
            }.sorted { lhs, rhs in
                let a = lhs.1
                let b = rhs.1
                return (a.frequency != "1d" ? 1 : 0, a.id != primary ? 1 : 0, a.id)
                     < (b.frequency != "1d" ? 1 : 0, b.id != primary ? 1 : 0, b.id)
            }
            guard let (instrument, _) = matches.first else { return nil }
            let choices = matches.map { _, source in
                Hit.Source(id: source.id, name: source.name, frequency: source.frequency)
            }
            return Hit(id: id, name: instrument.name, sources: choices,
                       range: String(localized: "\(instrument.start) 至 \(instrument.end)"))
        }
    }

    private func open(_ id: String?) {
        guard let id, let hit = results.first(where: { $0.id == id }) else { return }
        dismiss()
        appState.openInstrument(hit.id, sourceId: hit.sources.first?.id)
    }
}
