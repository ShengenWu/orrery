import AppKit
import SwiftUI
import UniformTypeIdentifiers

/// 数据 (`⌘4`): primary canvas for registered data sources and universes.
struct DataView: View {
    enum Selection: Hashable {
        case source(String)
        case universe(String)
    }

    static let barFields: Set<String> = ["open", "high", "low", "close", "volume", "vwap", "dividend", "amount", "split_ratio"]

    @EnvironmentObject var appState: AppState
    @State private var pendingDeletion: Selection?
    @State private var replacing: AlpacaStatus?
    @State private var cleanupID: String?
    @State private var deletionError: String?
    @State private var selection: Selection?
    @State private var report: ValidationReport?
    @State private var validatingId: String?

    private var sources: [SourceInfo] {
        appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
    }

    private var universes: [UniverseInfo] {
        appState.workspace?.universes ?? []
    }

    var body: some View {
        ResizableSidebar(.data) {
            sidebar
        } detail: {
            detailCanvas
        }
        .safeAreaInset(edge: .top, spacing: 0) {
            if let trust = appState.workspaceTrust, !trust.trusted {
                HStack {
                    if appState.isExternalEngine {
                        Text("在运行 qb 的终端执行 qb workspace trust")
                    } else {
                        Button("信任此工作区") { appState.openWorkspaceTrustSheet() }
                            .disabled(appState.isChangingTrust)
                    }
                    Spacer()
                }
                .padding(10)
                .background(.background)
            }
        }
        .confirmationDialog("确认删除？", isPresented: Binding(
            get: { pendingDeletion != nil },
            set: { if !$0 { pendingDeletion = nil } }
        ), titleVisibility: .visible, presenting: pendingDeletion) { target in
            Button("Delete", role: .destructive) {
                let generation = appState.workspaceGeneration
                Task { await delete(target, generation: generation) }
            }
            Button("取消", role: .cancel) {}
        } message: { target in
            switch target {
            case .source(let id): Text("删除数据源「\(id)」的注册信息？")
            case .universe(let id): Text("删除标的池「\(id)」？")
            }
        }
        .alert("删除失败", isPresented: Binding(
            get: { deletionError != nil },
            set: { if !$0 { deletionError = nil } }
        )) {
            if let id = cleanupID, let session = appState.alpaca {
                Button("重试清理钥匙串") {
                    Task {
                        do { try await session.clearKeys(id); cleanupID = nil }
                        catch { deletionError = AlpacaSession.Problem.cleanup.message(.main) }
                    }
                }
            }
        } message: { Text(verbatim: deletionError ?? "") }
        .onChange(of: appState.workspaceGeneration) { _, _ in
            pendingDeletion = nil
            deletionError = nil
            replacing = nil
            cleanupID = nil
        }
        .sheet(isPresented: Binding(
            get: { appState.dataCreateTab != nil },
            set: { if !$0 { appState.dataCreateTab = nil } }
        ), onDismiss: { replacing = nil }) {
            DataCreateSheet(
                tab: $appState.dataCreateTab, replacing: replacing,
                onClose: { appState.dataCreateTab = nil },
                onRegistered: { selection = $0 }
            )
        }
        .task {
            ensureSelection()
            await appState.loadSources()
            ensureSelection()
        }
        .onChange(of: sources.map(\.id)) { _, _ in ensureSelection() }
        .onChange(of: universes.count) { _, _ in ensureSelection() }
    }

    static func canDelete(_ universe: UniverseInfo) -> Bool {
        !(universe.kind == "all" && universe.source == nil && universe.id == universe.market.lowercased() + "_all")
    }

    private func delete(_ target: Selection, generation: UInt64) async {
        guard appState.workspaceGeneration == generation else { return }
        do {
            cleanupID = nil
            switch target {
            case .source(let id):
                if let session = appState.alpaca, session.hasSavedKeys(id) || session.jobs.contains(where: { $0.id == id }) {
                    do { try await session.delete(id) }
                    catch let problem as AlpacaSession.Problem {
                        guard appState.workspaceGeneration == generation else { return }
                        deletionError = problem.message(.main)
                        guard problem == .cleanup else { return }
                        cleanupID = id
                    }
                } else {
                    try await appState.client.deleteSource(id: id)
                }
            case .universe(let id):
                guard let universe = universes.first(where: { $0.id == id }), Self.canDelete(universe) else { return }
                try await appState.client.deleteUniverse(id: id)
            }
            guard appState.workspaceGeneration == generation else { return }
            await appState.refreshAll()
            await appState.loadSources()
            ensureSelection()
        } catch is CancellationError {
            return
        } catch {
            if appState.workspaceGeneration == generation { deletionError = error.localizedDescription }
        }
    }

    private func ensureSelection() {
        if let selection {
            switch selection {
            case .source(let id) where sources.contains(where: { $0.id == id }):
                return
            case .universe(let id) where universes.contains(where: { $0.id == id }):
                return
            default:
                break
            }
        }
        selection = defaultSelection
    }

    private var defaultSelection: Selection? {
        if let firstSource = sources.first { return .source(firstSource.id) }
        return universes.first.map { .universe($0.id) }
    }

    // MARK: - Left Sidebar

    private func controls(_ session: AlpacaSession, _ job: AlpacaStatus, source: SourceInfo? = nil) -> some View {
        AlpacaCard(session: session, job: job, bundle: .main, source: source,
                   primary: appState.workspace?.market("US")?.primarySource == job.id) {
            replacing = job
            appState.dataCreateTab = .source
        }
    }

