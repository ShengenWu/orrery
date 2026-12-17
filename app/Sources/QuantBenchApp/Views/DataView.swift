import AppKit
import SwiftUI

/// Settings → 数据源 / 标的池: what is registered, whether it reads correctly, and how to add more.
struct DataView: View {
    enum Part { case sources, universes }
    var section: Part = .sources

    static let barFields: Set<String> = ["open", "high", "low", "close", "volume", "vwap", "dividend", "amount", "split_ratio"]
    @EnvironmentObject var appState: AppState
    @State private var report: ValidationReport?
    @State private var validatingId: String?
    @State private var showRegister = false

    private var sources: [SourceInfo] {
        appState.sources.isEmpty ? (appState.workspace?.sources ?? []) : appState.sources
    }

    var body: some View {
        Form {
            if section == .universes {
                universeRows
            } else {
                sourceSections
            }
        }
        .formStyle(.grouped)
        .sheet(isPresented: $showRegister) {
            RegisterSourceSheet(isPresented: $showRegister)
        }
        .task {
            if section == .sources, appState.sources.isEmpty { await appState.loadSources() }
        }
        .overlay {
            if section == .sources, appState.isLoadingSources, appState.sources.isEmpty {
                ProgressView()
            }
        }
    }

    // MARK: 数据源 — one section per source, same grouped form as every other settings page

    @ViewBuilder
    private var sourceSections: some View {
        ForEach(sources) { s in
            Section {
                LabeledContent("状态") { statusCell(s) }
                LabeledContent("市场 · 频率 · 复权", value: "\(s.market) · \(s.frequency) · \(s.adjustmentLabel)")
                if let c = s.coverage {
                    LabeledContent("标的数", value: c.symbols.formatted())
                    LabeledContent("日期范围", value: c.dateRange.joined(separator: " – "))
                }
                let bar = s.fields.filter { Self.barFields.contains($0) }
                let extra = s.fields.filter { !Self.barFields.contains($0) }
                LabeledContent("行情字段", value: bar.isEmpty ? "—" : bar.joined(separator: ", "))
                if !extra.isEmpty {
                    LabeledContent("附加字段 · \(extra.count)") {
                        Text(extra.joined(separator: ", "))
                            .font(.callout.monospaced())
                            .multilineTextAlignment(.trailing)
                            .fixedSize(horizontal: false, vertical: true)
                            .textSelection(.enabled)
                    }
                }
                if !s.memberships.isEmpty {
                    LabeledContent("成分数据", value: s.memberships.joined(separator: ", "))
                }
                LabeledContent("时区 · 币种", value: "\(s.timezone) · \(s.currency)")
                LabeledContent("数据位置") { pathText(s.path) }
                LabeledContent("适配器") { pathText(s.adapter == "standard" ? "内置标准格式" : s.adapter) }
                if let err = s.error {
                    Text(err).foregroundStyle(QB.loss).textSelection(.enabled)
                }
                if let r = report, r.sourceId == s.id {
                    ForEach(r.samples, id: \.self) { sample in
                        LabeledContent(sample.what, value: "\(sample.rows) 行 · \(sample.millis) ms")
                    }
                    ForEach(r.errors, id: \.self) { e in
                        Label(e, systemImage: "xmark.circle").foregroundStyle(QB.loss)
                    }
                    ForEach(r.warnings.prefix(10), id: \.self) { w in
                        Label(w, systemImage: "exclamationmark.triangle").foregroundStyle(QB.caution)
                    }
                }
            } header: {
                HStack(alignment: .firstTextBaseline, spacing: 8) {
                    Text(s.name)
                    if appState.primarySource(forMarket: s.market) == s.id {
                        Text("主数据源").foregroundStyle(.secondary)
                    }
                    Spacer()
                    Text(s.id).font(.callout.monospaced()).foregroundStyle(.secondary)
                    Button(validatingId == s.id ? "校验中…" : "重新校验") { Task { await validate(s.id) } }
                        .disabled(validatingId != nil)
                }
            }
        }
        Section {
            HStack {
                Spacer()
                Button("注册数据源…") { showRegister = true }
            }
        }
    }

    private func pathText(_ p: String) -> some View {
        Text(p)
            .font(.callout.monospaced())
            .textSelection(.enabled)
            .lineLimit(1)
            .truncationMode(.middle)
    }

    @ViewBuilder
    private func statusCell(_ s: SourceInfo) -> some View {
        if s.error != nil {
            Text("无法读取").foregroundStyle(QB.loss)
        } else if s.coverage != nil {
            Text("可用").foregroundStyle(QB.gain)
        } else {
            Text("未检查").foregroundStyle(.secondary)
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

    // MARK: 标的池

    private var universeRows: some View {
        Section {
            ForEach(appState.workspace?.universes ?? []) { u in
                LabeledContent {
                    Text(universeFacts(u)).foregroundStyle(.secondary)
                } label: {
                    HStack(spacing: 8) {
                        Text(u.name)
                        if appState.workspace?.defaultUniverse == u.id {
                            Text("默认").foregroundStyle(.secondary)
                        }
                    }
                }
            }
        }
    }

    private func universeFacts(_ u: UniverseInfo) -> String {
        switch u.kind {
        case "static": return "\(u.market) · \(u.symbols.count) 只"
        case "membership": return "\(u.market) · 时点成分 · \(appState.sourceName(u.source))"
        default: return "\(u.market) · 全部标的"
        }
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
