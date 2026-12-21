import Foundation

enum FactorCategory {
    struct Entry {
        let key: String
        let name: String
    }

    struct Group: Identifiable {
        let id: Data
        let tag: String
        let factors: [FactorSpec]
    }

    enum InputError: LocalizedError {
        case controlCharacter
        case tooLong

        var errorDescription: String? {
            switch self {
            case .controlCharacter: return "分类不能包含换行或控制字符"
            case .tooLong: return "分类最多 32 个字符"
            }
        }
    }

    static let presets: [Entry] = [
        .init(key: "momentum", name: "动量"),
        .init(key: "reversal", name: "反转"),
        .init(key: "trend", name: "趋势"),
        .init(key: "volatility", name: "波动率"),
        .init(key: "value", name: "价值"),
        .init(key: "quality", name: "质量"),
        .init(key: "fundamental", name: "基本面"),
        .init(key: "growth", name: "成长"),
        .init(key: "size", name: "规模"),
        .init(key: "liquidity", name: "流动性"),
        .init(key: "microstructure", name: "微观结构"),
        .init(key: "sentiment", name: "情绪"),
        .init(key: "event", name: "事件"),
        .init(key: "custom", name: "自定义"),
    ]

    static let known = presets + [
        .init(key: "volume", name: "成交量"),
        .init(key: "mean_reversion", name: "反转"),
        .init(key: "carry", name: "套息"),
        .init(key: "macro", name: "宏观"),
        .init(key: "technical", name: "技术"),
    ]

    static func name(_ tag: String) -> String {
        known.first { $0.key == tag }?.name ?? tag
    }

    static func validatedTag(_ input: String) throws -> String? {
        guard !input.unicodeScalars.contains(where: {
            $0.properties.generalCategory == .control || CharacterSet.newlines.contains($0)
        }) else { throw InputError.controlCharacter }
        let tag = input.trimmingCharacters(in: .whitespaces)
        guard tag.count <= 32 else { throw InputError.tooLong }
        return tag.isEmpty ? nil : tag
    }

    static func groups(_ factors: [FactorSpec]) -> [Group] {
        Dictionary(grouping: factors, by: { Data($0.categoryTag.utf8) })
            .map { Group(id: $0.key, tag: String(decoding: $0.key, as: UTF8.self), factors: $0.value) }
            .sorted { lhs, rhs in
                let lhsOrder = known.firstIndex { $0.key == lhs.tag } ?? known.count
                let rhsOrder = known.firstIndex { $0.key == rhs.tag } ?? known.count
                if lhsOrder != rhsOrder { return lhsOrder < rhsOrder }
                let order = lhs.tag.localizedStandardCompare(rhs.tag)
                if order != .orderedSame { return order == .orderedAscending }
                return lhs.id.lexicographicallyPrecedes(rhs.id)
            }
    }
}