    private var sidebar: some View {
        List(selection: $selection) {
            Section {
                if let session = appState.alpaca {
                    ForEach(session.jobs.filter { job in !sources.contains { $0.id == job.id } }) { job in
                        controls(session, job)
                            .padding(9)
                            .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
                    }
                }
                ForEach(sources) { s in
                    VStack(alignment: .leading) {
                        if let session = appState.alpaca, let job = session.jobs.first(where: { $0.id == s.id }) {
                            controls(session, job, source: s)
                        } else {
                            SourceRow(
                                source: s,
                                isPrimary: appState.workspace?.market(s.market)?.primarySource == s.id
                            )
                        }
                    }
                    .padding(9)
                    .background(.primary.opacity(0.04), in: RoundedRectangle(cornerRadius: 10))
                    .overlay(RoundedRectangle(cornerRadius: 10).strokeBorder(
                        selection == .source(s.id) ? Color.accentColor : .secondary.opacity(0.2)))
                    .contextMenu {
                        Button("删除…", role: .destructive) { pendingDeletion = .source(s.id) }
                    }
                    .tag(Selection.source(s.id))
                }
            } header: {
                HStack {
                    Text("数据源")
                    Spacer()
                    Button {
                        Task { await appState.reloadRegistry() }
                    } label: {
                        Image(systemName: "arrow.clockwise")
                    }
                    .buttonStyle(.borderless)
                    .help("重载注册表")
                    .accessibilityLabel("重载注册表")
                    .disabled(appState.isReloadingRegistry)
                }
            }

            Section("标的池") {
                ForEach(universes) { u in
                    UniverseRow(
                        universe: u,
                        isDefault: appState.workspace?.defaultUniverse == u.id
                    )
                    .contextMenu {
                        if Self.canDelete(u) {
                            Button("删除…", role: .destructive) { pendingDeletion = .universe(u.id) }
                        }
                    }
                    .tag(Selection.universe(u.id))
                }
            }
        }
        .listStyle(.sidebar)
        .scrollContentBackground(.hidden)
    }

    // MARK: - Right Detail Canvas

    @ViewBuilder
    private var detailCanvas: some View {
        ScrollView {
            switch selection ?? defaultSelection {
            case .source(let id):
                if let s = sources.first(where: { $0.id == id }) {
                    sourceDetail(s)
                        .padding(.horizontal, 32)
                        .padding(.vertical, 28)
                        .frame(maxWidth: 1040, alignment: .leading)
                        .frame(maxWidth: .infinity)
                }
            case .universe(let id):
                if let u = universes.first(where: { $0.id == id }) {
                    universeDetail(u)
                        .padding(.horizontal, 32)
                        .padding(.vertical, 28)
                        .frame(maxWidth: 1040, alignment: .leading)
                        .frame(maxWidth: .infinity)
                }
            case nil:
                ContentUnavailableView {
                    Label(sources.isEmpty ? String(localized: "尚未注册数据源") : String(localized: "选择一项数据资产"), systemImage: "internaldrive")
                } actions: {
                    Button("注册数据源") { appState.dataCreateTab = .source }
                }
                .padding(.top, 120)
            }
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity)
        .overlay(alignment: .topTrailing) {
            if appState.isLoadingSources || appState.isReloadingRegistry {
                ProgressView().controlSize(.small).padding(16)
            }
        }
    }

    // MARK: - Source Detail

    private func sourceDetail(_ s: SourceInfo) -> some View {
        let barFields = s.fields.filter { Self.barFields.contains($0) }
        let extraFields = s.fields.filter { !Self.barFields.contains($0) }
        let isPrimary = appState.workspace?.market(s.market)?.primarySource == s.id

        return VStack(alignment: .leading, spacing: 22) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    Text(verbatim: s.name)
                        .font(.largeTitle.weight(.semibold))
                        .textSelection(.enabled)
#if DEBUG
                        .layoutProbe("source-field-name")
#endif
                    if isPrimary {
                        Text("默认数据源")
                            .font(.callout.weight(.medium))
                            .foregroundStyle(Color.accentColor)
                            .padding(.horizontal, 9)
                            .padding(.vertical, 3)
                            .background(Color.accentColor.opacity(0.14), in: Capsule())
                    }
                    Spacer()
                    Button(validatingId == s.id ? String(localized: "校验中…") : String(localized: "重新校验")) {
                        Task { await validate(s.id) }
                    }
                    .disabled(validatingId != nil || !s.isActive)
                }

