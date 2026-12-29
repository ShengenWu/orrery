import SwiftUI

struct LabelSidebarBounds: PreferenceKey {
    enum Part { case filter, list, archive }

    static let defaultValue: [Part: Anchor<CGRect>] = [:]

    static func reduce(value: inout [Part: Anchor<CGRect>], nextValue: () -> [Part: Anchor<CGRect>]) {
        value.merge(nextValue(), uniquingKeysWith: { _, last in last })
    }
}

struct LabelSidebarFilter: View {
    @Binding var query: String
    @Binding var selection: String?
    private let tags: [String]
    private let counts: LabelFilterCounts
    private let bundle: Bundle
    @State private var cardState = LabelFilterCardState()
    #if DEBUG
    @Environment(\.offscreenLabelFilterCard) private var offscreenCard
    #endif

    init<Item: SidebarItem>(query: Binding<String>, selection: Binding<String?>,
                            items: [Item], labels: [LabelKey: ResearchLabel], bundle: Bundle = .main) {
        _query = query
        _selection = selection
        tags = SidebarFilter.tags(in: items, labels: labels)
        counts = LabelFilterCounts(items: items, labels: labels)
        self.bundle = bundle
    }

    init(query: Binding<String>, selection: Binding<String?>, tags: [String], counts: LabelFilterCounts, bundle: Bundle) {
        _query = query
        _selection = selection
        self.tags = tags
        self.counts = counts
        self.bundle = bundle
    }

