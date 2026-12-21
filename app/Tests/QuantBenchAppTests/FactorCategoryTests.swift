import Foundation
import Testing
@testable import QuantBenchApp

struct FactorCategoryTests {
    @Test(arguments: ["SUE", "PE_TTM", "隔夜", "Momentum"])
    func preservesUnknownTagExactly(_ tag: String) throws {
        #expect(FactorCategory.name(tag) == tag)
        #expect(try FactorCategory.validatedTag("  \(tag)  ") == tag)
    }

    @Test func blankCategoryIsOmittedFromRegistration() throws {
        let category = try FactorCategory.validatedTag("   ")
        let body = try JSONEncoder().encode(factor("blank", category))
        let fields = try #require(JSONSerialization.jsonObject(with: body) as? [String: Any])
        #expect(fields["category"] == nil)
        #expect(try JSONDecoder().decode(FactorSpec.self, from: body).categoryTag == "custom")
    }

    @Test(arguments: ["\na", "a\r\n", "a\u{2028}b", "\ta", "a\u{0000}b"])
    func rejectsNewlinesAndControlCharactersBeforeTrimming(_ input: String) {
        #expect(throws: FactorCategory.InputError.controlCharacter) {
            try FactorCategory.validatedTag(input)
        }
    }

    @Test func countsGraphemeClustersAfterTrimming() throws {
        let exact = String(repeating: "👩‍💻", count: 32)
        #expect(try FactorCategory.validatedTag(" \(exact) ") == exact)
        #expect(throws: FactorCategory.InputError.tooLong) {
            try FactorCategory.validatedTag(exact + "字")
        }
    }

    @Test func presetKeysAndAllDisplayMappingsAreInOrder() throws {
        let expected = [
            ("momentum", "动量"), ("reversal", "反转"), ("trend", "趋势"), ("volatility", "波动率"),
            ("value", "价值"), ("quality", "质量"), ("fundamental", "基本面"), ("growth", "成长"),
            ("size", "规模"), ("liquidity", "流动性"), ("microstructure", "微观结构"), ("sentiment", "情绪"),
            ("event", "事件"), ("custom", "自定义"), ("volume", "成交量"), ("mean_reversion", "反转"),
            ("carry", "套息"), ("macro", "宏观"), ("technical", "技术"),
        ]
        #expect(FactorCategory.known.map(\.key) == expected.map(\.0))
        #expect(FactorCategory.presets.map(\.key) == expected.prefix(14).map(\.0))
        for (key, name) in expected { #expect(FactorCategory.name(key) == name) }
        for preset in FactorCategory.presets {
            #expect(try FactorCategory.validatedTag(preset.key) == preset.key.lowercased())
        }
    }

    @Test func groupsOriginalTagsAndPlacesKnownCategoriesFirst() {
        let unknown = ["SUE", "Momentum", "PE_TTM", "隔夜"]
        let tags = unknown + ["mean_reversion", "reversal", "momentum", "SUE"]
        let groups = FactorCategory.groups(tags.enumerated().map { factor(String($0.offset), $0.element) })
        #expect(groups.map(\.tag) == ["momentum", "reversal", "mean_reversion"] + unknown.sorted {
            $0.localizedStandardCompare($1) == .orderedAscending
        })
        #expect(groups.first { $0.tag == "SUE" }?.factors.count == 2)
    }

    private func factor(_ id: String, _ category: String?) -> FactorSpec {
        FactorSpec(id: id, name: id, version: "1.0.0", category: category,
                   source: FactorSource(type: "dsl", expression: "close"), tags: [], description: "", createdBy: "human:ui")
    }
}