                FlowLayout {
                    sourceStatusBadge(s)
                    FactTag(text: s.market, truncates: true)
                    FactTag(text: s.frequency, truncates: true)
                    FactTag(text: s.adjustmentLabel, truncates: true)
                    FactTag(text: s.timezone, truncates: true)
                    FactTag(text: s.currency, truncates: true)
                    Text(verbatim: s.id)
                        .font(.callout.monospaced())
                        .foregroundStyle(.secondary)
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .help(s.id)
                        .textSelection(.enabled)
#if DEBUG
                        .layoutProbe("source-field-id")
#endif
                }
            }

            if !s.isActive {
                if !s.conflictingFields.isEmpty {
                    LabeledContent("冲突字段") {
                        Text(verbatim: s.conflictingFields.joined(separator: ", "))
                            .font(.callout.monospaced())
                            .textSelection(.enabled)
                    }
                }
                if let detail = s.statusDetail {
                    Text(detail).font(.callout).textSelection(.enabled)
                }
            }

            if let c = s.coverage {
                LazyVGrid(columns: [GridItem(.adaptive(minimum: 160), spacing: 10)], spacing: 10) {
                    MetricTile(label: String(localized: "覆盖标的"), value: "\(c.symbols.formatted())")
                    MetricTile(label: String(localized: "起始日期"), value: c.dateRange.first ?? "—")
                    MetricTile(label: String(localized: "最新日期"), value: c.dateRange.last ?? "—")
                    MetricTile(label: String(localized: "可用字段"), value: "\(s.fields.count)")
                }
            }

            if let err = s.error {
                Panel(title: String(localized: "读取错误")) {
                    Text(err)
                        .font(.callout.monospaced())
                        .foregroundStyle(QB.statusError)
                        .textSelection(.enabled)
                }
            }

            Panel(title: String(localized: "行情字段"), detail: barFields.isEmpty ? String(localized: "待探测") : String(localized: "\(barFields.count) 列")) {
                if barFields.isEmpty {
                    Text("—").foregroundStyle(.secondary)
                } else {
                    fieldGrid(barFields)
                }
            }

            if !extraFields.isEmpty {
                Panel(title: String(localized: "扩展字段"), detail: String(localized: "\(extraFields.count) 列（可在因子公式中直接引用）")) {
                    fieldGrid(extraFields)
                }
            }

            Panel(title: String(localized: "位置与适配器")) {
                Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 10) {
                    GridRow {
                        Text("数据路径").foregroundStyle(.secondary)
                        Text(verbatim: s.path).font(.callout.monospaced()).textSelection(.enabled)
                            .accessibilityIdentifier("source-detail-path")
#if DEBUG
                            .layoutProbe("source-field-path")
#endif
                    }
                    GridRow {
                        Text("适配器").foregroundStyle(.secondary)
                        Text(s.adapter == "standard" ? String(localized: "内置标准格式 (standard)") : s.adapter)
                            .font(.callout.monospaced())
                            .textSelection(.enabled)
#if DEBUG
                            .layoutProbe("source-field-adapter")
#endif
                    }
                    if let order = s.naturalOrder, !order.isEmpty {
                        GridRow {
                            Text("读取顺序").foregroundStyle(.secondary)
                            Text(order == "by_time" ? String(localized: "按时间截面分片 (by_time)") : String(localized: "按标的分片 (by_symbol)"))
                        }
                    }
                    if !s.memberships.isEmpty {
                        GridRow {
                            Text("时点成分表").foregroundStyle(.secondary)
                            Text(verbatim: s.memberships.joined(separator: ", ")).font(.callout.monospaced())
                        }
                    }
                }
            }

            if let r = report, r.sourceId == s.id {
                Panel(title: r.ok ? String(localized: "抽样校验通过") : String(localized: "抽样校验未通过"), detail: String(localized: "\(r.instruments) 个标的")) {
                    VStack(alignment: .leading, spacing: 8) {
                        ForEach(r.samples, id: \.self) { sample in
                            HStack {
                                Text(verbatim: sample.what).font(.callout.monospaced())
                                Spacer()
                                Text("\(sample.rows) 行（\(sample.millis) ms）")
                                    .font(.callout.monospacedDigit())
                                    .foregroundStyle(.secondary)
                            }
                        }
                        ForEach(r.errors, id: \.self) { e in
                            Label(e, systemImage: "xmark.circle")
                                .font(.callout)
                                .foregroundStyle(QB.statusError)
                                .textSelection(.enabled)
                        }
                        ForEach(r.warnings.prefix(10), id: \.self) { w in
                            Label(w, systemImage: "exclamationmark.triangle")
                                .font(.callout)
                                .foregroundStyle(QB.caution)
                                .textSelection(.enabled)
                        }
                    }
                }
            }
        }
    }

    private func fieldGrid(_ names: [String]) -> some View {
        LazyVGrid(columns: [GridItem(.adaptive(minimum: 110), spacing: 8)], alignment: .leading, spacing: 8) {
            ForEach(names, id: \.self) { f in
                Text(verbatim: f)
                    .font(.callout.monospaced())
                    .textSelection(.enabled)
#if DEBUG
                    .layoutProbe("source-field-\(f)")
#endif
                    .padding(.horizontal, 10)
                    .padding(.vertical, 5)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 7, style: .continuous))
            }
        }
    }

    @ViewBuilder
    private func sourceStatusBadge(_ s: SourceInfo) -> some View {
        let (color, text): (Color, String) = {
            if let label = s.status.disabledLabel { return (.secondary, label) }
            if s.error != nil { return (QB.statusError, String(localized: "无法读取")) }
            if s.coverage != nil { return (QB.statusOk, String(localized: "可用")) }
            return (.secondary, String(localized: "待检查"))
        }()
        HStack(spacing: 5) {
            Circle().fill(color).frame(width: 7, height: 7)
            Text(text)
        }
        .font(.callout)
        .foregroundStyle(.secondary)
        .padding(.horizontal, 9)
        .padding(.vertical, 3)
        .overlay(Capsule().strokeBorder(.separator))
    }

    // MARK: - Universe Detail

    private func universeDetail(_ u: UniverseInfo) -> some View {
        let isDefault = appState.workspace?.defaultUniverse == u.id

        return VStack(alignment: .leading, spacing: 22) {
            VStack(alignment: .leading, spacing: 10) {
                HStack(alignment: .firstTextBaseline, spacing: 10) {
                    Text(verbatim: u.name)
                        .font(.largeTitle.weight(.semibold))
                        .textSelection(.enabled)
                    if isDefault {
                        Text("默认标的池")
                            .font(.callout.weight(.medium))
                            .foregroundStyle(Color.accentColor)
                            .padding(.horizontal, 9)
                            .padding(.vertical, 3)
                            .background(Color.accentColor.opacity(0.14), in: Capsule())
                    }
                    Spacer()
                    Text(verbatim: u.id)
                        .font(.callout.monospaced())
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                }

                HStack(spacing: 8) {
                    FactTag(text: u.market)
                    FactTag(text: u.kindLabel)
                    if let src = u.source {
                        FactTag(text: appState.sourceName(src))
                    }
                }
            }

            if u.kind == "static" {
                Panel(title: String(localized: "固定成分标的"), detail: String(localized: "\(u.symbols.count) 只")) {
                    LazyVGrid(columns: [GridItem(.adaptive(minimum: 118), spacing: 8)], alignment: .leading, spacing: 8) {
                        ForEach(u.symbols, id: \.self) { sym in
                            Button {
                                appState.openInstrument(sym, sourceId: nil)
                            } label: {
                                HStack(spacing: 6) {
                                    Text(verbatim: sym)
                                        .font(.callout.monospaced().weight(.medium))
                                        .lineLimit(1)
                                    Spacer(minLength: 2)
                                    CandlestickGlyph(size: 12)
                                        .foregroundStyle(.tertiary)
                                }
                                .padding(.horizontal, 10)
                                .padding(.vertical, 6)
                                .background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                            }
                            .buttonStyle(.plain)
                        }
                    }
                }
            } else if u.kind == "membership" {
                Panel(title: String(localized: "时点动态成分")) {
                    Grid(alignment: .leading, horizontalSpacing: 16, verticalSpacing: 10) {
                        GridRow {
                            Text("成分数据源").foregroundStyle(.secondary)
                            if let src = u.source {
                                Button(appState.sourceName(src)) {
                                    selection = .source(src)
                                }
                                .buttonStyle(.link)
                            } else {
                                Text("市场默认数据源")
                            }
                        }
                        GridRow {
                            Text("成分表名").foregroundStyle(.secondary)
                            Text(verbatim: u.membership ?? u.id).font(.callout.monospaced())
                        }
                    }
                }
            } else {
                Panel(title: String(localized: "全市场动态覆盖")) {
                    if let src = u.source {
                        HStack {
                            Text("绑定数据源").foregroundStyle(.secondary)
                            Button(appState.sourceName(src)) {
                                selection = .source(src)
                            }
                            .buttonStyle(.link)
                        }
                    } else {
                        Text("每个交易日自动取当前数据源有行情的全部在市标的。")
                            .foregroundStyle(.secondary)
                    }
                }
            }
        }
    }

    private func validate(_ id: String) async {
        validatingId = id
        defer { validatingId = nil }
        do {
            report = try await appState.client.validateSource(id: id)
            await appState.loadSources()
        } catch {
            appState.statusBanner = error.localizedDescription
        }
    }
}

