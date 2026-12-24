import AppKit
import Foundation
import Testing
@testable import QuantBenchApp

struct LocalizationRenderingTests {
    @Test func compiledTablesMatchTheCatalogAndPluralizeActualInterpolations() throws {
        let temporary = try TemporaryTestDirectory()
        defer { temporary.remove() }
        let compiled = try CompiledCatalog(in: temporary.url)
        let catalog = try Catalog.read()
        let standalone: Set<String> = [
            "%lld 个截面", "%lld 个标的", "%lld 列", "%lld 列（可在因子公式中直接引用）",
            "%lld 只", "%lld 日", "%lld 根", "%lld 次运行", "%lld 笔", "Agent 已就绪：已添加 %lld 个客户端",
            "增加 %lld 次", "展开全部 %lld 只标的", "持仓数量：%lld", "每 %lld 根调仓", "衍生 %lld"
        ]
        let compound: Set<String> = [
            "%@ %lld 项", "%lld 只标的，%lld 笔交易", "%lld 行（%lld ms）",
            "已注册数据源 %@（%lld 个标的）"
        ]

        for language in Catalog.languages {
            let strings = try compiled.table("strings", language: language)
            let dictionaries = try compiled.table("stringsdict", language: language)
            #expect(strings["，"] as? String == (language == "en" ? ", " : "，"))
            #expect(Set(strings.keys).union(dictionaries.keys) == Set(catalog.strings.keys))
            #expect(Set(strings.keys).isDisjoint(with: dictionaries.keys))
            #expect(Set(dictionaries.keys) == (language == "en" ? standalone.union(compound) : []))
            for (key, item) in dictionaries {
                let entry = try #require(item as? [String: Any])
                let format = try #require(entry["NSStringLocalizedFormatKey"] as? String)
                let translation = try #require(catalog.strings[key]?.localizations[language])
                let rules = entry.filter { $0.key != "NSStringLocalizedFormatKey" }
                if let substitutions = translation.substitutions {
                    #expect(Set(rules.keys) == Set(substitutions.keys))
                    for (name, substitution) in substitutions {
                        #expect(format.contains("%\(substitution.argNum)$#@\(name)@"))
                        try checkRule(rules[name], against: substitution.variations)
                    }
                } else {
                    let variations = try #require(translation.variations)
                    #expect(format == "%#@value@")
                    #expect(Set(rules.keys) == ["value"])
                    try checkRule(rules["value"], against: variations)
                }
            }
        }

        let bundle = try compiled.bundle(for: "en")
        let locale = Locale(identifier: "en")
        #expect(String(localized: "策略曲线", bundle: bundle, locale: locale) == "Strategy")
        #expect(String(localized: "策略", bundle: bundle, locale: locale) == "Strategies")
        for (number, noun, trade, run, task, bar, row, client) in [
            (0, "symbols", "trades", "runs", "tasks", "bars", "rows", "clients"),
            (1, "symbol", "trade", "run", "task", "bar", "row", "client"),
            (2, "symbols", "trades", "runs", "tasks", "bars", "rows", "clients")
        ] {
            #expect(String(localized: "\(number) 只", bundle: bundle, locale: locale) == "\(number) \(noun)")
            #expect(String(localized: "\(number) 笔", bundle: bundle, locale: locale) == "\(number) \(trade)")
            #expect(String(localized: "\(number) 次运行", bundle: bundle, locale: locale) == "\(number) \(run)")
            let check = number == 1 ? "check" : "checks"
            #expect(String(localized: "增加 \(number) 次", bundle: bundle, locale: locale) == "Add \(number) \(check)")
            #expect(String(localized: "\("Sweep") \(number) 项", bundle: bundle, locale: locale) == "Sweep \(number) \(task)")
            #expect(String(localized: "\(number) 根", bundle: bundle, locale: locale) == "\(number) \(bar)")
            #expect(String(localized: "Agent 已就绪：已添加 \(number) 个客户端", bundle: bundle, locale: locale)
                    == "Agent ready: \(number) \(client) added")
            #expect(String(localized: "已注册数据源 \("US Daily")（\(number) 个标的）", bundle: bundle, locale: locale)
                    == "Registered source US Daily (\(number) \(noun))")
            #expect(String(localized: "\(number) 只标的，\(1) 笔交易", bundle: bundle, locale: locale) == "\(number) \(noun), 1 trade")
            #expect(String(localized: "\(1) 只标的，\(number) 笔交易", bundle: bundle, locale: locale) == "1 symbol, \(number) \(trade)")
            #expect(String(localized: "\(number) 行（\(12) ms）", bundle: bundle, locale: locale) == "\(number) \(row) (12 ms)")
            #expect(String(localized: "\(1) / \(number) 笔", bundle: bundle, locale: locale) == "Trades: 1 / \(number)")
            #expect(String(localized: "\(1) / \(number) 笔（共 \(9)）", bundle: bundle, locale: locale) == "Trade 1 / \(number) (total 9)")
        }
    }

    @MainActor
    @Test func engineErrorsAndDeleteRenderInAllLanguagesWithinTheirBudgets() throws {
        let temporary = try TemporaryTestDirectory()
        defer { temporary.remove() }
        let compiled = try CompiledCatalog(in: temporary.url)
        let font = WidthBudget.Font(size: 13)
        for language in Catalog.languages {
            let bundle = try compiled.bundle(for: language)
            let locale = Locale(identifier: language)
            for example in EngineErrorTextTests.examples {
                let result = EngineErrorText.message(
                    code: example.code, params: example.params, fallback: "Fallback",
                    bundle: bundle, locale: locale
                )
                #expect(result == example.expected[language], "\(example.code) in \(language)")
                #expect(!result.contains("·"))
                // 440 pt compact dialog width minus 40 pt margins and 48 pt icon/gap.
                #expect(font.width(of: result) <= 352, "\(language): \(result)")
            }
            let delete = String(localized: "Delete", bundle: bundle, locale: locale)
            #expect(delete == ["en": "Delete", "zh-Hans": "删除", "zh-Hant": "刪除"][language])
            #expect(font.width(of: delete) <= 100)
            #expect(!delete.contains("·"))
        }
    }

    @MainActor
    @Test func narrowLabelsFitAtTheirSourceFontAndBudget() throws {
        let catalog = try Catalog.read()
        let registered = WidthBudget.groups.flatMap(\.keys)
        let annotated = Set(catalog.strings.filter { $0.value.comment?.contains("maxWidthPt:") == true }.keys)
        #expect(Set(registered) == annotated)
        #expect(Set(registered).count == registered.count)
        #expect(Set(registered.filter { $0.contains("%") }) == WidthBudget.argumentKeys)
        #expect(Set(FactorCategory.known.map(\.name)) == Set(WidthBudget.categories))

        let temporary = try TemporaryTestDirectory()
        defer { temporary.remove() }
        let compiled = try CompiledCatalog(in: temporary.url)
        var measurements: [WidthMeasurement] = []

        for language in Catalog.languages {
            let bundle = try compiled.bundle(for: language)
            // RegisterUniverseSheet's .columns form sizes its labels to their content.
            // Allow 128 pt for English and Simplified Chinese, 80 pt for Traditional
            // Chinese, and grow either reservation if a label plus its gap needs more.
            let formLabels = ["ID", "名称", "市场", "类型", "标的列表", "数据源", "成分表名"]
            let widestLabel = formLabels.map {
                WidthBudget.Font(size: 13).width(of: bundle.localizedString(forKey: $0, value: nil, table: nil))
            }.max() ?? 0
            let labelColumn = max(language == "zh-Hant" ? 80 : 128, Int(ceil(widestLabel)) + 16)
            let segmentWidth = (520 - 40 - labelColumn - 28) / 3 - 16
            for group in WidthBudget.groups {
                for key in group.keys {
                    let entry = try #require(catalog.strings[key])
                    let comment = try #require(entry.comment)
                    #expect(comment.hasPrefix("maxWidthPt: \(group.points); font: \(group.font.label); "),
                            "Missing or changed width annotation for \(key)")
                    let translation = try #require(entry.localizations[language])
                    let samples = WidthBudget.samples(for: key, translation: translation)
                    let budget = key == "数据源全部标的" ? min(group.points, segmentWidth) : group.points
                    for arguments in samples {
                        let value = CompiledCatalog.render(key, language: language, bundle: bundle, arguments: arguments)
                        measurements.append(WidthMeasurement(key: key, value: value, language: language,
                                                             font: group.font, budget: budget))
                        for extra in WidthBudget.additionalUses[key, default: []] {
                            measurements.append(WidthMeasurement(key: key, value: value, language: language,
                                                                 font: extra.font, budget: extra.points))
                        }
                    }
                }
            }

            let actionWidths = ["打开示例工作区", "新建因子", "接入 Agent"].map { key in
                WidthBudget.Font(size: 13).width(of: bundle.localizedString(forKey: key, value: nil, table: nil))
            }
            let actionRow = actionWidths.reduce(0, +) + 3 * 24 + 2 * 8
            let factorCardWidth = ContentView.minimumWindowWidth - ContentView.contentLeading
                - ResizableSidebarPage.widthRange.upperBound - ResizableSidebarPage.dividerWidth
            #expect(actionRow <= factorCardWidth - 48, "\(language) factor empty state needs \(actionRow) pt")

            // SourceRow displays market, frequency and optional coverage as three text fields.
            let sidebarFont = WidthBudget.Font(size: 10)
            let baseWidth = sidebarFont.width(of: "CRYPTO") + 6 + sidebarFont.width(of: "4h")
            #expect(baseWidth <= 188, "\(language) source metadata without coverage: \(baseWidth) pt > 188 pt")
            for count in [0, 1, 2, 12_345] {
                let coverage = CompiledCatalog.render("%lld 只", language: language, bundle: bundle, arguments: [count])
                let width = baseWidth + 6 + sidebarFont.width(of: coverage)
                #expect(width <= 188, "\(language) source metadata with \(coverage): \(width) pt > 188 pt")
            }

            // The comparison labels share a Grid. The 178 pt name/date reservation
            // includes its 9 pt marker and 8 pt gap. Measure the numeric cells too.
            let metricKeys = ["样本外年化", "超额", "夏普", "卡玛", "年化波动", "样本外最大回撤", "年化换手", "样本内年化"]
            let numericSamples = ["−124.56%", "+124.56%", "12.34", "12.34", "124.5%", "100.00%", "123.4×", "−124.56%"]
            let content = ContentView.minimumWindowWidth - ContentView.contentLeading
                - ResizableSidebarPage.widthRange.lowerBound - ResizableSidebarPage.dividerWidth
            let available = content - 2 * 32 - 2 * 16 - 8 * 12 - 178
            let required = zip(metricKeys, numericSamples).reduce(CGFloat.zero) { width, metric in
                let header = CompiledCatalog.render(metric.0, language: language, bundle: bundle, arguments: [])
                let headerWidth = WidthBudget.Font.callout.width(of: header)
                let valueWidth = WidthBudget.Font(size: 13, monospacedDigits: true).width(of: metric.1)
                return width + max(headerWidth, valueWidth)
            }
            #expect(required <= available, "\(language) comparison grid: \(required) pt > \(available) pt")
            print("Localization comparison grid [\(language)]: \(String(format: "%.2f", required)) / \(Int(available)) pt")
        }

        for measurement in measurements {
            #expect(measurement.remaining >= 0, Comment(rawValue: measurement.description))
        }
        print("Localization widths: \(registered.count) keys, \(measurements.count) measurements")
        for measurement in measurements.sorted(by: { $0.remaining < $1.remaining }).prefix(12) {
            print(measurement.description)
        }
    }

    private func checkRule(_ object: Any?, against variations: Catalog.Entry.Translation.Variations) throws {
        let rule = try #require(object as? [String: String])
        #expect(rule["NSStringFormatSpecTypeKey"] == "NSStringPluralRuleType")
        #expect(rule["NSStringFormatValueTypeKey"] == "lld")
        let categories = rule.filter { !$0.key.hasPrefix("NSString") }
        #expect(categories == variations.plural.compactMapValues { $0.stringUnit?.value })
    }
}

