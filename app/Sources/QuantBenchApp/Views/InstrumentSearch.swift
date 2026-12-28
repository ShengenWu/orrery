import SwiftUI

/// ⌘K: search instruments across every active source, keeping US segments bound to their source and snapshot.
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
        var segment: SegmentSelection?
        var symbol: String { segment?.item.matched_symbol ?? id }
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                Image(systemName: "magnifyingglass").foregroundStyle(.secondary)
                TextField("代码或名称，例如 AAPL、SPY、Nvidia", text: $query)
                    .textFieldStyle(.plain)
                    .font(.title3)
                    .focused($focused)
                    .onSubmit { open(selection) }
            }
            .padding(14)
            Divider()
            if appState.segmentReselection != nil {
                Text("行情已更新，请重新选择标的").foregroundStyle(QB.caution).padding(8)
            }
            List(results, selection: $selection) { hit in
                InstrumentResultRow(hit: hit)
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
                Button("打开") { open(selection) }
                    .keyboardShortcut(.defaultAction)
                    .disabled(selection == nil)
            }
            .padding(12)
        }
        .frame(width: 620, height: 440)
        .onAppear {
            focused = true
            if let symbol = appState.segmentReselection { query = symbol }
        }
        .onDisappear { searchTask?.cancel() }
        .onChange(of: query) { _, q in schedule(q) }
    }

    private func schedule(_ q: String) {
        searchTask?.cancel()
        results = []
        selection = nil
        let trimmed = q.trimmingCharacters(in: .whitespaces)
        guard !trimmed.isEmpty else {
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
            selection = appState.segmentReselection == nil && hits.first?.segment?.ambiguous != true ? hits.first?.id : nil
        }
    }

    private func search(_ q: String) async -> [Hit] {
        let allSources = appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
        let sources = allSources.filter(\.isActive)
        let generation = appState.workspaceGeneration
        let client = appState.client
        let (segments, instruments) = await withTaskGroup(of: ([SegmentSelection], [InstrumentInfo]).self) { group in
            for source in sources {
                group.addTask {
                    if source.market == "US" {
                        return ((try? await client.matchingSegments(source: source.id, query: q)) ?? [], [])
                    }
                    return ([], (try? await client.searchInstruments(sourceId: source.id, query: q, limit: 15)) ?? [])
                }
            }
            var segments: [SegmentSelection] = []
            var instruments: [InstrumentInfo] = []
            for await (matches, list) in group {
                segments += matches
                instruments += list
            }
            return (segments, instruments)
        }
        guard generation == appState.workspaceGeneration else { return [] }
        let primary = appState.primarySource(forMarket: "US")
        let legacy = Self.rankedHits(instruments, sources: sources, query: q, primarySource: appState.primarySource)
        let upper = q.uppercased()
        func rank(_ hit: Hit) -> (Int, String, Int, Int, String) {
            let source = hit.sources.first
            let exact = hit.symbol == upper || hit.symbol.split(separator: ":").last.map(String.init) == upper
            return (exact ? 0 : 1, hit.symbol, source?.frequency == "1d" ? 0 : 1,
                    source?.id == primary ? 0 : 1, source?.id ?? "")
        }
        let hits = segments.compactMap { segment in
            sources.first { $0.id == segment.source }.map { Self.hit(segment, source: $0) }
        }
        return (hits + legacy).sorted { rank($0) < rank($1) }
    }

    static func hit(_ segment: SegmentSelection, source: SourceInfo) -> Hit {
        let choice = Hit.Source(id: source.id, name: source.name, frequency: source.frequency)
        let item = segment.item
        return Hit(id: segment.id, name: item.company, sources: [choice],
                   range: String(localized: "\(item.matched_start) 至 \(item.matched_end)"), segment: segment)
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
        appState.openInstrument(hit.symbol, sourceId: hit.sources.first?.id, segment: hit.segment)
    }
}

struct InstrumentResultRow: View {
    let hit: InstrumentSearchSheet.Hit

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            HStack(spacing: 10) {
                Text(verbatim: hit.symbol).font(.body.monospaced().weight(.semibold))
                if let name = hit.name { Text(verbatim: name).lineLimit(1) }
                Spacer()
                if let segment = hit.segment, !segment.ambiguous {
                    Text(segment.current ? String(localized: "当前标的") : String(localized: "历史同代码标的"))
                        .font(.callout).padding(.horizontal, 7).padding(.vertical, 2)
                        .background(.primary.opacity(0.09), in: RoundedRectangle(cornerRadius: 5))
                }
            }
            HStack(spacing: 10) {
                Text(verbatim: hit.range).monospacedDigit()
                Text(verbatim: hit.sources.map(\.label).joined(separator: String(localized: "，"))).lineLimit(1)
            }
            .foregroundStyle(.secondary)
        }
        .padding(.vertical, 6)
    }
}