private struct SourceRow: View {
    let source: SourceInfo
    let isPrimary: Bool

    private var dotColor: Color {
        if !source.isActive { return .secondary.opacity(0.4) }
        if source.error != nil { return QB.statusError }
        if source.coverage != nil { return QB.statusOk }
        return .secondary.opacity(0.4)
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .center, spacing: 6) {
                Circle().fill(dotColor).frame(width: 7, height: 7)
                Text(verbatim: source.name)
                    .font(.body.weight(.medium))
                    .foregroundStyle(source.isActive ? .primary : .secondary)
                    .lineLimit(1)
                Spacer()
                if let label = source.status.disabledLabel {
                    Text(label).font(.caption).foregroundStyle(.secondary)
                } else if isPrimary {
                    Text("默认")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                        .padding(.horizontal, 6)
                        .padding(.vertical, 2)
                        .overlay(Capsule().strokeBorder(.separator))
                        .help("该市场的默认数据源：因子和策略未指定数据源时使用")
                }
            }
            HStack(spacing: 6) {
                Text(verbatim: source.market)
                Text(verbatim: source.frequency)
                    .foregroundStyle(.secondary)
                if let coverage = source.coverage {
                    Text("\(coverage.symbols) 只")
                        .foregroundStyle(.secondary)
                }
            }
            .font(.caption)
            .lineLimit(1)
        }
        .padding(.vertical, 3)
    }
}

private extension SourceStatus {
    var disabledLabel: String? {
        switch self {
        case .active: nil
        case .conflict: String(localized: "冲突")
        case .unavailable: String(localized: "不可用")
        }
    }
}

private struct UniverseRow: View {
    let universe: UniverseInfo
    let isDefault: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            HStack(alignment: .firstTextBaseline) {
                Text(verbatim: universe.name)
                    .font(.body.weight(.medium))
                    .lineLimit(1)
                Spacer()
                if isDefault {
                    Text("默认")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
            }
            HStack(spacing: 6) {
                Text(verbatim: universe.market)
                Text(universe.kind == "static" ? String(localized: "\(universe.symbols.count) 只") : universe.kindLabel)
                    .foregroundStyle(.secondary)
            }
            .font(.caption)
            .lineLimit(1)
        }
        .padding(.vertical, 3)
    }
}

struct DataCreateBoundsKey: PreferenceKey {
    enum Part: Hashable { case tab(DataCreateTab), actions(DataCreateTab) }

    static let defaultValue: [Part: Anchor<CGRect>] = [:]
    static func reduce(value: inout [Part: Anchor<CGRect>], nextValue: () -> [Part: Anchor<CGRect>]) {
        value.merge(nextValue()) { $1 }
    }
}

struct DataCreateSheet: View {
    @Binding private var tab: DataCreateTab?
    @State private var shownTab: DataCreateTab
    @State private var sourceAdvancedExpanded: Bool
    private let localFile: Bool
    private let replacing: AlpacaStatus?
    private let localizationBundle: Bundle
    private let onClose: () -> Void
    private let onRegistered: (DataView.Selection) -> Void
    @State private var isSaving = false

