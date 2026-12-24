import Foundation

enum LabelKind: String, Decodable, Hashable {
    case factor, run
}

struct LabelKey: Hashable {
    let kind: LabelKind
    let id: String
}

struct ResearchLabel: Decodable, Equatable {
    let kind: LabelKind
    let id: String
    var tags: [String]
    var archived: Bool
    var archivedAt: String? = nil
    var archivedBy: String? = nil
    var updatedAt: String? = nil

    var key: LabelKey { LabelKey(kind: kind, id: id) }

    enum CodingKeys: String, CodingKey {
        case kind, id, tags, archived
        case archivedAt = "archived_at"
        case archivedBy = "archived_by"
        case updatedAt = "updated_at"
    }
}

enum LabelTagValidation: Error, Equatable {
    case count, length, characters

    // Unicode White_Space, as used by Rust's str::trim.
    private static let whitespace = CharacterSet(charactersIn:
        "\u{0009}\u{000A}\u{000B}\u{000C}\u{000D}\u{0020}\u{0085}\u{00A0}\u{1680}\u{2000}\u{2001}\u{2002}\u{2003}\u{2004}\u{2005}\u{2006}\u{2007}\u{2008}\u{2009}\u{200A}\u{2028}\u{2029}\u{202F}\u{205F}\u{3000}"
    )

    static func validate(_ tags: [String]) throws -> [String] {
        guard tags.count <= 32 else { throw Self.count }
        var seen: Set<[UInt8]> = []
        return try tags.compactMap { raw in
            let tag = raw.trimmingCharacters(in: whitespace)
            guard (1...32).contains(tag.unicodeScalars.count) else { throw Self.length }
            guard !raw.unicodeScalars.contains(where: {
                $0 == "," || $0.properties.generalCategory == .control
            }) else { throw Self.characters }
            return seen.insert(Array(tag.lowercased().utf8)).inserted ? tag : nil
        }
    }
}

enum LabelEdit {
    case add(String), remove(String), archive(Bool)

    func applying(to label: ResearchLabel) throws -> ResearchLabel {
        var result = label
        switch self {
        case .add(let tag):
            result.tags = try LabelTagValidation.validate(label.tags + [tag])
        case .remove(let tag):
            result.tags.removeAll { LabelTagValidation.matches($0, tag) }
        case .archive(let archived):
            result.archived = archived
            result.archivedAt = nil
            result.archivedBy = archived ? "human" : nil
        }
        return result
    }
}

extension LabelTagValidation {
    static func matches(_ lhs: String, _ rhs: String) -> Bool {
        lhs.lowercased().utf8.elementsEqual(rhs.lowercased().utf8)
    }
}

protocol SidebarItem {
    var labelKey: LabelKey { get }
    var sidebarName: String { get }
}

extension FactorSpec: SidebarItem {
    var labelKey: LabelKey { LabelKey(kind: .factor, id: id) }
    var sidebarName: String { name }
}

extension BacktestRunSummary: SidebarItem {
    var labelKey: LabelKey { LabelKey(kind: .run, id: runId) }
    var sidebarName: String { strategyName }
}

enum SidebarFilter {
    static func apply<Item: SidebarItem>(_ items: [Item], _ labels: [LabelKey: ResearchLabel],
                                         query: String, tag: String?) -> (visible: [Item], archived: [Item]) {
        let query = query.trimmingCharacters(in: .whitespacesAndNewlines).lowercased()
        var visible: [Item] = []
        var archived: [Item] = []
        for item in items {
            let label = labels[item.labelKey]
            let tags = label?.tags.map { $0.lowercased() } ?? []
            if let tag, !(label?.tags.contains { LabelTagValidation.matches($0, tag) } ?? false) { continue }
            if !query.isEmpty,
               !item.sidebarName.lowercased().contains(query),
               !item.labelKey.id.lowercased().contains(query),
               !tags.contains(where: { $0.contains(query) }) { continue }
            if label?.archived == true {
                archived.append(item)
            } else {
                visible.append(item)
            }
        }
        return (visible, archived)
    }

    static func tags<Item: SidebarItem>(in items: [Item], labels: [LabelKey: ResearchLabel]) -> [String] {
        var seen: Set<[UInt8]> = []
        return items.flatMap { labels[$0.labelKey]?.tags ?? [] }
            .filter { seen.insert(Array($0.lowercased().utf8)).inserted }
            .sorted { $0.localizedStandardCompare($1) == .orderedAscending }
    }
}