struct CompiledCatalog {
    let root: URL

    init(in root: URL) throws {
        self.root = root
        let process = Process()
        process.executableURL = URL(fileURLWithPath: "/usr/bin/xcrun")
        process.arguments = ["xcstringstool", "compile", Catalog.url.path, "--output-directory", root.path]
        try process.run()
        process.waitUntilExit()
        try #require(process.terminationStatus == 0)
    }

    func bundle(for language: String) throws -> Bundle {
        try #require(Bundle(url: root.appendingPathComponent("\(language).lproj")))
    }

    func table(_ extensionName: String, language: String) throws -> [String: Any] {
        let url = root.appendingPathComponent("\(language).lproj/Localizable.\(extensionName)")
        if !FileManager.default.fileExists(atPath: url.path) { return [:] }
        let value = try PropertyListSerialization.propertyList(from: Data(contentsOf: url), format: nil)
        return try #require(value as? [String: Any])
    }

    static func render(_ key: String, language: String, bundle: Bundle, arguments: [CVarArg]) -> String {
        let format = bundle.localizedString(forKey: key, value: nil, table: nil)
        return String(format: format, locale: Locale(identifier: language), arguments: arguments)
    }
}

private struct WidthMeasurement {
    let key: String
    let value: String
    let language: String
    let font: WidthBudget.Font
    let budget: Int
    var width: CGFloat { font.width(of: value) }
    var remaining: CGFloat { CGFloat(budget) - width }