    init(tab: Binding<DataCreateTab?>, localizationBundle: Bundle = .main, sourceAdvancedExpanded: Bool = false,
         replacing: AlpacaStatus? = nil, localFile: Bool = false,
         onClose: @escaping () -> Void, onRegistered: @escaping (DataView.Selection) -> Void = { _ in }) {
        self.localFile = localFile
        self.replacing = replacing
        _tab = tab
        _shownTab = State(initialValue: tab.wrappedValue ?? .source)
        _sourceAdvancedExpanded = State(initialValue: sourceAdvancedExpanded)
        self.localizationBundle = localizationBundle
        self.onClose = onClose
        self.onRegistered = onRegistered
    }

    var body: some View {
        VStack(spacing: 0) {
            HStack(spacing: 8) {
                tabButton(.source, title: Text("数据源", bundle: localizationBundle), icon: "internaldrive")
                tabButton(.universe, title: Text("标的池", bundle: localizationBundle), icon: "list.bullet.rectangle")
            }
            .padding(.vertical, 12)
            .disabled(isSaving)

            Divider()

            ZStack {
                formPage(.source) {
                    RegisterSourceSheet(replacing: replacing, local: localFile, isSaving: $isSaving,
                                        showsAdvanced: $sourceAdvancedExpanded, isActive: shownTab == .source,
                                        localizationBundle: localizationBundle, onClose: onClose) {
                        onRegistered(.source($0))
                    }
                }
                formPage(.universe) {
                    RegisterUniverseSheet(isSaving: $isSaving, isActive: shownTab == .universe,
                                          localizationBundle: localizationBundle, onClose: onClose) {
                        onRegistered(.universe($0))
                    }
                }
            }
        }
        .frame(width: 560, height: 660)
        .onChange(of: tab) { _, value in
            if let value { shownTab = value }
        }
    }

    private func tabButton(_ option: DataCreateTab, title: Text, icon: String) -> some View {
        Button { tab = option } label: {
            Label { title } icon: { Image(systemName: icon) }
                .font(.system(size: 13))
                .fixedSize()
                .padding(.horizontal, 12)
                .padding(.vertical, 7)
                .background(shownTab == option ? Color.accentColor.opacity(0.15) : Color.clear,
                            in: RoundedRectangle(cornerRadius: 8))
                .contentShape(RoundedRectangle(cornerRadius: 8))
        }
        .buttonStyle(.plain)
        .accessibilityAddTraits(shownTab == option ? .isSelected : [])
        .anchorPreference(key: DataCreateBoundsKey.self, value: .bounds) { [.tab(option): $0] }
    }

    private func formPage(_ option: DataCreateTab, @ViewBuilder content: () -> some View) -> some View {
        let isActive = shownTab == option
        return content()
            .opacity(isActive ? 1 : 0)
            .allowsHitTesting(isActive)
            .disabled(!isActive)
            .accessibilityHidden(!isActive)
    }
}

private struct DataCreateForm<Fields: View>: View {
    let tab: DataCreateTab
    let isActive: Bool
    let canSave: Bool
    let localizationBundle: Bundle
    let saveTitle: Text
    let onClose: () -> Void
    let save: () async -> Void
    @ViewBuilder let fields: () -> Fields

    var body: some View {
        VStack(spacing: 14) {
            ScrollView {
                VStack(alignment: .leading, spacing: 14, content: fields)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .padding(20)
            }
            .scrollBounceBehavior(.basedOnSize)

            HStack {
                Button(action: onClose) { Text("取消", bundle: localizationBundle) }
                    .keyboardShortcut(isActive ? .cancelAction : nil)
                Button { Task { await save() } } label: { saveTitle }
                    .keyboardShortcut(isActive ? .defaultAction : nil)
                    .disabled(!canSave)
            }
            .fixedSize(horizontal: true, vertical: false)
            .anchorPreference(key: DataCreateBoundsKey.self, value: .bounds) { isActive ? [.actions(tab): $0] : [:] }
            .frame(maxWidth: .infinity, alignment: .trailing)
            .padding([.horizontal, .bottom], 20)
        }
    }
}

enum SourceFileDrop {
    static func url(_ item: NSSecureCoding?) -> URL? {
        let url = (item as? URL) ?? (item as? Data).flatMap { URL(dataRepresentation: $0, relativeTo: nil) }
        return url?.isFileURL == true ? url : nil
    }
}

/// Register a source: path + market + frequency facts, then the engine checks a sample before keeping it.
private struct RegisterSourceSheet: View {
    let replacing: AlpacaStatus?
    @State var local: Bool
    @State private var draft = AlpacaDraft()
    @EnvironmentObject var appState: AppState
    @Binding var isSaving: Bool
    @Binding var showsAdvanced: Bool
    let isActive: Bool
    let localizationBundle: Bundle
    let onClose: () -> Void
    let onRegistered: (String) -> Void

    @State private var id = ""
    @State private var name = ""
    @State private var path = ""
    @State private var market = "US"
    struct FrequencyChoice {
        let id: String
        let title: (Bundle) -> String
    }
    static let frequencyChoices: [FrequencyChoice] = [
        .init(id: "1d", title: { String(localized: "日线 (1d)", bundle: $0) }),
        .init(id: "1h", title: { String(localized: "1 小时 (1h)", bundle: $0) }),
        .init(id: "5m", title: { String(localized: "5 分钟 (5m)", bundle: $0) }),
        .init(id: "1m", title: { String(localized: "1 分钟 (1m)", bundle: $0) })
    ]
    @State private var frequency = "1d"
    @State private var timezone = "America/New_York"
    @State private var currency = "USD"
    @State private var adjustment = "split"
    @State private var adapterKind = AdapterKind.standard
    @State private var layout = "per_symbol"
    @State private var adapterPath = ""
    @State private var report: ValidationReport?
    @State private var errorMsg: String?
    @State private var wizard = ProbeWizard()
    @State private var probeTask: Task<Void, Never>?
    @State private var standardReport: ValidationReport?
    @State private var standardError: String?
    @FocusState private var focusedField: Field?

