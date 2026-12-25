import SwiftUI

struct LabelFilterCounts {
    private let total: Int
    private let byTag: [[UInt8]: Int]

    init<Item: SidebarItem>(items: [Item], labels: [LabelKey: ResearchLabel]) {
        var total = 0
        var byTag: [[UInt8]: Int] = [:]
        for item in items {
            let label = labels[item.labelKey]
            guard label?.archived != true else { continue }
            total += 1
            let tags = Set((label?.tags ?? []).map { Array($0.lowercased().utf8) })
            for tag in tags { byTag[tag, default: 0] += 1 }
        }
        self.total = total
        self.byTag = byTag
    }

    func count(for tag: String?) -> Int {
        guard let tag else { return total }
        return byTag[Array(tag.lowercased().utf8), default: 0]
    }
}

@Observable
final class LabelFilterCardState {
    var query = ""
    private(set) var isOpen = false

    private var searchTerm: String {
        query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
    }

    var isSearching: Bool { !searchTerm.isEmpty }

    func options(in tags: [String]) -> [String?] {
        let term = searchTerm
        // Literal substring matching uses the same lowercase spelling as LabelTagValidation.
        return [nil] + tags.filter { term.isEmpty || $0.lowercased().range(of: term, options: .literal) != nil }
            .map(Optional.some)
    }

    func open() {
        query = ""
        isOpen = true
    }

    func dismiss() {
        isOpen = false
        query = ""
    }

    func choose(_ tag: String?, selection: Binding<String?>) {
        selection.wrappedValue = tag
        dismiss()
    }

    func submit(in tags: [String], selection: Binding<String?>) {
        if !isSearching {
            choose(nil, selection: selection)
        } else if let firstMatch = options(in: tags).dropFirst().first {
            choose(firstMatch, selection: selection)
        }
    }
}

struct LabelFilterCard: View {
    @Bindable var state: LabelFilterCardState
    @Binding var selection: String?
    let tags: [String]
    let counts: LabelFilterCounts
    @FocusState private var searchFocused: Bool
    @State private var searchHeight: CGFloat = 0
    @State private var listHeight: CGFloat?
    private static let inset: CGFloat = 16
    private static let spacing: CGFloat = 8

    var body: some View {
        let options = state.options(in: tags)
        let showsSearch = tags.count >= 6
        let availableHeight = max(0, 420 - 2 * Self.inset - (showsSearch ? Self.spacing + searchHeight : 0))

        VStack(alignment: .leading, spacing: Self.spacing) {
            if showsSearch {
                search
                    .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { searchHeight = $0 }
                    #if DEBUG
                    .layoutProbe("label-card-search")
                    #endif
            }
            ScrollView {
                VStack(alignment: .leading, spacing: 6) {
                    FlowLayout(spacing: 8) {
                        ForEach(options, id: \.self) { tag in
                            LabelFilterChip(tag: tag, selection: selection, count: counts.count(for: tag)) {
                                state.choose(tag, selection: $selection)
                            }
                            #if DEBUG
                            .layoutProbe("label-card-option-\(tag.map { "tag-\($0)" } ?? "all")",
                                         titles: [String(counts.count(for: tag))])
                            #endif
                        }
                    }
                    .buttonStyle(.borderless)
                    if state.isSearching && options.count == 1 {
                        Text("没有匹配的标签")
                            .foregroundStyle(.secondary)
                    }
                }
                .frame(maxWidth: .infinity, alignment: .leading)
                .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { listHeight = $0 }
                #if DEBUG
                .transformAnchorPreference(key: LayoutProbeKey.self, value: .bounds) { probes, bounds in
                    probes["label-card-content"] = LayoutProbe(anchor: bounds)
                }
                #endif
            }
            .scrollIndicators(.never)
            .scrollBounceBehavior(.basedOnSize)
            .frame(height: min(listHeight ?? availableHeight, availableHeight))
        }
        .padding(Self.inset)
        .frame(width: 300)
        .onAppear { searchFocused = showsSearch }
        .onChange(of: showsSearch) { _, showsSearch in
            searchFocused = showsSearch
            if !showsSearch { state.query = "" }
        }
        .onExitCommand { state.dismiss() }
        #if DEBUG
        .transformAnchorPreference(key: LayoutProbeKey.self, value: .bounds) { probes, bounds in
            probes["label-filter-card"] = LayoutProbe(anchor: bounds)
        }
        #endif
    }

    private var search: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass")
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            TextField("搜索标签", text: $state.query)
                .textFieldStyle(.plain)
                .focused($searchFocused)
                .onSubmit { state.submit(in: tags, selection: $selection) }
            if !state.query.isEmpty {
                Button {
                    state.query = ""
                    searchFocused = true
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("清除搜索")
            }
        }
        .padding(6)
        .background(.fill.tertiary, in: RoundedRectangle(cornerRadius: 5))
    }
}

#if DEBUG
extension EnvironmentValues {
    /// Hosts the card separately in offscreen tests without presenting a system popover.
    @Entry var offscreenLabelFilterCard: LabelFilterCardState?
}
#endif