    var description: String {
        "[\(language), \(font.label)] \(key) → \(value): \(String(format: "%.2f", width)) / \(budget) pt"
    }
}

private struct WidthBudget {
    struct Font {
        var size: Int
        var weight: NSFont.Weight = .regular
        var monospacedDigits = false

        static let callout = Font(size: 12)

        var label: String {
            let weightName = weight == .semibold ? "semibold" : weight == .medium ? "medium" : "regular"
            return "\(size) \(weightName)\(monospacedDigits ? " mono" : "")"
        }

        func width(of value: String) -> CGFloat {
            let font = monospacedDigits
                ? NSFont.monospacedDigitSystemFont(ofSize: CGFloat(size), weight: weight)
                : NSFont.systemFont(ofSize: CGFloat(size), weight: weight)
            return (value as NSString).size(withAttributes: [.font: font]).width
        }
    }

    let points: Int
    let font: Font
    let keys: [String]

    init(_ points: Int, _ font: Font, _ keys: [String] = []) {
        self.points = points
        self.font = font
        self.keys = keys
    }

    // Sidebar category rows, detail capsules and preset buttons use different faces.
    static let categories = [
        "动量", "反转", "趋势", "波动率", "价值", "质量", "基本面", "成长", "规模", "流动性",
        "微观结构", "情绪", "事件", "自定义", "成交量", "套息", "宏观", "技术"
    ]

