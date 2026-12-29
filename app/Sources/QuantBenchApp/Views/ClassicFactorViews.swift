import SwiftUI

extension EnvironmentValues {
    @Entry var factorPageBundle = Bundle.main
}

struct ClassicCatalogSidebar: View {
    let entries: [ClassicFactor]
    @Binding var selection: String?
    @Binding var query: String
    @Binding var tag: String?
    @Binding var folds: SidebarFolds
    let error: String?
    let isLoading: Bool
    let retry: () -> Void
    @Environment(\.locale) private var locale
    @Environment(\.factorPageBundle) private var bundle

    var body: some View {
        let tags = filterTags
        let selected = tags.first { $0.name == tag }
        let visible = entries.filter { selected?.matches($0) != false && matchesQuery($0) }
        Group {
            if isLoading && entries.isEmpty {
                ProgressView().controlSize(.small).frame(maxWidth: .infinity, maxHeight: .infinity)
            } else if let error {
                VStack(spacing: 8) {
                    Text(verbatim: error).font(.callout).foregroundStyle(.secondary)
                    Button(action: retry) { Text("重试", bundle: bundle) }
                }
                .padding(12)
                .frame(maxWidth: .infinity, maxHeight: .infinity)
            } else {
                List(selection: $selection) {
                    ForEach(ClassicFactor.Library.allCases) { library in
                        let group = visible.filter { $0.library == library }
                        if !group.isEmpty {
                            SidebarGroup(id: "classic/\(library.title)", title: library.title, items: group,
                                         selected: selection.map { [$0] } ?? [],
                                         isFiltering: !query.isEmpty || tag != nil, folds: $folds) { factor in
                                row(factor).tag(factor.id)
                            }
                        }
                    }
                }
                .listStyle(.sidebar)
            }
        }
        .safeAreaBar(edge: .top, spacing: 0) {
            LabelSidebarFilter(
                query: $query, selection: $tag, tags: tags.map(\.name),
                counts: LabelFilterCounts(total: entries.count, byTag: Dictionary(
                    tags.map { tag in (tag.name, entries.count(where: tag.matches)) }, uniquingKeysWith: { first, _ in first }
                )),
                bundle: bundle
            )
        }
    }

    private struct FilterTag {
        let name: String
        let matches: (ClassicFactor) -> Bool
    }

    private var filterTags: [FilterTag] {
        ClassicFactor.Library.allCases.map { library in
            FilterTag(name: library.title) { $0.library == library }
        } + [
            FilterTag(name: String(localized: "可用", bundle: bundle)) { $0.isSupported },
            FilterTag(name: String(localized: "暂不支持", bundle: bundle)) { !$0.isSupported },
        ]
    }

    private func matchesQuery(_ factor: ClassicFactor) -> Bool {
        let term = query.trimmingCharacters(in: .whitespacesAndNewlines)
        return term.isEmpty || [factor.name, factor.id, factor.explanation.text(in: locale)]
            .contains { $0.localizedStandardContains(term) }
    }

    private func row(_ factor: ClassicFactor) -> some View {
        FactorRowLabel(name: factor.name, id: factor.id,
                       detail: factor.isSupported ? nil : Text("暂不支持", bundle: bundle)) {
            EmptyView()
        }
        .opacity(factor.isSupported ? 1 : 0.55)
        .padding(.vertical, 4)
#if DEBUG
        .layoutProbe("classic-row-\(factor.id)")
#endif
    }
}

struct ClassicFactorDefinition: View {
    let factor: ClassicFactor
    let adopted: Bool
    let adopting: Bool
    let error: String?
    let adopt: () -> Void

    @Environment(\.locale) private var locale
    @Environment(\.factorPageBundle) private var bundle

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            FactorDefinitionLayout(
                name: factor.name, id: factor.id, category: factor.library.title,
                formula: (factor.isSupported ? factor.expression : nil) ?? factor.formula
            ) {
                EmptyView()
            } action: {
                Button(action: adopt) {
                    if adopted {
                        Text("已收入我的因子", bundle: bundle)
                    } else if adopting {
                        Text("正在收录…", bundle: bundle)
                    } else {
                        Text("收入我的因子", bundle: bundle)
                    }
                }
                .buttonStyle(.bordered)
                .disabled(adopted || adopting || !factor.isSupported)
                .fixedSize()
            } detail: {
                Text(verbatim: factor.explanation.text(in: locale))
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
            } facts: {
                ForEach(factor.fields, id: \.self) { field in
                    FactTag(text: field, mono: true, truncates: true)
                }
            }
            Text(verbatim: factor.citation)
                .font(.callout)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
            if !factor.isSupported {
                Label {
                    Text(verbatim: factor.unsupportedReason(bundle: bundle))
                } icon: {
                    Image(systemName: "exclamationmark.circle")
                }
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
            }
            if let error {
                Label(error, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
            }
        }
    }
}