    private var card: LabelFilterCardState {
        #if DEBUG
        if let offscreenCard { return offscreenCard }
        #endif
        return cardState
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
            HStack(spacing: 4) {
                search
                cardButton
            }
            .padding(.horizontal, 10)

            if let selection {
                TagChip {
                    HStack(spacing: 4) {
                        Text(verbatim: selection).lineLimit(1)
                        Button {
                            self.selection = nil
                        } label: {
                            Image(systemName: "xmark")
                                .imageScale(.small)
                                .frame(width: 16, height: 16)
                                .contentShape(Rectangle())
                        }
                        .buttonStyle(.borderless)
                        .accessibilityLabel("清除标签筛选")
                        #if DEBUG
                        .layoutProbe("labels-filter-clear")
                        #endif
                    }
                }
                #if DEBUG
                .transformAnchorPreference(key: LayoutProbeKey.self, value: .bounds) {
                    $0["labels-filter-selection"] = LayoutProbe(anchor: $1, selected: selection)
                }
                #endif
                .padding(.horizontal, 14)
            }
        }
        .padding(.vertical, 8)
        .anchorPreference(key: LabelSidebarBounds.self, value: .bounds) { [.filter: $0] }
        .onChange(of: tags) { _, tags in
            if let selection, !tags.contains(where: { LabelTagValidation.matches($0, selection) }) {
                self.selection = nil
            }
        }
    }

    private var search: some View {
        HStack(spacing: 6) {
            Image(systemName: "magnifyingglass")
                .foregroundStyle(.secondary)
                .accessibilityHidden(true)
            TextField(text: $query) { Text("搜索", bundle: bundle) }
                .textFieldStyle(.plain)
            if !query.isEmpty {
                Button {
                    query = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
                .accessibilityLabel("清除搜索")
            }
        }
        .padding(.vertical, 6)
        .padding(.horizontal, 9)
        .background(.fill.tertiary, in: Capsule())
        #if DEBUG
        .layoutProbe("labels-sidebar-search")
        #endif
    }

    private var cardButton: some View {
        let isPresented = Binding {
            card.isOpen
        } set: { presented in
            if !presented { card.dismiss() }
        }
        return Button {
            card.open()
        } label: {
            Image(systemName: "line.3.horizontal.decrease")
                .foregroundStyle(selection == nil ? AnyShapeStyle(.secondary) : AnyShapeStyle(Color.accentColor))
                .frame(width: 24, height: 24)
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .accessibilityLabel("按标签筛选")
        .accessibilityAddTraits(selection == nil ? [] : .isSelected)
        #if DEBUG
        .layoutProbe("labels-filter-card-button",
                     titles: [String(counts.count(for: nil))] + tags.map { "\($0) \(counts.count(for: $0))" },
                     selected: card.isOpen ? "open" : nil)
        #endif
        // On macOS the trailing edge places the popover to the right of this anchor.
        .popover(isPresented: presentsNativeCard(isPresented), attachmentAnchor: .point(.trailing),
                 arrowEdge: .trailing) {
            LabelFilterCard(state: card, selection: $selection, tags: tags, counts: counts)
        }
    }

    private func presentsNativeCard(_ binding: Binding<Bool>) -> Binding<Bool> {
        #if DEBUG
        if offscreenCard != nil { return .constant(false) }
        #endif
        return binding
    }
}

struct LabelFilterChip: View {
    let tag: String?
    let selection: String?
    let count: Int
    let action: () -> Void

    private var selected: Bool {
        if let selection, let tag { return LabelTagValidation.matches(tag, selection) }
        return selection == nil && tag == nil
    }

    var body: some View {
        Button(action: action) {
            TagChip(selected: selected) {
                HStack(spacing: 6) {
                    (tag.map(Text.init(verbatim:)) ?? Text("全部"))
                        .lineLimit(1)
                        #if DEBUG
                        .layoutProbe("label-filter-chip-name")
                        #endif
                    Text(count, format: .number)
                        .font(.caption2.monospacedDigit())
                        .foregroundStyle(selected ? Color.accentColor.opacity(0.65) : Color.secondary.opacity(0.65))
                        .fixedSize()
                        #if DEBUG
                        .layoutProbe("label-filter-chip-count")
                        #endif
                }
            }
        }
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

private struct TagChip<Content: View>: View {
    var selected = true
    var unselectedFill = AnyShapeStyle(.fill.quaternary)
    @ViewBuilder var content: () -> Content

    var body: some View {
        content()
            .font(.callout.weight(.medium))
            .foregroundStyle(selected ? AnyShapeStyle(Color.accentColor) : AnyShapeStyle(.primary))
            .padding(.horizontal, 8)
            .frame(minHeight: 24)
            .background(selected ? AnyShapeStyle(Color.accentColor.opacity(0.14)) : unselectedFill,
                        in: Capsule())
            .contentShape(Capsule())
    }
}

struct LabelSidebarArchive<Item: Identifiable & SidebarItem, Row: View>: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.factorPageBundle) private var factorPageBundle
    @State private var expanded = false
    @State private var contentHeight: CGFloat?
    let items: [Item]
    let select: (Item) -> Void
    @ViewBuilder let row: (Item) -> Row

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Button {
                expanded.toggle()
            } label: {
                HStack {
                    Image(systemName: expanded ? "chevron.down" : "chevron.right")
                        .imageScale(.small)
                        .accessibilityHidden(true)
                    Text("已归档（\(items.count)）", bundle: factorPageBundle)
                    Spacer()
                }
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(items.isEmpty)
            .accessibilityIdentifier("labels-archive-disclosure")

            if expanded, !items.isEmpty {
                ScrollView {
                    LazyVStack(alignment: .leading, spacing: 4) {
                        ForEach(items) { item in
                            HStack(spacing: 6) {
                                Button {
                                    select(item)
                                } label: {
                                    VStack(alignment: .leading, spacing: 0) {
                                        row(item)
                                        if appState.labels[item.labelKey]?.archivedBy == "agent" {
                                            Text("Agent 归档")
                                                .font(.caption)
                                                .foregroundStyle(.secondary)
                                        }
                                    }
                                    .frame(maxWidth: .infinity, alignment: .leading)
                                    .contentShape(Rectangle())
                                }
                                .buttonStyle(.plain)
                                .opacity(0.55)

                                Button("恢复") { try? appState.editLabel(item.labelKey, .archive(false)) }
                                    .buttonStyle(.bordered)
                                    .controlSize(.small)
                                    .fixedSize()
                            }
                        }
                    }
                    .padding(.horizontal, 14)
                    .padding(.bottom, 8)
                    .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { contentHeight = $0 }
                }
                .scrollBounceBehavior(.basedOnSize)
                .frame(maxHeight: contentHeight)
            }
        }
        .anchorPreference(key: LabelSidebarBounds.self, value: .bounds) { [.archive: $0] }
        .onChange(of: appState.workspaceGeneration) { _, _ in expanded = false }
    }
}

