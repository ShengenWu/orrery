import SwiftUI

/// Which sidebar groups are folded away and which show every item, kept across launches.
struct SidebarFolds: RawRepresentable, Equatable {
    static let previewCount = 5
    private(set) var collapsed: Set<String> = []
    private(set) var expanded: Set<String> = []

    init() {}

    init?(rawValue: String) {
        for line in rawValue.split(separator: "\n") {
            switch line.first {
            case "-": collapsed.insert(String(line.dropFirst()))
            case "+": expanded.insert(String(line.dropFirst()))
            default: break
            }
        }
    }

    var rawValue: String {
        (collapsed.map { "-" + $0 } + expanded.map { "+" + $0 }).sorted().joined(separator: "\n")
    }

    mutating func toggleCollapsed(_ id: String) { collapsed.formSymmetricDifference([id]) }
    mutating func toggleExpanded(_ id: String) { expanded.formSymmetricDifference([id]) }

    /// A filter shows every match. A preview keeps the selected items beyond the first few.
    func visible<Item: Identifiable>(_ items: [Item], in id: String, selected: Set<Item.ID>, isFiltering: Bool) -> [Item] {
        if isFiltering { return items }
        if collapsed.contains(id) { return [] }
        if expanded.contains(id) { return items }
        return items.enumerated().filter { $0.offset < Self.previewCount || selected.contains($0.element.id) }.map(\.element)
    }
}

/// A sidebar list section that folds, and previews its first items until asked for all of them.
struct SidebarGroup<Item: Identifiable, Row: View>: View {
    let id: String
    let title: String
    let items: [Item]
    let selected: Set<Item.ID>
    let isFiltering: Bool
    @Binding var folds: SidebarFolds
    @ViewBuilder let row: (Item) -> Row
    @Environment(\.factorPageBundle) private var bundle

    var body: some View {
        let isCollapsed = !isFiltering && folds.collapsed.contains(id)
        Section {
            ForEach(folds.visible(items, in: id, selected: selected, isFiltering: isFiltering), content: row)
            if !isFiltering, !isCollapsed, items.count > SidebarFolds.previewCount {
                Button {
                    folds.toggleExpanded(id)
                } label: {
                    Group {
                        if folds.expanded.contains(id) {
                            Text("收起", bundle: bundle)
                        } else {
                            Text("显示全部 \(items.count) 个", bundle: bundle)
                        }
                    }
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(.vertical, 4)
                    .contentShape(Rectangle())
                }
                .buttonStyle(.plain)
            }
        } header: {
            Button {
                folds.toggleCollapsed(id)
            } label: {
                HStack(spacing: 4) {
                    Text(verbatim: title)
                    Image(systemName: "chevron.right")
                        .imageScale(.small)
                        .rotationEffect(.degrees(isCollapsed ? 0 : 90))
                        .accessibilityHidden(true)
                    Spacer(minLength: 0)
                }
                .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .disabled(isFiltering)
            .accessibilityValue(isCollapsed ? Text("已收起", bundle: bundle) : Text("已展开", bundle: bundle))
        }
    }
}
