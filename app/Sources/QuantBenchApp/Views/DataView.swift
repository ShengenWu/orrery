import AppKit
import SwiftUI

/// 数据: what is registered (sources, universes), whether it reads correctly, and how to add more.
struct DataView: View {
    @EnvironmentObject var appState: AppState
    @State private var selectedSourceId: String?
    @State private var report: ValidationReport?
    @State private var isValidating = false
    @State private var showRegister = false

    private var sources: [SourceInfo] {
        appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
    }

    var body: some View {
        VStack(spacing: 0) {
            VStack(alignment: .leading, spacing: 0) {
                header("数据源", detail: "原始数据原地读取，由适配器实时转换为标准格式")
                Table(sources, selection: $selectedSourceId) {
                    TableColumn("名称") { s in
                        VStack(alignment: .leading, spacing: 2) {
                            HStack(spacing: 6) {
                                Text(s.name)
                                if appState.primarySource(forMarket: s.market) == s.id {
                                    Text("主数据源").font(.caption).foregroundStyle(.secondary)
                                }
                            }
                            Text(s.id).font(.caption.monospaced()).foregroundStyle(.secondary)
                        }
                    }
                    .width(min: 200, ideal: 260)
                    TableColumn("市场") { s in Text(s.market) }.width(min: 50, ideal: 60)
                    TableColumn("频率") { s in Text(s.frequency) }.width(min: 40, ideal: 50)
                    TableColumn("复权") { s in Text(s.adjustmentLabel) }.width(min: 60, ideal: 70)
                    TableColumn("标的数") { s in
                        Text(s.coverage.map { "\($0.symbols)" } ?? "—").monospacedDigit()
                    }
                    .width(min: 50, ideal: 70)
                    TableColumn("日期范围") { s in
                        Text(s.coverage.map { $0.dateRange.joined(separator: " 至 ") } ?? "—")
                            .monospacedDigit()
                            .foregroundStyle(.secondary)
                    }
                    .width(min: 160, ideal: 190)
                    TableColumn("状态") { s in statusCell(s) }
                        .width(min: 80, ideal: 120)
                }
            }
            // Fit the table to its rows (a few sources is the norm), leave the rest to the details.
            .frame(height: min(CGFloat(max(sources.count, 1)) * 46 + 96, 340))

            Divider()

            HSplitView {
                sourceDetail
                    .frame(minWidth: 360, maxWidth: .infinity, maxHeight: .infinity)
                universeList
                    .frame(minWidth: 280, idealWidth: 360, maxWidth: 480, maxHeight: .infinity)
            }
            .frame(maxHeight: .infinity)
        }
        .toolbar {
            ToolbarItem {
                Button {
                    showRegister = true
                } label: {
                    Label("注册数据源", systemImage: "plus")
                }
                .help("声明一份已有数据的位置；格式不符时生成适配器模板")
            }
        }
        .sheet(isPresented: $showRegister) {
            RegisterSourceSheet(isPresented: $showRegister)
        }
        .task {
            if appState.sources.isEmpty { await appState.loadSources() }
            if selectedSourceId == nil { selectedSourceId = sources.first?.id }
        }
        .onChange(of: selectedSourceId) { _, _ in report = nil }
        .overlay {
            if appState.isLoadingSources && appState.sources.isEmpty {
                ProgressView("正在读取数据源…").padding().background(.regularMaterial, in: RoundedRectangle(cornerRadius: 10))
            }
        }
    }

    @ViewBuilder
    private func statusCell(_ s: SourceInfo) -> some View {
        if let err = s.error {
            Text("无法读取").foregroundStyle(QB.loss).help(err)
        } else if s.coverage != nil {
            Text("可用").foregroundStyle(.secondary)
        } else {
            Text("未检查").foregroundStyle(.tertiary)
        }
    }

    // MARK: Source detail