    private enum Field { case id, name, path, timezone, currency, adapterPath }

    enum AdapterKind: String, CaseIterable, Identifiable {
        case standard = "已是标准格式"
        case custom = "自定义适配器"

        func label(in bundle: Bundle) -> String {
            switch self {
            case .standard: return String(localized: "已是标准格式", bundle: bundle)
            case .custom: return String(localized: "自定义适配器", bundle: bundle)
            }
        }
        var id: String { rawValue }
    }

    private var canRegister: Bool {
        if showsAdvanced { return canSaveAdvanced }
        if local { return wizard.registrationBody != nil }
        return draft.keys.valid && appState.alpaca?.managed == true
    }

    var body: some View {
        DataCreateForm(
            tab: .source, isActive: isActive,
            canSave: !isSaving && canRegister,
            localizationBundle: localizationBundle,
            saveTitle: saveTitle,
            onClose: onClose, save: showsAdvanced ? saveAdvanced : (local ? saveStandard : saveAlpaca)
        ) {
            SourceChoices(local: $local, bundle: localizationBundle)
                .disabled(isSaving)
                .onChange(of: local) { _, _ in showsAdvanced = false; draft.clear() }
            if local {
                DataProbePanel(state: wizard.state, form: $wizard.form, bundle: localizationBundle,
                               choose: chooseProbePath, drop: dropProbePath)
                    .disabled(isSaving)
                if !showsAdvanced { registrationFeedback(standardReport, standardError) }
            } else if !showsAdvanced {
                AlpacaFields(draft: $draft, session: appState.alpaca, replacing: replacing, bundle: localizationBundle)
                    .disabled(isSaving)
            }

            DisclosureGroup(isExpanded: $showsAdvanced) {
                VStack(alignment: .leading, spacing: 14) {
                    advancedFields
                    registrationFeedback(report, errorMsg)
                }
                .padding(.top, 10)
            } label: {
                Text("高级：自定义脚本适配器", bundle: localizationBundle)
            }
            .disabled(isSaving)
        }
        .onChange(of: isActive) { _, active in
            if !active { focusedField = nil; draft.clear() }
        }
        .onAppear {
            if let replacing {
                draft.scope = replacing.settings.scope
                draft.frequency = replacing.settings.frequency
                draft.auto = appState.alpaca?.automatic.contains(replacing.id) == true
            }
        }
        .onDisappear {
            draft.clear()
            probeTask?.cancel()
            wizard = ProbeWizard()
        }
    }

    private var canSaveAdvanced: Bool {
        !id.isEmpty && !path.isEmpty && (adapterKind == .standard || !adapterPath.isEmpty)
    }

    private var saveTitle: Text {
        if isSaving { return Text("检查中…", bundle: localizationBundle) }
        if showsAdvanced { return Text("检查并注册", bundle: localizationBundle) }
        if !local { return Text("拉取并注册数据源", bundle: localizationBundle) }
        return Text("确认注册数据源", bundle: localizationBundle)
    }

    private var advancedFields: some View {
        Form {
            TextField(String(localized: "ID", bundle: localizationBundle), text: $id,
                      prompt: Text("例如 tushare_cn_daily", bundle: localizationBundle))
                .focused($focusedField, equals: .id)
            TextField(String(localized: "名称", bundle: localizationBundle), text: $name,
                      prompt: Text("例如 Tushare A 股日线", bundle: localizationBundle))
                .focused($focusedField, equals: .name)
            HStack {
                TextField(String(localized: "数据位置", bundle: localizationBundle), text: $path,
                          prompt: Text("文件夹或文件的绝对路径", bundle: localizationBundle))
                    .focused($focusedField, equals: .path)
                Button { if let p = pick(directory: true) { path = p } } label: {
                    Text("选择…", bundle: localizationBundle)
                }
            }
            Picker(String(localized: "市场", bundle: localizationBundle), selection: $market) {
                ForEach(ProbeRegistrationForm.markets, id: \.self) { Text(verbatim: $0).tag($0) }
            }
            .onChange(of: market) { _, m in
                if let d = ProbeRegistrationForm.marketDefaults[m] { timezone = d.0; currency = d.1 }
            }
            Picker(String(localized: "频率", bundle: localizationBundle), selection: $frequency) {
                ForEach(Self.frequencyChoices, id: \.id) { choice in
                    Text(verbatim: choice.title(localizationBundle)).tag(choice.id)
                }
            }
            .accessibilityIdentifier("source-frequency")
#if DEBUG
            .layoutProbe("source-frequency", titles: Self.frequencyChoices.map { $0.title(localizationBundle) }, selected: frequency)
#endif
            TextField(String(localized: "时区", bundle: localizationBundle), text: $timezone)
                .focused($focusedField, equals: .timezone)
            TextField(String(localized: "币种", bundle: localizationBundle), text: $currency)
                .focused($focusedField, equals: .currency)
            Picker(String(localized: "复权口径", bundle: localizationBundle), selection: $adjustment) {
                Text("不复权", bundle: localizationBundle).tag("raw")
                Text("拆股调整", bundle: localizationBundle).tag("split")
                Text("全收益（含分红再投）", bundle: localizationBundle).tag("total_return")
            }
            Picker(String(localized: "格式", bundle: localizationBundle), selection: $adapterKind) {
                ForEach(AdapterKind.allCases) { Text($0.label(in: localizationBundle)).tag($0) }
            }
            .pickerStyle(.segmented)
            if adapterKind == .standard {
                Picker(String(localized: "文件组织", bundle: localizationBundle), selection: $layout) {
                    Text("每个标的一个文件", bundle: localizationBundle).tag("per_symbol")
                    Text("一张长表（含 symbol 列）", bundle: localizationBundle).tag("long")
                }
            } else {
                HStack {
                    TextField(String(localized: "适配器", bundle: localizationBundle), text: $adapterPath,
                              prompt: Text("适配器 Rust 工程目录或可执行文件", bundle: localizationBundle))
                        .focused($focusedField, equals: .adapterPath)
                    Button { if let p = pick(directory: true) { adapterPath = p } } label: {
                        Text("选择…", bundle: localizationBundle)
                    }
                }
            }
        }
        .formStyle(.columns)
    }