    static let additionalUses: [String: [WidthBudget]] = {
        var uses = Dictionary(uniqueKeysWithValues: categories.map {
            ($0, [WidthBudget(105, Font(size: 12, weight: .medium)), WidthBudget(104, Font(size: 11, weight: .semibold))])
        })
        for key in ["冲突", "不可用"] {
            uses[key] = [WidthBudget(105, .callout)]
        }
        for key in ["时点成分", "固定列表"] {
            uses[key] = [WidthBudget(145, Font(size: 10)), WidthBudget(105, .callout)]
        }
        uses["导入"] = [WidthBudget(105, .callout)]
        uses["%lld 只"] = [WidthBudget(145, Font(size: 10))]
        uses["全部"] = [WidthBudget(71, Font(size: 13))]
        uses["周期"] = [WidthBudget(92, Font(size: 12))]
        // Two sheet tabs share 560 pt, with a 40 pt edge reserve, an 8 pt gap, 24 pt padding, and icon + label gap.
        uses["数据源"] = [WidthBudget(208, Font(size: 13))]
        uses["标的池"] = [WidthBudget(208, Font(size: 13))]
        uses["打开示例工作区"] = [WidthBudget(144, Font(size: 13))]
        uses["新建因子"] = [WidthBudget(100, Font(size: 13))]
        for key in ["保存中…", "保存为新运行", "重置"] {
            uses[key, default: []].append(WidthBudget(120, Font(size: 13)))
        }
        return uses
    }()

    // Samples cover market and time-frame codes, daily/intraday date formats, UI stepper limits
    // and large but representative totals. Workspace-provided names are elastic in their views.
    private static var wideArguments: [String: [CVarArg]] { [
        "%lld/%lld": [9_999, 123_456],
        "%lld 根": [999_999],
        "%@ 起": ["2025-12-31"],
        "%lld / %lld 笔": [9_999, 123_456],
        "%lld / %lld 笔（共 %lld）": [9_999, 10_000, 123_456],
        "%lld 个截面": [4_096],
        "%lld 个标的": [12_345],
        "%lld 列": [128],
        "%lld 只": [12_345],
        "%lld 只标的，%lld 笔交易": [12_345, 123_456],
        "%lld 日": [252],
        "%lld 次运行": [999],
        "%lld 笔": [123_456],
        "Agent 已就绪：已添加 %lld 个客户端": [9],
        "Agent 正在工作：%@": ["evaluate_factor"],
        "Top %lld": [50],
        "Top %lld（留 %lld）": [50, 100],
        "区间 %@": ["2024-01-01 – 2025-12-31"],
        "增加 %lld 次": [100],
        "多头 Top %lld": [50],
        "已归档（%lld）": [999],
        "持仓数量：%lld": [50],
        "样本内 %@": ["2024-01-01 – 2025-12-31"],
        "样本外 %@": ["2024-01-01 – 2025-12-31"],
        "展开全部 %lld 只标的": [12_345],
        "每 %lld 根调仓": [4_294_967_295 as Int64],
        "试错 %lld 次": [999_999],
        "样本外查看 %lld 次": [999_999],
        "滞后 %lld 根均价": [390],
        "滞后 %lld 根开盘": [390],
        "滞后 %lld 根收盘": [390],
        "空头 Top %lld": [50],
        "衍生 %lld": [999],
        "调仓：第 %lld 根": [4_294_967_295 as Int64]
    ] }

    static var argumentKeys: Set<String> { Set(wideArguments.keys) }

    static func samples(for key: String, translation: Catalog.Entry.Translation) -> [[CVarArg]] {
        guard let wide = wideArguments[key] else { return [[]] }
        let counters: [Int]
        if translation.variations != nil {
            counters = [0]
        } else {
            counters = translation.substitutions?.values.map { $0.argNum - 1 }.sorted() ?? []
        }
        return [wide] + counters.flatMap { index in
            [0, 1, 2].map { count in
                var args = wide
                args[index] = count
                return args
            }
        }
    }