    @ViewBuilder
    private var sourceDetail: some View {
        if let s = sources.first(where: { $0.id == selectedSourceId }) {
            Form {
                Section {
                    LabeledContent("数据位置") {
                        Text(s.path).font(.callout.monospaced()).textSelection(.enabled).lineLimit(2).truncationMode(.middle)
                    }
                    LabeledContent("适配器") {
                        Text(s.adapter == "standard" ? "内置标准格式" : s.adapter)
                            .font(.callout.monospaced()).textSelection(.enabled).lineLimit(2).truncationMode(.middle)
                    }
                    LabeledContent("时区 / 币种", value: "\(s.timezone) · \(s.currency)")
                    LabeledContent("可用字段", value: s.fields.isEmpty ? "—" : s.fields.joined(separator: ", "))
                    if !s.memberships.isEmpty {
                        LabeledContent("成分数据", value: s.memberships.joined(separator: ", "))
                    }
                    if let err = s.error {
                        Text(err).font(.callout).foregroundStyle(QB.loss).textSelection(.enabled)
                    }
                } header: {
                    HStack {
                        Text(s.name)
                        Spacer()
                        Button(isValidating ? "校验中…" : "重新校验") { Task { await validate(s.id) } }
                            .disabled(isValidating)
                            .help("重启适配器，抽样读取并按标准格式逐批检查")
                    }
                }

                if let r = report, r.sourceId == s.id {
                    Section(r.ok ? "校验通过 · \(r.instruments) 个标的" : "校验未通过") {
                        ForEach(r.samples, id: \.self) { sample in
                            LabeledContent(sample.what, value: "\(sample.rows) 行 · \(sample.millis) ms")
                        }
                        ForEach(r.errors, id: \.self) { e in
                            Label(e, systemImage: "xmark.circle").foregroundStyle(QB.loss).font(.callout)
                        }
                        ForEach(r.warnings.prefix(10), id: \.self) { w in
                            Label(w, systemImage: "exclamationmark.triangle").foregroundStyle(QB.caution).font(.callout)
                        }
                    }
                }
            }
            .formStyle(.grouped)
        } else {
            ContentUnavailableView("没有数据源", systemImage: "cylinder.split.1x2",
                                   description: Text("点右上角「注册数据源」，或让 Agent 调用 register_data_source 提示词。"))
        }
    }

    private func validate(_ id: String) async {
        isValidating = true
        defer { isValidating = false }
        do {
            report = try await appState.client.validateSource(id: id)
            await appState.loadSources()
        } catch {
            appState.statusBanner = error.localizedDescription
        }
    }

    // MARK: Universes

    private var universeList: some View {
        VStack(alignment: .leading, spacing: 0) {
            header("标的池", detail: "回测和截面因子在标的池内选股")
            List(appState.workspace?.universes ?? []) { u in
                VStack(alignment: .leading, spacing: 3) {
                    HStack(alignment: .firstTextBaseline) {
                        Text(u.name).font(.body.weight(.medium))
                        if appState.workspace?.defaultUniverse == u.id {
                            Text("默认").font(.caption).foregroundStyle(.secondary)
                        }
                        Spacer()
                        Text("\(u.market) · \(u.kindLabel)").font(.caption).foregroundStyle(.secondary)
                    }
                    Text(universeDetail(u)).font(.caption).foregroundStyle(.secondary).lineLimit(2)
                }
                .padding(.vertical, 3)
            }
            .listStyle(.inset)
        }
    }

    private func universeDetail(_ u: UniverseInfo) -> String {
        switch u.kind {
        case "static": return "\(u.symbols.count) 只：" + u.symbols.prefix(8).map { $0.split(separator: ":").last.map(String.init) ?? $0 }.joined(separator: " ") + (u.symbols.count > 8 ? " …" : "")
        case "membership": return "按历史时点成分（\(u.membership ?? "")，来自 \(appState.sourceName(u.source))），避免幸存者偏差"
        default: return "数据源中该市场的全部标的"
        }
    }

    private func header(_ title: String, detail: String) -> some View {
        HStack(alignment: .firstTextBaseline, spacing: 8) {
            Text(title).font(.headline)
            Text(detail).font(.callout).foregroundStyle(.secondary)
            Spacer()
        }
        .padding(.horizontal, 16)
        .padding(.vertical, 10)
    }
}

/// Register a source: path + market facts, then the engine checks a sample before keeping it.
private struct RegisterSourceSheet: View {
    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool

