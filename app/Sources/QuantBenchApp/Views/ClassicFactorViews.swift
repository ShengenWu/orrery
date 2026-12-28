import SwiftUI

extension EnvironmentValues {
    @Entry var factorPageBundle = Bundle.main
}

struct ClassicCatalogSidebar: View {
    let entries: [ClassicFactor]
    @Binding var selection: String?
    let error: String?
    let isLoading: Bool
    let retry: () -> Void
    @Environment(\.locale) private var locale
    @Environment(\.factorPageBundle) private var bundle
    @State private var query = ""
    @State private var status: ClassicFactor.Status?

    var body: some View {
        let visible = entries.filter(matches)
        VStack(spacing: 0) {
            searchControls
            if isLoading && entries.isEmpty {
                ProgressView().controlSize(.small).frame(maxHeight: .infinity)
            } else if let error {
                VStack(spacing: 8) {
                    Text(verbatim: error).font(.callout).foregroundStyle(.secondary)
                    Button(action: retry) { Text("重试", bundle: bundle) }
                }
                .padding(12)
                .frame(maxHeight: .infinity)
            } else if visible.isEmpty && (!query.isEmpty || status != nil) {
                ContentUnavailableView {
                    Label {
                        Text("没有匹配的经典因子", bundle: bundle)
                    } icon: {
                        Image(systemName: "magnifyingglass")
                    }
                }
                .frame(maxHeight: .infinity)
            } else {
                List(selection: $selection) {
                    ForEach(ClassicFactor.Library.allCases) { library in
                        let group = visible.filter { $0.library == library }
                        if !group.isEmpty {
                            Section {
                                ForEach(group) { factor in
                                    row(factor).tag(factor.id)
                                }
                            } header: {
                                HStack {
                                    Text(verbatim: library.title)
                                    Spacer()
                                    switch library {
                                    case .alpha101: Text(verbatim: "WorldQuant")
                                    case .alpha158: Text(verbatim: "Qlib")
                                    case .alpha191: Text("国泰君安", bundle: bundle)
                                    }
                                }
                                .foregroundStyle(.secondary)
                            }
                        }
                    }
                }
                .listStyle(.sidebar)
                .scrollContentBackground(.hidden)
            }
        }
    }

    private var searchControls: some View {
        HStack(spacing: 4) {
            HStack(spacing: 6) {
                Image(systemName: "magnifyingglass")
                    .foregroundStyle(.secondary)
                    .accessibilityHidden(true)
                TextField(text: $query) { Text("搜索经典因子", bundle: bundle) }
                    .textFieldStyle(.plain)
                if !query.isEmpty {
                    Button { query = "" } label: {
                        Image(systemName: "xmark.circle.fill").foregroundStyle(.secondary)
                    }
                    .buttonStyle(.plain)
                    .accessibilityLabel(Text("清除搜索", bundle: bundle))
                }
            }
            .padding(6)
            .background(.fill.tertiary, in: RoundedRectangle(cornerRadius: 5))
#if DEBUG
            .layoutProbe("classic-sidebar-search")
#endif

            Menu {
                Picker(selection: $status) {
                    Text("全部", bundle: bundle).tag(ClassicFactor.Status?.none)
                    Text("支持试跑", bundle: bundle).tag(Optional(ClassicFactor.Status.supported))
                    Text("暂不支持", bundle: bundle).tag(Optional(ClassicFactor.Status.unsupported))
                } label: {
                    Text("按支持状态筛选", bundle: bundle)
                }
            } label: {
                Image(systemName: "line.3.horizontal.decrease")
                    .foregroundStyle(status == nil ? AnyShapeStyle(.secondary) : AnyShapeStyle(Color.accentColor))
                    .frame(width: 24, height: 24)
                    .contentShape(Rectangle())
            }
            .menuStyle(.borderlessButton)
            .menuIndicator(.hidden)
            .fixedSize()
            .accessibilityLabel(Text("按支持状态筛选", bundle: bundle))
#if DEBUG
            .layoutProbe("classic-sidebar-filter")
#endif
        }
        .padding(.leading, 14)
        .padding(.trailing, 5)
        .padding(.vertical, 8)
    }

    private func matches(_ factor: ClassicFactor) -> Bool {
        guard status == nil || status == factor.status else { return false }
        let term = query.trimmingCharacters(in: .whitespacesAndNewlines)
        return term.isEmpty || [factor.name, factor.id, factor.explanation.text(in: locale)]
            .contains { $0.localizedStandardContains(term) }
    }

    private func row(_ factor: ClassicFactor) -> some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline, spacing: 6) {
                Text(verbatim: factor.name).font(.body.weight(.medium)).lineLimit(1)
                Spacer(minLength: 4)
                if !factor.isSupported {
                    Text("暂不支持", bundle: bundle)
                        .font(.caption)
                        .padding(.horizontal, 5)
                        .padding(.vertical, 2)
                        .background(.fill.tertiary, in: RoundedRectangle(cornerRadius: 4))
                }
            }
            Text(verbatim: factor.id)
                .font(.caption.monospaced())
                .foregroundStyle(.secondary)
                .lineLimit(1)
            if let reason = factor.reason, !factor.isSupported {
                Text(verbatim: reason).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
        }
        .foregroundStyle(factor.isSupported ? .primary : .secondary)
        .padding(.vertical, 4)
        .help(factor.reason ?? factor.name)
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
        VStack(alignment: .leading, spacing: 10) {
            HStack(alignment: .firstTextBaseline, spacing: 8) {
                Text(verbatim: factor.name).font(.largeTitle.weight(.semibold))
                FactTag(text: factor.library.title)
                Spacer(minLength: 8)
                Text(verbatim: factor.id)
                    .font(.caption.monospaced())
                    .foregroundStyle(.secondary)
                    .lineLimit(1)
                    .truncationMode(.middle)
                Button(action: adopt) {
                    if adopted {
                        Text("已收入我的因子", bundle: bundle)
                    } else if adopting {
                        Text("正在收录…", bundle: bundle)
                    } else {
                        Text("收入我的因子", bundle: bundle)
                    }
                }
                .buttonStyle(.borderedProminent)
                .disabled(adopted || adopting || !factor.isSupported)
                .fixedSize()
            }
            Text(verbatim: factor.explanation.text(in: locale))
                .font(.callout)
                .foregroundStyle(.secondary)
            Text(verbatim: (factor.isSupported ? factor.expression : nil) ?? factor.formula)
                .font(.body.monospaced())
                .textSelection(.enabled)
                .padding(12)
                .frame(maxWidth: .infinity, alignment: .leading)
                .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 8))
            FlowLayout {
                ForEach(factor.fields, id: \.self) { field in
                    FactTag(text: field, mono: true, truncates: true)
                }
            }
            Text(verbatim: factor.citation)
                .font(.caption)
                .foregroundStyle(.secondary)
                .textSelection(.enabled)
            if !factor.isSupported {
                Label {
                    Text("暂不支持", bundle: bundle)
                } icon: {
                    Image(systemName: "exclamationmark.circle")
                }
                .foregroundStyle(.secondary)
                if let reason = factor.reason {
                    Text(verbatim: reason).foregroundStyle(.secondary).textSelection(.enabled)
                }
            }
            if let error {
                Label(error, systemImage: "exclamationmark.triangle")
                    .foregroundStyle(QB.statusError)
                    .textSelection(.enabled)
            }
        }
        .fixedSize(horizontal: false, vertical: true)
    }
}