    static let groups: [WidthBudget] = [
        .init(152, Font(size: 13), [
            "创建", "创建者", "手动", "数据范围",
            "导入：净值", "导入：目标仓位", "样本划分", "信号配方",
            "组合执行", "实验血缘", "过拟合审计", "与父实验对比",
            "基准同期", "超额年化", "索提诺", "防过拟合 DSR",
            "试错 — 次", "首次未见", "样本外查看 %lld 次",
        ]),
        .init(260, Font(size: 13), [
            "策略配置与运行档案",
        ]),
        .init(170, Font(size: 13), [
            "有效 DSR", "同族 DSR", "全局 DSR", "同族试错次数",
            "全局试错次数", "同族夏普阈值", "全局夏普阈值", "原因",
            "样本区间",
        ]),
        .init(112, Font(size: 12, monospacedDigits: true), [
            "试错 %lld 次",
        ]),
        .init(300, Font(size: 10), [
            "首次计算可能需要几秒",
        ]),
        .init(420, Font(size: 13), [
            "开源许可（Apache 2.0）", "版权与署名声明", "第三方开源许可",
        ]),
        // Data sidebar status: 220 - 32 list insets - 7 dot - 18 gaps - 70 source name - 12 default-badge inset reserve.
        .init(81, Font(size: 10), [
            "不可用", "冲突",
        ]),
        // Data sidebar default badge: 220 - 32 list insets - 7 dot - 18 gaps - 70 source name - 12 capsule padding.
        .init(81, Font(size: 10), [
            "默认",
        ]),
        // SourceRow coverage: 220 - 32 list insets - 63 for market, frequency and spacing.
        .init(125, Font(size: 10), [
            "%lld 只",
        ]),
        // UniverseRow metadata: 220 - 32 list insets - 43 for market and spacing.
        .init(145, Font(size: 10), [
            "全部标的",
        ]),
        // Data sidebar source section: 220 - 32 list insets - 18 reload glyph - 8 gap.
        .init(162, Font(size: 11, weight: .semibold), [
            "数据源",
        ]),
        // Data sidebar universe section: 220 - 32 list insets.
        .init(188, Font(size: 11, weight: .semibold), [
            "标的池",
        ]),
        // Strategies sidebar toggle: 220 - 28 explicit padding - 34 checkbox and gap.
        .init(158, Font(size: 11), [
            "显示扫描子运行",
        ]),
        // RunRow subtitle labels: 220 - 32 list insets - 18 compare button - 16 HStack gaps - 6 spacer - 44 return. Subtitle can also contain user data and truncate.
        .init(104, Font(size: 10), [
            "导入", "Top %lld", "Top %lld（留 %lld）", "多头 Top %lld", "空头 Top %lld", "每周一调仓",
            "每日调仓", "每月首日调仓",
        ]),
        // Sandbox fallback rebalance row: 600 - 32 card insets - 20 group gap - 218 slippage controls - 2 × 16 picker arrows/outer gutters leaves 298 pt for three segment labels plus fit reserve.
        .init(94, Font(size: 13), [
            "每周一", "每日", "每月首日",
        ]),
        // Sandbox fallback rebalance row: 600 - 32 card insets - 20 group gap - 218 slippage controls - 30 stepper arrows - 30 spacing reserve; includes the UInt32 maximum.
        .init(270, Font(size: 12, monospacedDigits: true), [
            "每 %lld 根调仓", "调仓：第 %lld 根",
        ]),
        // FactorRow category: 220 - 32 list insets - 18 compare button - 8 outer gap - 8 inner gap - 66 factor-name sample. Preset capsules add 16 pt; detail capsules add 18 pt.
        .init(88, Font(size: 10), [
            "价值", "基本面", "套息", "宏观", "微观结构", "情绪",
            "成交量", "成长", "技术", "波动率", "流动性", "自定义",
            "质量", "趋势", "规模", "动量", "反转", "事件",
        ]),
        // Register Source frequency picker: 560 - 40 sheet edges - 130 form-label allocation - 22 picker chrome; keep within a 122 pt option slot.
        .init(100, Font(size: 13), [
            "1 分钟 (1m)", "1 小时 (1h)", "5 分钟 (5m)", "日线 (1d)",
        ]),
        // Chart range segments: 207 control allocation / 3 - 16 native cell insets; chart controls share this row with symbol, data, overlay and brush controls.
        .init(53, Font(size: 13, monospacedDigits: true), [
            "1 年", "3 年", "全部",
        ]),
        // Factors time-window segments: (620 breakpoint - 2 × 90 scope menus - 3 × 16 gaps - 24 spinner - 20 window label and 2 × 16 window label and border reserve) / 4 - 8 cell inset reserve.
        .init(71, Font(size: 13), [
            "近 1 年", "近 3 年", "近 5 年",
        ]),
        // Factors window picker label: 620 breakpoint - 2 × 90 scope menus - 4 × 71 segment text - 4 × 12 segment insets - 2 × 16 gaps - 6 chrome reserve.
        .init(70, Font(size: 13), [
            "时间窗",
        ]),
        // General Settings appearance: (640 - 2 × 24 grouped margins - 160 label reservation - 2 × 18 control margins) / 3 - 16 native cell padding.
        .init(116, Font(size: 13), [
            "浅色", "深色", "跟随系统",
        ]),
        // General Settings color segments: (640 - 2 × 24 grouped margins - 160 label reservation - 2 × 18 control margins) / 2 - 16 native cell padding.
        .init(182, Font(size: 13), [
            "红涨绿跌", "绿涨红跌",
        ]),
        // General Settings grouped form label rail: 160 of the 640 pt window budget; the remainder fits the widest appearance and color segments.
        .init(160, Font(size: 13), [
            "外观", "涨跌配色",
        ]),
        // New Factor source segments: (560 - 40 sheet margins - 240 headline and gap reserve - 18 control edges) / 2 - 16 cell padding.
        .init(115, Font(size: 13), [
            "DSL 公式", "外部文件",
        ]),
        // Register Source format segments: (560 - 40 sheet margins - 140 label rail - 36 control edges) / 2 - 16 native cell padding.
        .init(156, Font(size: 13), [
            "已是标准格式", "自定义适配器",
        ]),
        // Register Universe kind segments: (520 - 40 sheet margins - 128 label rail - 28 control edges) / 3 - 16 cell padding.
        .init(92, Font(size: 13), [
            "固定列表", "时点成分",
        ]),
        // The 80 pt zh-Hant label column gives (520 - 40 - 80 - 28) / 3 - 16 = 108 pt at most.
        .init(108, Font(size: 13), [
            "数据源全部标的",
        ]),
        // Trade breakdown sorting: 192 control slot / 2 - 16 native cell insets, alongside the panel title and counts.
        .init(80, Font(size: 13), [
            "按盈亏", "按笔数",
        ]),
        // Principal search frame: 180 - 16 symbol glyph - 8 label gap - 16 native horizontal reserve.
        .init(140, Font(size: 13), [
            "搜索标的",
        ]),
        // Top primary actions: 1180 - 180 search - 390 title and traffic-light zone - 100 outer spacers - 120 engine slot; 390 / 2 - 2 × 12 button padding - 16 glyph - 8 gap - 30 grouping reserve.
        .init(117, Font(size: 13), [
            "新建回测", "新建因子", "新建", "注册数据源",
        ]),
        // Toolbar warning: 144 status slot - 16 warning icon - 8 gap - 24 button chrome.
        .init(96, Font(size: 13), [
            "引擎启动失败", "引擎未连接",
        ]),
        // Status banner actions: 720 - 28 explicit margins - 20 HStack gaps - 18 close - 500 message reserve - 24 native control padding.
        .init(130, Font(size: 13), [
            "关闭", "停止该引擎", "打开日志",
        ]),
        // RunCompareView Sharpe column within 494 pt shared by eight metrics after 178 pt for the name, marker and dates.
        .init(53, Font(size: 12), [
            "夏普",
        ]),
        // RunCompareView Calmar column from the shared 494 pt metric allocation.
        .init(46, Font(size: 12), [
            "卡玛",
        ]),
        // RunCompareView annual turnover column from the shared 494 pt metric allocation.
        .init(59, Font(size: 12), [
            "年化换手",
        ]),
        // RunCompareView annual volatility and drawdown columns from the shared 494 pt metric allocation.
        .init(54, Font(size: 12), [
            "年化波动",
        ]),
        .init(90, Font(size: 12), [
            "样本外最大回撤",
        ]),
        // RunCompareView in-sample CAGR column from the shared 494 pt metric allocation.
        .init(60, Font(size: 12), [
            "样本内年化",
        ]),
        // RunCompareView out-of-sample CAGR column from the shared 494 pt metric allocation.
        .init(64, Font(size: 12), [
            "样本外年化",
        ]),
        // RunCompareView excess-return column from the shared 494 pt metric allocation.
        .init(49, Font(size: 12), [
            "超额",
        ]),
        // Trade table date header: 86 minimum daily column - 12 native cell insets - 8 header reserve.
        .init(66, Font(size: 11), [
            "日期",
        ]),
        // Trade table side header: 72 minimum column - 12 native cell insets - 8 header reserve.
        .init(52, Font(size: 11), [
            "方向",
        ]),
        // ChartReplayView's P&L column is unsorted. At 11 pt NSTableHeaderCell needs
        // 58.68 pt for the 54.68 pt title, leaving 72 - 12 (insets) - 4 (padding) = 56 pt.
        .init(56, Font(size: 11), [
            "已实现盈亏",
        ]),
        // Trade table price header: 64 minimum column - 12 native cell insets - 8 header reserve.
        .init(44, Font(size: 11), [
            "成交价",
        ]),
        // Trade table quantity header: 66 minimum column - 12 native cell insets - 8 header reserve.
        .init(46, Font(size: 11), [
            "数量",
        ]),
        // Trade table position header: 90 minimum column - 12 native cell insets - 8 header reserve.
        .init(70, Font(size: 11), [
            "仓位变化",
        ]),
        // Trade table flexible signal column: 1180 - 88 rail - 360 inspector - 482 intraday fixed column minima - 16 scrollbar - 20 cell/header reserves = 214 pt; reserves 86 pt for column growth.
        .init(128, Font(size: 11), [
            "信号依据",
        ]),
        // Trade header: 1180 - 88 rail - 360 inspector - 32 padding - 56 stepper pair - 24 gaps - 466 symbol and count allocation.
        .init(154, Font(size: 13, weight: .semibold), [
            "交易记录",
        ]),
        // Trade header count: 1180 - 88 rail - 360 inspector - 32 row inset - 56 stepper pair - 24 gaps - 154 title allocation - 228 symbol and optional truncation-count reserve.
        .init(238, Font(size: 12, monospacedDigits: true), [
            "%lld/%lld", "%lld / %lld 笔", "%lld / %lld 笔（共 %lld）", "%lld 笔",
        ]),
        // Trade table direction value: 72 minimum column - 12 native cell insets.
        .init(60, Font(size: 13), [
            "买", "卖", "减多", "加多", "加空",
            "平多", "平空", "开多", "开空", "减仓", "加仓",
        ]),
        // "Trim short" measures 61.59 pt. The 72 pt minimum direction column
        // allows 64 pt for this label with 4 pt reserved on each side.
        .init(64, Font(size: 13), [
            "减空",
        ]),
        // TradedSymbolRow heading: 150 pt fixed text frame inside remaining row spacing and 10 pt horizontal body padding.
        .init(150, Font(size: 10), [
            "标的",
        ]),
        // TradedSymbolRow heading: 68 pt fixed text frame inside remaining row spacing and 10 pt horizontal body padding.
        .init(68, Font(size: 10), [
            "交易",
        ]),
        // TradedSymbolRow heading: 64 pt fixed text frame inside remaining row spacing and 10 pt horizontal body padding.
        .init(64, Font(size: 10), [
            "胜率",
        ]),
        // TradedSymbolRow heading: 92 pt fixed text frame inside remaining row spacing and 10 pt horizontal body padding.
        .init(92, Font(size: 10), [
            "累计盈亏",
        ]),
        // Factor comparison facts: 1180 - 88 rail - 420 maximum sidebar - 8 divider - 64 content edges leaves 600; three 18 pt capsules, 16 gaps and 302 for date/rhythm leave 228 for two labels.
        .init(114, Font(size: 12, monospacedDigits: true), [
            "%lld 个截面", "%lld 日",
        ]),
        // Chart intraday count: 160 metadata slot - 36 capsule insets - 6 gap - 18 frequency.
        // The stacked row has 1180 - 88 rail - 360 inspector - 32 padding - 3 × 14 gaps
        // - 260 brush range - 126 brush toggle - 112 indicators = 160 pt.
        .init(100, Font(size: 12, monospacedDigits: true), [
            "%lld 根",
        ]),
        // Agent viewport fact: 312 - 32 card padding - 18 capsule padding - 6 gap - 186 peer facts/date range budget.
        .init(70, Font(size: 12), [
            "因子", "数据", "策略", "K 线",
        ]),
        // Agent card heading: 312 - 32 padding - 11 circle - 18 gaps - 21 spacer reserve.
        .init(230, Font(size: 13, weight: .semibold), [
            "Agent 正在工作：%@", "Agent 正在工作", "Agent 已就绪", "接入 Coding Agent",
        ]),
        // Rail hover pill: 1180 - 360 inspector - 88 rail/offset - 32 margins - 60 shortcut and gap - 382 retained chart space.
        .init(258, Font(size: 13, weight: .medium), [
            "Agent 已就绪：已添加 %lld 个客户端", "设置（引擎未连接）",
        ]),
        // Agent card small Add button: 312 - 32 card padding - 7 dot - 4 × 8 gaps - 24 copy - 24 button padding - 101 client name.
        .init(92, Font(size: 11), [
            "添加",
        ]),
        // Data/factor fact badges: 600 pt minimum detail canvas - 3 × 18 capsule padding - 4 × 8 gaps - 409 peers/identifier reserve.
        .init(105, Font(size: 12), [
            "可用", "待检查", "无法读取", "不叠加", "不复权", "全收益",
            "拆股调整", "截面", "时序", "净值", "默认数据源",
            "默认标的池",
        ]),
        // Register Source price adjustment pop-up: 560 - 40 sheet margins - 140 form label rail - 34 pop-up chrome - 120 form-side reservation.
        .init(226, Font(size: 13), [
            "全收益（含分红再投）",
        ]),
        // Daily date facts: 600 minimum detail canvas - 18 capsule padding - 8 gap - 334 peer facts/run ID; longer intraday ranges scroll with the metadata row.
        .init(240, Font(size: 12, monospacedDigits: true), [
            "%@ 起", "区间 %@", "样本内 %@", "样本外 %@",
        ]),
        // Read-only facts: 600 - 32 card padding - 2 × 154 peer labels - 2 × 6 gaps - 3 × 18 capsule insets.
        .init(194, Font(size: 12), [
            "子进程（只读）", "仓位计算（只读）", "加减仓（只读）", "市场约束（只读）", "敞口调节（只读）", "离场（只读）",
            "规则选股（只读）", "账户（只读）", "预算（只读）",
        ]),
        // Strategy verdict: 600 minimum detail - 7 dot - 5 dot gap - 16 menu chrome - 24 heading gaps - 120 sandbox toggle - 311 title/reserve.
        .init(117, Font(size: 12), [
            "结论不成立", "结论成立", "证据不足", "未审核",
        ]),
        // Engine/MCP StatusDot: 640 settings width - 2 × 24 grouped margins - 2 × 18 row insets - 150 label - 284 peer control reserve - 8 dot - 6 gap.
        .init(108, Font(size: 13), [
            "已连接", "未连接",
        ]),
        // Settings research/trust statuses: 640 - 48 grouped margins - 36 row insets - 280 hypothesis/workspace name - 138 quota or disclosure/accessory allocation - 16 gaps.
        .init(122, Font(size: 13), [
            "已信任", "未信任", "已归档", "已归档（%lld）", "已否决", "草稿",
            "获支持", "活跃",
        ]),
        // Data validation panel detail: 600 minimum canvas - 2 × 16 card insets - 16 gaps - 428 heading and adjacent controls.
        .init(124, Font(size: 12), [
            "%lld 个标的",
        ]),
        // Data validation panel detail: 600 minimum canvas - 2 × 16 card insets - 16 gaps - 428 heading and adjacent controls.
        .init(124, Font(size: 12), [
            "%lld 列",
        ]),
        // Trade breakdown header: 600 minimum canvas - 32 panel insets - 18 gaps - 192 sort control - 145 title allocation.
        .init(213, Font(size: 12), [
            "%lld 只标的，%lld 笔交易",
        ]),
        // Lineage menu badge: 600 minimum canvas - 18 capsule padding - 16 menu arrow - 16 gaps - 422 sibling facts and identifier.
        .init(128, Font(size: 12, monospacedDigits: true), [
            "衍生 %lld",
        ]),
        // Compact sheet footers: narrowest 440 - 40 margins - 2 × 24 native chrome - 16 gap leaves 336 for a 156 pt title and its 180 pt peer.
        .init(156, Font(size: 13), [
            "取消", "回测中…", "保存为新运行", "创建标的池", "检查中…", "检查并注册",
            "注册中…", "注册并评估", "运行回测", "保存中…", "信任此工作区", "暂不信任",
            "确认批准", "批准更多…", "立即重启 Orrery",
        ]),
        // Column-form inline buttons: 520 - 40 sheet edges - 130 label column - 210 text field or stepper - 24 button chrome - 20 spacing.
        .init(96, Font(size: 13), [
            "选择…", "恢复预设",
        ]),
        // Form and panel accessory buttons: 600 minimum detail - 32 card padding - 320 body - 24 button chrome - 16 gap - 92 sibling reserve.
        .init(116, Font(size: 13), [
            "刷新", "复制", "已复制", "撤销信任", "清除", "移除",
            "校验中…", "重新校验", "重新评估", "重置",
        ]),
        // Sheet stepper label: 440 - 40 margins - 140 form labels - 30 stepper and gaps - 60 peer reserve; examples include 0/1/2 and upper-bound counts.
        .init(170, Font(size: 13), [
            "持仓数量：%lld", "增加 %lld 次",
        ]),
        // Execution fact: 600 minimum canvas - 18 capsule insets - 16 gaps - 370 peer facts - 80 slot for cost suffix; lag sample uses 390 bars.
        .init(116, Font(size: 12, monospacedDigits: true), [
            "滞后 %lld 根开盘", "滞后 %lld 根收盘", "次根开盘", "次根收盘", "次根均价", "滞后 %lld 根均价",
        ]),
        // Trade breakdown expansion button: 600 minimum canvas - 32 panel padding - 24 native chrome - 374 peer-space allocation; measures through 12,345 symbols.
        .init(170, Font(size: 13), [
            "展开全部 %lld 只标的",
        ]),
        // Run comparison heading: 1180 - 88 rail - 420 maximum sidebar - 8 divider - 64 content edges - 18 date capsule padding - 240 date/peer reservation - 102 gap and breathing room.
        .init(240, Font(size: 26, weight: .semibold, monospacedDigits: true), [
            "%lld 次运行",
        ]),
        // Three tabs in 640 pt Settings: 640 - 2 × 24 window/tab margins - 12 group gaps; reserve 16 icon + 8 gap + 2 × 12 native padding per tab.
        .init(122, Font(size: 13), [
            "工作区", "研究", "通用",
        ]),
        // Workspace settings actions: 640 - 48 grouped outer margins - 36 row insets - 16 HStack space - 48 button chrome - 212 peer-space reserve, then split the remainder between the two controls.
        .init(140, Font(size: 13), [
            "在 Finder 中显示", "打开工作区…",
        ]),
        // Factor empty-state row at the minimum window and maximum sidebar widths, reserving 48 pt for insets, 72 for button edges and 16 for gaps.
        .init(100, Font(size: 13), ["接入 Agent"]),
        // Acknowledgments view button: 640 - 48 grouped outer margins - 36 row insets - 440 license-title and gap reserve - 30 native button edges.
        .init(86, Font(size: 13), [
            "查看",
        ]),
        // Two-action prompts and empty-state controls: 440 pt compact dialog reserve - 40 content margins - 2 × 24 native button edges - 16 gap leaves 336 for copy and paired use.
        .init(144, Font(size: 13), [
            "取消并切换", "继续等待", "打开", "打开示例工作区", "新回测",
        ]),
        // Chart range-selection button: 126 pt slot - 16 glyph - 8 label gap - 24 native pads, sharing the chart-control row with symbol and pickers.
        .init(78, Font(size: 13), [
            "框选",
        ]),
        // Indicators button: 112 pt slot minus 16 glyph, 8 gap and 24 native padding.
        .init(64, Font(size: 13), [
            "指标",
        ]),
        // Restore Defaults button: 144 pt slot minus 24 native padding.
        .init(120, Font(size: 13), [
            "恢复默认",
        ]),
        // Indicator editor labels share the 92 pt parameter field columns.
        .init(92, Font(size: 12), [
            "倍数", "快线", "慢线", "信号线",
        ]),
        // Library headings: (440 panel width minus 28 content insets minus 16 gap) / 2.
        .init(198, Font(size: 12), [
            "主图", "副图",
        ]),
        // Chart picker label allowance: the 240 pt lower-pane picker reserves 104 for its value, 24 for native arrows and 14 for gap/chrome.
        .init(98, Font(size: 13), [
            "周期", "叠加策略", "副图因子",
        ]),
        // Signal reason cell: the 128 pt flexible signal header budget, using the row callout digits for the same column.
        .init(128, Font(size: 12, monospacedDigits: true), [
            "漂移调仓", "止损触发", "限价触发", "保证金强平", "排序入选", "缓冲持有",
            "预算约束", "子进程策略",
        ]),
    ]
}
