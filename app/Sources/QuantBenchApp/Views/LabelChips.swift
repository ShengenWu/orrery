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
    let tags: [String]
    @State private var cardState = LabelFilterCardState()
    @State private var contentWidth: CGFloat = 0
    @State private var availableWidth: CGFloat = 0
    @State private var fadesTrailingEdge = false
    @State private var chipHeight: CGFloat?
    @State private var searchHeight: CGFloat = 0
    @State private var cardHeight: CGFloat = 0
    #if DEBUG
    @Environment(\.offscreenLabelFilterCard) private var offscreenCard
    #endif
    private static let arrowWidth: CGFloat = 16
    private static let spacing: CGFloat = 8

    private var card: LabelFilterCardState {
        #if DEBUG
        if let offscreenCard { return offscreenCard }
        #endif
        return cardState
    }

    private var hasOverflow: Bool { availableWidth > 0 && contentWidth > availableWidth + 0.5 }

    var body: some View {
        VStack(alignment: .leading, spacing: Self.spacing) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass")
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                TextField("搜索", text: $query)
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
            .padding(6)
            .background(.fill.tertiary, in: RoundedRectangle(cornerRadius: 5))
            .padding(.horizontal, 14)
            .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { searchHeight = $0 }

            strip
        }
        .padding(.vertical, 8)
        .onChange(of: tags) { _, tags in
            if let selection, !tags.contains(where: { LabelTagValidation.matches($0, selection) }) {
                self.selection = nil
            }
        }
    }

    private var strip: some View {
        ScrollViewReader { proxy in
            HStack(spacing: 0) {
                ScrollView(.horizontal) {
                    HStack(spacing: 6) {
                        LabelFilterChip(tag: nil, selection: selection) { selection = nil }
                            .id(nil as String?)
                            #if DEBUG
                            .layoutProbe("labels-filter-all")
                            #endif
                        ForEach(tags, id: \.self) { tag in
                            LabelFilterChip(tag: tag, selection: selection) { selection = tag }
                                .id(Optional(tag))
                                #if DEBUG
                                .layoutProbe("labels-filter-tag-\(tag)")
                                #endif
                        }
                    }
                    .buttonStyle(.plain)
                    .fixedSize()
                    .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { chipHeight = $0 }
                    .padding(.horizontal, 14)
                    .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { contentWidth = $0 }
                }
                .scrollIndicators(.never)
                .scrollBounceBehavior(.basedOnSize, axes: .horizontal)
                .onScrollGeometryChange(for: Bool.self) { geometry in
                    geometry.contentSize.width - geometry.containerSize.width - geometry.contentOffset.x > 0.5
                } action: { _, fades in
                    fadesTrailingEdge = fades
                }
                .frame(height: chipHeight)
                .mask {
                    if hasOverflow && fadesTrailingEdge {
                        HStack(spacing: 0) {
                            Color.black
                            LinearGradient(colors: [.black, .clear], startPoint: .leading, endPoint: .trailing)
                                .frame(width: 24)
                        }
                    } else {
                        Color.black
                    }
                }
                if hasOverflow { cardButton }
            }
            .onChange(of: card.revealCount) { _, _ in
                proxy.scrollTo(selection, anchor: .center)
            }
            .onGeometryChange(for: CGFloat.self) { $0.size.width } action: { availableWidth = $0 }
            .onChange(of: hasOverflow) { _, overflows in
                if !overflows { card.dismiss() }
            }
            .anchorPreference(key: LabelSidebarBounds.self, value: .bounds) { [.filter: $0] }
        }
    }

    private var cardButton: some View {
        let isPresented = Binding {
            card.isOpen
        } set: { presented in
            if !presented { card.dismiss() }
        }
        let button = Button {
            card.open()
        } label: {
            Image(systemName: "chevron.right")
                .font(.caption.weight(.semibold))
                .foregroundStyle(card.isOpen ? AnyShapeStyle(Color.accentColor) : AnyShapeStyle(.secondary))
                .frame(width: Self.arrowWidth, height: chipHeight)
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .accessibilityLabel("打开标签筛选")
        .accessibilityAddTraits(card.isOpen ? .isSelected : [])
        #if DEBUG
        .layoutProbe("labels-filter-card-button", selected: card.isOpen ? "open" : nil)
        #endif
        // Center the popover beside the strip with its top near the sidebar search field.
        let anchor = CGRect(x: Self.arrowWidth, y: cardHeight / 2 - searchHeight - Self.spacing,
                            width: 0, height: 1)
        return button
            .popover(isPresented: presentsNativeCard(isPresented), attachmentAnchor: .rect(.rect(anchor)),
                     arrowEdge: .leading) {
                LabelFilterCard(state: card, selection: $selection, tags: tags)
                    .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { cardHeight = $0 }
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
    let action: () -> Void

    private var selected: Bool {
        if let selection, let tag { return LabelTagValidation.matches(tag, selection) }
        return selection == nil && tag == nil
    }

    var body: some View {
        Button(action: action) {
            TagChip(selected: selected) {
                (tag.map(Text.init(verbatim:)) ?? Text("全部"))
                    .lineLimit(1)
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
    @State private var expanded = false
    @State private var contentHeight: CGFloat?
    let items: [Item]
    let select: (Item) -> Void
    @ViewBuilder let row: (Item) -> Row

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            Divider()
            Button {
                expanded.toggle()
            } label: {
                HStack {
                    Image(systemName: expanded ? "chevron.down" : "chevron.right")
                        .imageScale(.small)
                        .accessibilityHidden(true)
                    Text("已归档（\(items.count)）")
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
    let key: LabelKey

    var body: some View {
        let archived = appState.labels[key]?.archived == true
        Button {
            try? appState.editLabel(key, .archive(!archived))
        } label: {
            if archived {
                Label("恢复", systemImage: "arrow.uturn.backward")
            } else {
                Label("归档", systemImage: "archivebox")
            }
        }
        .buttonStyle(.bordered)
        .fixedSize()
    }
}

struct LabelEditor: View {
    @EnvironmentObject private var appState: AppState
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
                            Label("标签", systemImage: "plus")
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