struct LabelArchiveButton: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.factorPageBundle) private var factorPageBundle
    let key: LabelKey

    var body: some View {
        let archived = appState.labels[key]?.archived == true
        Button {
            try? appState.editLabel(key, .archive(!archived))
        } label: {
            if archived {
                Label("恢复", systemImage: "arrow.uturn.backward")
            } else {
                Label {
                    Text("归档", bundle: factorPageBundle)
                } icon: {
                    Image(systemName: "archivebox")
                }
            }
        }
        .buttonStyle(.bordered)
        .fixedSize()
    }
}

struct LabelEditor: View {
    @EnvironmentObject private var appState: AppState
    @Environment(\.factorPageBundle) private var factorPageBundle
    @State private var editing = false
    @State private var draft = ""
    @State private var error: LabelTagValidation?
    @FocusState private var focused: Bool
    let key: LabelKey

    var body: some View {
        VStack(alignment: .leading, spacing: 6) {
            if appState.labels[key]?.archived == true {
                Text("已归档")
                    .font(.callout)
                    .foregroundStyle(.secondary)
            }
            FlowLayout {
                ForEach(Array((appState.labels[key]?.tags ?? []).enumerated()), id: \.offset) { _, tag in
                    let removal = TagRemoval(state: appState, key: key, tag: tag)
                    TagChip(selected: false, unselectedFill: AnyShapeStyle(.fill.tertiary)) {
                        Text(verbatim: tag)
                            .fixedSize(horizontal: false, vertical: true)
                    }
                    .contextMenu {
                        removal.menuItem
                    }
                    .accessibilityAction(named: TagRemoval.title) { removal.perform() }
                }
                if !editing {
                    Button {
                        editing = true
                        focused = true
                    } label: {
                        TagChip(selected: false) {
                            Label {
                                Text("标签", bundle: factorPageBundle)
                            } icon: {
                                Image(systemName: "plus")
                            }
                            .fixedSize()
                        }
                    }
                    .buttonStyle(.plain)
                    .accessibilityIdentifier("labels-add")
                }
            }
            if editing {
                TextField("添加标签", text: $draft)
                    .textFieldStyle(.roundedBorder)
                    .focused($focused)
                    .onSubmit(addTag)
                    .onExitCommand(perform: closeEditor)
                    .onChange(of: draft) { _, _ in error = nil }
                if let error {
                    validationMessage(error)
                        .font(.callout)
                        .foregroundStyle(QB.statusError)
                }
            }
        }
    }

    @MainActor
    struct TagRemoval {
        static let title: LocalizedStringKey = "删除标签"
        let state: AppState
        let key: LabelKey
        let tag: String

        var menuItem: Button<Text> {
            Button(Self.title, role: .destructive) { perform() }
        }

        func perform() {
            try? state.editLabel(key, .remove(tag))
        }
    }

    private func addTag() {
        do {
            try appState.editLabel(key, .add(draft))
            closeEditor()
        } catch let validation as LabelTagValidation {
            error = validation
        } catch {
            appState.statusBanner = error.localizedDescription
        }
    }

    private func closeEditor() {
        editing = false
        draft = ""
        error = nil
    }

    private func validationMessage(_ error: LabelTagValidation) -> Text {
        switch error {
        case .count: Text("最多 32 个标签")
        case .length: Text("标签须为 1 到 32 个字符")
        case .characters: Text("标签不能包含逗号或控制字符")
        }
    }
}
