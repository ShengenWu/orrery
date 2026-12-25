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
    @State private var position = ScrollPosition(x: 0)
    @State private var viewport = Viewport()
    @State private var chipHeight: CGFloat?
    private static let arrowWidth: CGFloat = 14

    private struct Viewport: Equatable {
        var width: CGFloat = 0
        var end: CGFloat = 0
        var offset: CGFloat = 0

        var canScrollLeft: Bool { offset > 0.5 }
        var canScrollRight: Bool { end - offset > 0.5 }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 8) {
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

            ScrollView(.horizontal) {
                HStack(spacing: 6) {
                    filterChip(Text("全部"), tag: nil)
                        #if DEBUG
                        .layoutProbe("labels-filter-all")
                        #endif
                    ForEach(Array(tags.enumerated()), id: \.offset) { _, tag in
                        filterChip(Text(verbatim: tag), tag: tag)
                    }
                }
                .fixedSize()
                .onGeometryChange(for: CGFloat.self) { $0.size.height } action: { chipHeight = $0 }
                .padding(.horizontal, 14)
            }
            .scrollIndicators(.never)
            .scrollBounceBehavior(.basedOnSize, axes: .horizontal)
            .scrollPosition($position)
            .onScrollGeometryChange(for: Viewport.self) { geometry in
                let width = geometry.containerSize.width
                let end = max(0, geometry.contentSize.width - width)
                return Viewport(width: width, end: end, offset: min(end, max(0, geometry.contentOffset.x)))
            } action: { _, geometry in
                viewport = geometry
            }
            .frame(height: chipHeight)
            .mask { edgeMask }
            .overlay(alignment: .leading) {
                if viewport.canScrollLeft { pageButton(towardLeft: true) }
            }
            .overlay(alignment: .trailing) {
                if viewport.canScrollRight { pageButton(towardLeft: false) }
            }
            .anchorPreference(key: LabelSidebarBounds.self, value: .bounds) { [.filter: $0] }
        }
        .padding(.vertical, 8)
        .onChange(of: tags) { _, tags in
            if let selection, !tags.contains(where: { LabelTagValidation.matches($0, selection) }) {
                self.selection = nil
            }
        }
    }

    private var edgeMask: some View {
        let width = max(1, viewport.width)
        let fade = min(0.5, 24 / width)
        // Keep clipped letters clear of the arrow glyphs within each masked edge.
        let arrow = min(fade, Self.arrowWidth / width)
        let left: Color = viewport.canScrollLeft ? .clear : .black
        let right: Color = viewport.canScrollRight ? .clear : .black
        return LinearGradient(stops: [
            .init(color: left, location: 0),
            .init(color: left, location: arrow),
            .init(color: .black, location: fade),
            .init(color: .black, location: 1 - fade),
            .init(color: right, location: 1 - arrow),
            .init(color: right, location: 1),
        ], startPoint: .leading, endPoint: .trailing)
    }

    private func pageButton(towardLeft: Bool) -> some View {
        Button {
            let step = viewport.width * 0.8
            let target = viewport.offset + (towardLeft ? -step : step)
            withAnimation(.easeInOut(duration: 0.2)) {
                position.scrollTo(x: min(viewport.end, max(0, target)))
            }
        } label: {
            Image(systemName: towardLeft ? "chevron.left" : "chevron.right")
                .font(.caption.weight(.semibold))
                .foregroundStyle(.secondary)
                .frame(width: Self.arrowWidth, height: chipHeight)
                .contentShape(Rectangle())
        }
        .buttonStyle(.borderless)
        .accessibilityLabel(towardLeft ? Text("向左滚动标签") : Text("向右滚动标签"))
        #if DEBUG
        .layoutProbe(towardLeft ? "labels-scroll-left" : "labels-scroll-right")
        #endif
    }

    private func filterChip(_ title: Text, tag: String?) -> some View {
        let selected = if let selection, let tag {
            LabelTagValidation.matches(tag, selection)
        } else {
            selection == nil && tag == nil
        }
        return Button {
            selection = tag
        } label: {
            TagChip(selected: selected) {
                title.fixedSize()
            }
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(selected ? .isSelected : [])
    }
}

private struct TagChip<Content: View>: View {
    var selected = true
    @ViewBuilder var content: () -> Content

    var body: some View {
        content()
            .font(.callout.weight(.medium))
            .foregroundStyle(selected ? AnyShapeStyle(Color.accentColor) : AnyShapeStyle(.primary))
            .padding(.horizontal, 8)
            .frame(minHeight: 24)
            .background(selected ? AnyShapeStyle(Color.accentColor.opacity(0.14)) : AnyShapeStyle(.fill.quaternary),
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
                    TagChip {
                        HStack(spacing: 3) {
                            Text(verbatim: tag)
                                .fixedSize(horizontal: false, vertical: true)
                            Button {
                                try? appState.editLabel(key, .remove(tag))
                            } label: {
                                Image(systemName: "xmark")
                                    .imageScale(.small)
                                    .frame(width: 16, height: 16)
                                    .contentShape(Rectangle())
                            }
                            .buttonStyle(.plain)
                            .accessibilityLabel("移除标签 \(tag)")
                        }
                    }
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