    @State private var id = ""
    @State private var name = ""
    @State private var path = ""
    @State private var market = "US"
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
            Text("只记录数据的位置和口径，不复制数据。注册前会抽样读取并检查格式。")
                .font(.callout).foregroundStyle(.secondary)

            Form {
                TextField("ID", text: $id, prompt: Text("例如 tushare_cn_daily"))
                TextField("名称", text: $name, prompt: Text("例如 Tushare A 股日线"))
                HStack {
                    TextField("数据位置", text: $path, prompt: Text("文件夹或文件的绝对路径"))
                    Button("选择…") { if let p = pick(directory: true) { path = p } }
                }
                Picker("市场", selection: $market) {
                    ForEach(["US", "CN", "HK", "CRYPTO"], id: \.self) { Text($0).tag($0) }
                }
                .onChange(of: market) { _, m in
                    if let d = Self.marketDefaults[m] { timezone = d.0; currency = d.1 }
                }
                TextField("时区", text: $timezone)
                TextField("币种", text: $currency)
                Picker("复权口径", selection: $adjustment) {
                    Text("不复权").tag("raw")
                    Text("拆股调整").tag("split")
                    Text("全收益（含分红再投）").tag("total_return")
                }
                Picker("格式", selection: $adapterKind) {
                    ForEach(AdapterKind.allCases) { Text($0.rawValue).tag($0) }
                }
                .pickerStyle(.segmented)
                if adapterKind == .standard {
                    Picker("文件组织", selection: $layout) {
                        Text("每个标的一个文件").tag("per_symbol")
                        Text("一张长表（含 symbol 列）").tag("long")
                    }
                } else {
                    HStack {
                        TextField("适配器", text: $adapterPath, prompt: Text("适配器 Rust 工程目录"))
                        Button("选择…") { if let p = pick(directory: true) { adapterPath = p } }
                    }
                }
            }
            .formStyle(.columns)

            if let r = report, !r.ok {
                VStack(alignment: .leading, spacing: 4) {
                    Text("检查未通过，未注册：").font(.callout.weight(.medium))
                    ForEach(r.errors.prefix(6), id: \.self) { e in
                        Text("• \(e)").font(.callout).foregroundStyle(QB.loss).textSelection(.enabled)
                    }
                }
            }
            if let errorMsg {
                Text(errorMsg).font(.callout).foregroundStyle(QB.loss).textSelection(.enabled)
            }

            HStack {
                Button("复制给 Agent 的提示词") { copyPrompt() }
                    .help("格式不符时，把这段话交给 Agent，它会生成并测试一个 Rust 适配器")
                Spacer()
                Button("取消") { isPresented = false }.keyboardShortcut(.cancelAction)
                Button(isSaving ? "检查中…" : "检查并注册") { Task { await save() } }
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

    private func copyPrompt() {
        let text = """
        用 quant-bench 的 MCP 注册一份行情数据。数据在 \(path.isEmpty ? "<数据路径>" : path)，市场 \(market)，日线，时区 \(timezone)，币种 \(currency)，复权口径 \(adjustment)。
        先读 qb://guides/register-source；如果格式不是标准格式，按 write_adapter 提示词生成 Rust 适配器、用 test_adapter 跑通后再 register_source。
        """
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        appState.statusBanner = "已复制提示词，粘贴给 Agent 即可"
    }

    private func save() async {
        isSaving = true
        defer { isSaving = false }
        var body: [String: Any] = [
            "id": id.trimmingCharacters(in: .whitespaces),
            "name": name.isEmpty ? id : name,
            "market": market,
            "frequency": "1d",
            "timezone": timezone,
            "currency": currency,
            "adjustment": adjustment,
            "path": path,
            "adapter": adapterKind == .standard ? "standard" : adapterPath,
        ]
        if adapterKind == .standard { body["layout"] = layout }
        do {
            let r = try await appState.client.registerSource(body)
            report = r
            errorMsg = nil
            if r.ok {
                await appState.refreshAll()
                await appState.loadSources()
                appState.statusBanner = "已注册数据源 \(name.isEmpty ? id : name)（\(r.instruments) 个标的）"
                isPresented = false
            }
        } catch {
            errorMsg = error.localizedDescription
        }
    }
}