    @ViewBuilder
    private func registrationFeedback(_ report: ValidationReport?, _ errorMsg: String?) -> some View {
        if let report, !report.ok {
            VStack(alignment: .leading, spacing: 4) {
                Text("检查未通过，未注册：", bundle: localizationBundle).font(.callout.weight(.medium))
                ForEach(report.errors.prefix(6), id: \.self) { error in
                    Text(verbatim: "• \(error)").font(.callout).foregroundStyle(QB.statusError).textSelection(.enabled)
                }
            }
        }
        if let errorMsg {
            Text(errorMsg).font(.callout).foregroundStyle(QB.statusError).textSelection(.enabled)
        }
    }

    private func pick(directory: Bool, contentTypes: [UTType] = []) -> String? {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = directory
        panel.canChooseFiles = true
        panel.allowsMultipleSelection = false
        panel.allowedContentTypes = contentTypes
        return panel.runModal() == .OK ? panel.url?.path : nil
    }

    private func chooseProbePath() {
        guard isActive, !isSaving,
              let path = pick(directory: true, contentTypes: ["csv", "parquet"].compactMap { UTType(filenameExtension: $0) })
        else { return }
        let token = beginProbe()
        probe(path, token: token, generation: appState.workspaceGeneration)
    }

    private func dropProbePath(_ providers: [NSItemProvider]) -> Bool {
        guard isActive, !isSaving else { return false }
        let token = beginProbe()
        guard providers.count == 1, let provider = providers.first else {
            wizard.finish(token, with: .failure(ProbeRequestError(code: "drop_requires_one", message: "")))
            return false
        }
        let generation = appState.workspaceGeneration
        provider.loadItem(forTypeIdentifier: UTType.fileURL.identifier, options: nil) { item, _ in
            let url = SourceFileDrop.url(item)
            Task { @MainActor in
                guard wizard.isCurrent(token), appState.isCurrentGeneration(generation) else { return }
                guard let url else {
                    wizard.finish(token, with: .failure(ProbeRequestError(code: "drop_unreadable", message: "")))
                    return
                }
                probe(url.path, token: token, generation: generation)
            }
        }
        return true
    }

    private func beginProbe() -> UUID {
        probeTask?.cancel()
        showsAdvanced = false
        standardReport = nil
        standardError = nil
        return wizard.begin()
    }

    private func probe(_ path: String, token: UUID, generation: UInt64) {
        probeTask = Task {
            guard wizard.isCurrent(token), appState.isCurrentGeneration(generation), !Task.isCancelled else { return }
            let result: Result<ProbeResult, ProbeRequestError>
            do {
                result = .success(try await appState.client.probeSource(path: path))
            } catch {
                result = .failure(error as? ProbeRequestError ?? ProbeRequestError(code: "probe_failed", message: ""))
            }
            guard !Task.isCancelled, appState.isCurrentGeneration(generation) else { return }
            wizard.finish(token, with: result)
        }
    }

    private func saveAlpaca() async {
        guard let session = appState.alpaca, !isSaving else { return }
        isSaving = true
        defer { isSaving = false }
        let settings = replacing?.settings ?? AlpacaSettings.make(scope: draft.scope, frequency: draft.frequency)
        let source = replacing?.id ?? "alpaca_\(settings.scope)_\(settings.frequency)_\(UUID().uuidString.prefix(8))"
        let keys = draft.keys
        draft.clear()
        do {
            try await session.register(id: source, keys: keys, settings: settings, auto: draft.auto)
            guard session === appState.alpaca else { return }
            onRegistered(source)
            onClose()
        } catch {
            draft.problem = (error as? AlpacaSession.Problem) ?? .control
        }
    }

    private func saveStandard() async {
        guard !showsAdvanced else { return }
        await wizard.register { await save($0, standard: true) }
    }

    private func saveAdvanced() async {
        guard showsAdvanced, canSaveAdvanced else { return }
        let trimmedId = id.trimmingCharacters(in: .whitespaces)
        var body = [
            "id": trimmedId,
            "name": name.isEmpty ? trimmedId : name,
            "market": market,
            "frequency": frequency,
            "timezone": timezone,
            "currency": currency,
            "adjustment": adjustment,
            "path": path,
            "adapter": adapterKind == .standard ? "standard" : adapterPath,
        ]
        if adapterKind == .standard { body["layout"] = layout }
        await save(body, standard: false)
    }

    private func save(_ body: [String: String], standard: Bool) async {
        guard isActive, !isSaving, let id = body["id"], let name = body["name"] else { return }
        isSaving = true
        defer { isSaving = false }
        let generation = appState.workspaceGeneration
        do {
            let r = try await appState.client.registerSource(body)
            guard appState.isCurrentGeneration(generation) else { return }
            if standard {
                standardReport = r
                standardError = nil
            } else {
                report = r
                errorMsg = nil
            }
            if r.ok {
                appState.factorDataDidChange()
                await appState.refreshAll()
                guard appState.isCurrentGeneration(generation) else { return }
                await appState.loadSources()
                guard appState.isCurrentGeneration(generation) else { return }
                onRegistered(id)
                appState.statusBanner = String(localized: "已注册数据源 \(name)（\(r.instruments) 个标的）")
                onClose()
            }
        } catch {
            guard appState.isCurrentGeneration(generation) else { return }
            if standard { standardError = error.localizedDescription }
            else { errorMsg = error.localizedDescription }
        }
    }
}

