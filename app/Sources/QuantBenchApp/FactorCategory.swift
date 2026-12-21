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
            case .controlCharacter: return String(localized: "分类不能包含换行或控制字符")
            case .tooLong: return String(localized: "分类最多 32 个字符")
            }
        }
    }

    static let presets: [Entry] = [
        .init(key: "momentum", name: String(localized: "动量")),
        .init(key: "reversal", name: String(localized: "反转")),
        .init(key: "trend", name: String(localized: "趋势")),
        .init(key: "volatility", name: String(localized: "波动率")),
        .init(key: "value", name: String(localized: "价值")),
        .init(key: "quality", name: String(localized: "质量")),
        .init(key: "fundamental", name: String(localized: "基本面")),
        .init(key: "growth", name: String(localized: "成长")),
        .init(key: "size", name: String(localized: "规模")),
        .init(key: "liquidity", name: String(localized: "流动性")),
        .init(key: "microstructure", name: String(localized: "微观结构")),
        .init(key: "sentiment", name: String(localized: "情绪")),
        .init(key: "event", name: String(localized: "事件")),
        .init(key: "custom", name: String(localized: "自定义")),
    ]

    static let known = presets + [
        .init(key: "volume", name: String(localized: "成交量")),
        .init(key: "mean_reversion", name: String(localized: "反转")),
        .init(key: "carry", name: String(localized: "套息")),
        .init(key: "macro", name: String(localized: "宏观")),
        .init(key: "technical", name: String(localized: "技术")),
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
