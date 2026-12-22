import SwiftUI

/// ⌘K: search instruments across every registered daily source, grouped by global id.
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
        let kind: String?
        /// Sources that have this instrument, primary source first.
        let sources: [String]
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
                    Text(verbatim: hit.sources.map { appState.sourceName($0) }.joined(separator: String(localized: "，")))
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
        let sources = allSources.filter { $0.isActive && $0.frequency == "1d" }
        var merged: [String: (InstrumentInfo, [String])] = [:]
        var order: [String] = []
        await withTaskGroup(of: [InstrumentInfo].self) { group in
            for s in sources {
                group.addTask { (try? await appState.client.searchInstruments(sourceId: s.id, query: q, limit: 15)) ?? [] }
            }
            for await list in group {
                for inst in list {
                    if var entry = merged[inst.id] {
                        entry.1.append(inst.sourceId)
                        merged[inst.id] = entry
                    } else {
                        merged[inst.id] = (inst, [inst.sourceId])
                        order.append(inst.id)
                    }
                }
            }
        }
        let upper = q.uppercased()
        let ranked = order.sorted { a, b in
            let ca = a.split(separator: ":").last.map(String.init) ?? a
            let cb = b.split(separator: ":").last.map(String.init) ?? b
            let ka = (ca == upper ? 0 : 1, ca.hasPrefix(upper) ? 0 : 1, ca.count)
            let kb = (cb == upper ? 0 : 1, cb.hasPrefix(upper) ? 0 : 1, cb.count)
            return ka != kb ? ka < kb : ca < cb
        }
        return ranked.prefix(30).compactMap { id in
            guard let (inst, srcs) = merged[id] else { return nil }
            let primary = appState.primarySource(forMarket: appState.marketOf(id))
            let sortedSrcs = srcs.sorted { ($0 != primary ? 1 : 0, $0) < ($1 != primary ? 1 : 0, $1) }
            return Hit(id: id, name: inst.name, kind: inst.kind, sources: sortedSrcs, range: String(localized: "\(inst.start) 至 \(inst.end)"))
        }
    }

    private func open(_ id: String?) {
        guard let id, let hit = results.first(where: { $0.id == id }) else { return }
        dismiss()
        appState.openInstrument(hit.id, sourceId: hit.sources.first)
    }
}