/// Create or update a universe (`static` symbol list, `membership` PIT table, or `all` instruments of a source).
private struct RegisterUniverseSheet: View {
    @EnvironmentObject var appState: AppState
    @Binding var isSaving: Bool
    let isActive: Bool
    let localizationBundle: Bundle
    let onClose: () -> Void
    let onRegistered: (String) -> Void

    @State private var id = ""
    @State private var name = ""
    @State private var market = "US"
    @State private var kind = "static"
    @State private var symbolsText = "US:SPY, US:QQQ, US:TLT"
    @State private var sourceId: String = ""
    @State private var membershipName = ""
    @State private var errorMsg: String?
    @FocusState private var focusedField: Field?

    private enum Field { case id, name, symbols, membership }

    private var marketSources: [SourceInfo] {
        let all = appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
        return all.filter { $0.isActive && $0.market == market }
    }

    var body: some View {
        DataCreateForm(
            tab: .universe, isActive: isActive,
            canSave: !isSaving && !id.trimmingCharacters(in: .whitespaces).isEmpty && (kind == "static" || !sourceId.isEmpty),
            localizationBundle: localizationBundle,
            saveTitle: isSaving ? Text("保存中…", bundle: localizationBundle) : Text("创建标的池", bundle: localizationBundle),
            onClose: onClose, save: save
        ) {
            Form {
                TextField(String(localized: "ID", bundle: localizationBundle), text: $id,
                          prompt: Text("例如 us_tech_core", bundle: localizationBundle))
                    .focused($focusedField, equals: .id)
                TextField(String(localized: "名称", bundle: localizationBundle), text: $name,
                          prompt: Text("例如 美股核心科技池", bundle: localizationBundle))
                    .focused($focusedField, equals: .name)
                Picker(String(localized: "市场", bundle: localizationBundle), selection: $market) {
                    ForEach(["US", "CN", "HK", "CRYPTO"], id: \.self) { Text(verbatim: $0).tag($0) }
                }
                .onChange(of: market) { _, _ in
                    sourceId = marketSources.first?.id ?? ""
                }
                Picker(String(localized: "类型", bundle: localizationBundle), selection: $kind) {
                    Text("固定列表", bundle: localizationBundle).tag("static")
                    Text("时点成分", bundle: localizationBundle).tag("membership")
                    Text("数据源全部标的", bundle: localizationBundle).tag("all")
                }
                .pickerStyle(.segmented)

                if kind == "static" {
                    TextField(String(localized: "标的列表", bundle: localizationBundle), text: $symbolsText,
                              prompt: Text("逗号或空格分隔，如 US:AAPL, US:MSFT", bundle: localizationBundle))
                        .font(.body.monospaced())
                        .focused($focusedField, equals: .symbols)
                } else {
                    Picker(String(localized: "数据源", bundle: localizationBundle), selection: $sourceId) {
                        ForEach(marketSources) { s in
                            Text(verbatim: s.name).tag(s.id)
                        }
                    }
                    if kind == "membership" {
                        TextField(String(localized: "成分表名", bundle: localizationBundle), text: $membershipName,
                                  prompt: Text("例如 sp500", bundle: localizationBundle))
                            .font(.body.monospaced())
                            .focused($focusedField, equals: .membership)
                    }
                }
            }
            .formStyle(.columns)

            if let errorMsg {
                Text(errorMsg).font(.callout).foregroundStyle(QB.statusError).textSelection(.enabled)
            }
        }
        .onChange(of: isActive, initial: true) { _, active in
            if active {
                if sourceId.isEmpty { sourceId = marketSources.first?.id ?? "" }
            } else {
                focusedField = nil
            }
        }
    }

    private func save() async {
        guard isActive, !isSaving else { return }
        isSaving = true
        defer { isSaving = false }
        let trimmedId = id.trimmingCharacters(in: .whitespaces)
        var body: [String: Any] = [
            "id": trimmedId,
            "name": name.isEmpty ? trimmedId : name,
            "market": market,
            "type": kind,
        ]
        if kind == "static" {
            let parsed = symbolsText
                .split(whereSeparator: { $0 == "," || $0.isWhitespace })
                .map { raw -> String in
                    let s = String(raw).trimmingCharacters(in: .whitespaces)
                    return s.contains(":") ? s.uppercased() : "\(market):\(s.uppercased())"
                }
                .filter { !$0.isEmpty }
            if parsed.isEmpty {
                errorMsg = String(localized: "请至少填写一个标的代码")
                return
            }
            body["symbols"] = parsed
        } else {
            body["source"] = sourceId
            if kind == "membership", !membershipName.trimmingCharacters(in: .whitespaces).isEmpty {
                body["membership"] = membershipName.trimmingCharacters(in: .whitespaces)
            }
        }

        let generation = appState.workspaceGeneration
        do {
            let info = try await appState.client.registerUniverse(body)
            guard appState.isCurrentGeneration(generation) else { return }
            appState.factorDataDidChange()
            await appState.refreshAll()
            guard appState.isCurrentGeneration(generation) else { return }
            onRegistered(info.id)
            appState.statusBanner = String(localized: "已创建标的池 \(info.name)")
            onClose()
        } catch {
            errorMsg = error.localizedDescription
        }
    }
}
