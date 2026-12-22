import AppKit
import SwiftUI

/// 数据 (`⌘4`): primary canvas for registered data sources and universes.
struct DataView: View {
    enum Selection: Hashable {
        case source(String)
        case universe(String)
    }

    static let barFields: Set<String> = ["open", "high", "low", "close", "volume", "vwap", "dividend", "amount", "split_ratio"]

    @EnvironmentObject var appState: AppState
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
        .sheet(isPresented: $appState.showRegisterSource) {
            RegisterSourceSheet(isPresented: $appState.showRegisterSource) { newId in
                selection = .source(newId)
            }
        }
        .sheet(isPresented: $appState.showRegisterUniverse) {
            RegisterUniverseSheet(isPresented: $appState.showRegisterUniverse) { newId in
                selection = .universe(newId)
            }
        }
        .task {
            ensureSelection()
            await appState.loadSources()
            ensureSelection()
        }
        .onChange(of: sources.map(\.id)) { _, _ in ensureSelection() }
        .onChange(of: universes.count) { _, _ in ensureSelection() }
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

    private var sidebar: some View {
        List(selection: $selection) {
            Section {
                ForEach(sources) { s in
                    SourceRow(
                        source: s,
                        isPrimary: appState.workspace?.market(s.market)?.primarySource == s.id
                    )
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
                    Button("注册数据源") { appState.showRegisterSource = true }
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
                    }
                    GridRow {
                        Text("适配器").foregroundStyle(.secondary)
                        Text(s.adapter == "standard" ? String(localized: "内置标准格式 (standard)") : s.adapter)
                            .font(.callout.monospaced())
                            .textSelection(.enabled)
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

/// Register a source: path + market + frequency facts, then the engine checks a sample before keeping it.
private struct RegisterSourceSheet: View {
    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool
    var onRegistered: (String) -> Void = { _ in }

    @State private var id = ""
    @State private var name = ""
    @State private var path = ""
    @State private var market = "US"
    @State private var frequency = "1d"
    @State private var timezone = "America/New_York"
    @State private var currency = "USD"
    @State private var adjustment = "split"
    @State private var adapterKind = AdapterKind.standard
    @State private var layout = "per_symbol"
    @State private var adapterPath = ""
    @State private var report: ValidationReport?
    @State private var errorMsg: String?
    @State private var isSaving = false

    enum AdapterKind: String, CaseIterable, Identifiable {
        case standard = "已是标准格式"
        case custom = "自定义适配器"

        var label: String {
            switch self {
            case .standard: return String(localized: "已是标准格式")
            case .custom: return String(localized: "自定义适配器")
            }
        }
        var id: String { rawValue }
    }

    private static let marketDefaults: [String: (String, String)] = [
        "US": ("America/New_York", "USD"),
        "CN": ("Asia/Shanghai", "CNY"),
        "HK": ("Asia/Hong_Kong", "HKD"),
        "CRYPTO": ("UTC", "USDT"),
    ]

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("注册数据源").font(.title3.weight(.semibold))

            Form {
                TextField("ID", text: $id, prompt: Text("例如 tushare_cn_daily"))
                TextField("名称", text: $name, prompt: Text("例如 Tushare A 股日线"))
                HStack {
                    TextField("数据位置", text: $path, prompt: Text("文件夹或文件的绝对路径"))
                    Button("选择…") { if let p = pick(directory: true) { path = p } }
                }
                Picker("市场", selection: $market) {
                    ForEach(["US", "CN", "HK", "CRYPTO"], id: \.self) { Text(verbatim: $0).tag($0) }
                }
                .onChange(of: market) { _, m in
                    if let d = Self.marketDefaults[m] { timezone = d.0; currency = d.1 }
                }
                Picker("频率", selection: $frequency) {
                    Text("日线 (1d)").tag("1d")
                    Text("1 小时 (1h)").tag("1h")
                    Text("5 分钟 (5m)").tag("5m")
                    Text("1 分钟 (1m)").tag("1m")
                }
                TextField("时区", text: $timezone)
                TextField("币种", text: $currency)
                Picker("复权口径", selection: $adjustment) {
                    Text("不复权").tag("raw")
                    Text("拆股调整").tag("split")
                    Text("全收益（含分红再投）").tag("total_return")
                }
                Picker("格式", selection: $adapterKind) {
                    ForEach(AdapterKind.allCases) { Text($0.label).tag($0) }
                }
                .pickerStyle(.segmented)
                if adapterKind == .standard {
                    Picker("文件组织", selection: $layout) {
                        Text("每个标的一个文件").tag("per_symbol")
                        Text("一张长表（含 symbol 列）").tag("long")
                    }
                } else {
                    HStack {
                        TextField("适配器", text: $adapterPath, prompt: Text("适配器 Rust 工程目录或可执行文件"))
                        Button("选择…") { if let p = pick(directory: true) { adapterPath = p } }
                    }
                }
            }
            .formStyle(.columns)

            if let r = report, !r.ok {
                VStack(alignment: .leading, spacing: 4) {
                    Text("检查未通过，未注册：").font(.callout.weight(.medium))
                    ForEach(r.errors.prefix(6), id: \.self) { e in
                        Text(verbatim: "• \(e)").font(.callout).foregroundStyle(QB.statusError).textSelection(.enabled)
                    }
                }
            }
            if let errorMsg {
                Text(errorMsg).font(.callout).foregroundStyle(QB.statusError).textSelection(.enabled)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }.keyboardShortcut(.cancelAction)
                Button(isSaving ? String(localized: "检查中…") : String(localized: "检查并注册")) { Task { await save() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(isSaving || id.isEmpty || path.isEmpty || (adapterKind == .custom && adapterPath.isEmpty))
            }
        }
        .padding(20)
        .frame(width: 560)
    }

    private func pick(directory: Bool) -> String? {
        let panel = NSOpenPanel()
        panel.canChooseDirectories = directory
        panel.canChooseFiles = true
        panel.allowsMultipleSelection = false
        return panel.runModal() == .OK ? panel.url?.path : nil
    }

    private func save() async {
        isSaving = true
        defer { isSaving = false }
        let trimmedId = id.trimmingCharacters(in: .whitespaces)
        var body: [String: Any] = [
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
        let generation = appState.workspaceGeneration
        do {
            let r = try await appState.client.registerSource(body)
            guard appState.isCurrentGeneration(generation) else { return }
            report = r
            errorMsg = nil
            if r.ok {
                appState.factorDataDidChange()
                await appState.refreshAll()
                guard appState.isCurrentGeneration(generation) else { return }
                await appState.loadSources()
                guard appState.isCurrentGeneration(generation) else { return }
                onRegistered(trimmedId)
                appState.statusBanner = String(localized: "已注册数据源 \(name.isEmpty ? trimmedId : name)（\(r.instruments) 个标的）")
                isPresented = false
            }
        } catch {
            errorMsg = error.localizedDescription
        }
    }
}

/// Create or update a universe (`static` symbol list, `membership` PIT table, or `all` instruments of a source).
private struct RegisterUniverseSheet: View {
    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool
    var onRegistered: (String) -> Void = { _ in }

    @State private var id = ""
    @State private var name = ""
    @State private var market = "US"
    @State private var kind = "static"
    @State private var symbolsText = "US:SPY, US:QQQ, US:TLT"
    @State private var sourceId: String = ""
    @State private var membershipName = ""
    @State private var errorMsg: String?
    @State private var isSaving = false

    private var marketSources: [SourceInfo] {
        let all = appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
        return all.filter { $0.isActive && $0.market == market }
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            Text("新建标的池").font(.title3.weight(.semibold))

            Form {
                TextField("ID", text: $id, prompt: Text("例如 us_tech_core"))
                TextField("名称", text: $name, prompt: Text("例如 美股核心科技池"))
                Picker("市场", selection: $market) {
                    ForEach(["US", "CN", "HK", "CRYPTO"], id: \.self) { Text(verbatim: $0).tag($0) }
                }
                .onChange(of: market) { _, _ in
                    sourceId = marketSources.first?.id ?? ""
                }
                Picker("类型", selection: $kind) {
                    Text("固定列表").tag("static")
                    Text("时点成分").tag("membership")
                    Text("数据源全部标的").tag("all")
                }
                .pickerStyle(.segmented)

                if kind == "static" {
                    TextField("标的列表", text: $symbolsText, prompt: Text("逗号或空格分隔，如 US:AAPL, US:MSFT"))
                        .font(.body.monospaced())
                } else {
                    Picker("数据源", selection: $sourceId) {
                        ForEach(marketSources) { s in
                            Text(verbatim: s.name).tag(s.id)
                        }
                    }
                    if kind == "membership" {
                        TextField("成分表名", text: $membershipName, prompt: Text("例如 sp500"))
                            .font(.body.monospaced())
                    }
                }
            }
            .formStyle(.columns)

            if let errorMsg {
                Text(errorMsg).font(.callout).foregroundStyle(QB.statusError).textSelection(.enabled)
            }

            HStack {
                Spacer()
                Button("取消") { isPresented = false }.keyboardShortcut(.cancelAction)
                Button(isSaving ? String(localized: "保存中…") : String(localized: "创建标的池")) { Task { await save() } }
                    .keyboardShortcut(.defaultAction)
                    .disabled(isSaving || id.trimmingCharacters(in: .whitespaces).isEmpty || (kind != "static" && sourceId.isEmpty))
            }
        }
        .padding(20)
        .frame(width: 520)
        .onAppear {
            if sourceId.isEmpty { sourceId = marketSources.first?.id ?? "" }
        }
    }

    private func save() async {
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
            isPresented = false
        } catch {
            errorMsg = error.localizedDescription
        }
    }
}
