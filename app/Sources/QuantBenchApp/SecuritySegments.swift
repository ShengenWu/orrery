import SwiftUI

struct InstrumentPage: Decodable {
    let source, snapshot: String
    let items: [Item]
    let ambiguous: Bool
    struct Item: Decodable, Hashable {
        let segment_id, matched_symbol, matched_start, matched_end, reason: String
        let identity_evidence: [Evidence]?
        struct Evidence: Decodable, Hashable { let company_name: String? }

        var company: String? {
            let names = Set((identity_evidence ?? []).compactMap { $0.company_name }.filter { !$0.isEmpty })
            return names.count == 1 ? names.first : nil
        }
    }

    func selections() -> [SegmentSelection] {
        let groups = Dictionary(grouping: items, by: \.matched_symbol)
        return items.map { item in
            let peers = groups[item.matched_symbol] ?? []
            let latest = peers.map(\.matched_end).max()
            let tied = ambiguous || peers.filter { $0.matched_end == latest }.count > 1
            return SegmentSelection(source: source, snapshot: snapshot, item: item,
                                    current: !tied && item.matched_end == latest, ambiguous: tied)
        }
    }
}

struct SegmentSelection: Hashable {
    let source, snapshot: String
    let item: InstrumentPage.Item
    let current: Bool
    var ambiguous = false
    var currentOnly = false

    var id: String { "\(source)/\(snapshot)/\(item.segment_id)" }
}

struct SegmentGaps: Decodable {
    let snapshot, symbol: String
    let gaps: [Gap]
    struct Gap: Decodable {
        let left_id, right_id, hint: String?
        let whole_months, missing_calendar_days: Int?
    }
}

struct SegmentBreak: Codable, Hashable {
    let index: Int
    let duration: String
    var warning: String {
        duration.isEmpty ? String(localized: "行情中断，前后疑似不同公司")
            : String(localized: "行情中断 \(duration)，前后疑似不同公司")
    }

    init(index: Int, gap: SegmentGaps.Gap) {
        self.index = index
        if let months = gap.whole_months, months > 0 {
            duration = months == 1 ? String(localized: "1 个月") : String(localized: "\(months) 个月")
        } else if let days = gap.missing_calendar_days, days > 0 {
            duration = days == 1 ? String(localized: "1 天") : String(localized: "\(days) 天")
        } else {
            duration = ""
        }
    }
}

struct SegmentChart: Decodable {
    let source, snapshot, segment_id, timeframe: String
    let candles: [OhlcvBar]
    let sub_series: [SubSeries]
    let disputed_ranges: [[String]]
}

extension EngineClient {
    func searchSegments(source: String, query: String) async throws -> InstrumentPage {
        let page: InstrumentPage = try await getQuery("/api/v2/sources/\(source)/instruments", [
            .init(name: "q", value: query), .init(name: "limit", value: "200")
        ])
        guard page.source == source else { throw URLError(.badServerResponse) }
        return page
    }

    func matchingSegments(source: String, query: String) async throws -> [SegmentSelection] {
        let page = try await searchSegments(source: source, query: query)
        if !page.items.isEmpty || query.contains(":") { return page.selections() }
        // V2 matches ticker prefixes. Resolve V1 name matches back to snapshot-bound V2 IDs.
        let names = try await searchInstruments(sourceId: source, query: query, limit: 15)
        var results: [SegmentSelection] = []
        for match in names {
            try Task.checkCancellation()
            let exact = try await searchSegments(source: source, query: match.id)
            results += exact.selections().filter { $0.item.matched_symbol == match.id }
        }
        return results
    }

    func segmentBundle(_ selection: SegmentSelection, timeframe: String, timezone: String,
                       factor: String?) async throws -> ChartBundle {
        let base = "/api/v2/sources/\(selection.source)"
        let snapshot = URLQueryItem(name: "snapshot", value: selection.snapshot)
        let symbol = selection.item.matched_symbol
        let id = selection.item.segment_id
        func chart(_ key: String, factor: String? = nil) async throws -> SegmentChart {
            var query = [snapshot, URLQueryItem(name: "timeframe", value: timeframe)]
            if let factor { query.append(.init(name: "factor_id", value: factor)) }
            let result: SegmentChart = try await getQuery("\(base)/segments/\(key)/chart", query)
            guard result.segment_id == key, result.snapshot == selection.snapshot,
                  result.source == selection.source, result.timeframe == timeframe else {
                throw NSError(domain: "QuantBenchEngine", code: 409)
            }
            return result
        }

        let selected = try await chart(id, factor: factor)
        var bundle = ChartBundle(segment: selected, symbol: symbol, timezone: timezone)
        guard selection.current, !selection.currentOnly else { return bundle }
        let ranges: SegmentGaps = try await getQuery("\(base)/gaps", [snapshot, .init(name: "symbol", value: symbol)])
        guard ranges.snapshot == selection.snapshot, ranges.symbol == symbol else {
            throw NSError(domain: "QuantBenchEngine", code: 409)
        }
        // Confirmed owner changes stay separate. Only an inferred break gets historical context.
        guard let gap = ranges.gaps.last(where: {
            $0.right_id == id && $0.hint == "possible_reuse" && $0.left_id != id
        }), let left = gap.left_id else { return bundle }
        let previous = try await chart(left)
        guard let end = previous.candles.last, let start = selected.candles.first, end.time < start.time else {
            return bundle
        }
        bundle.segmentBreak = SegmentBreak(index: previous.candles.count, gap: gap)
        bundle.candles = previous.candles + selected.candles
        // The factor belongs to the selected segment only. Never extend it into the previous owner.
        return bundle
    }
}

struct SegmentNotice: View {
    let gap: SegmentBreak?
    let showCurrent: (() -> Void)?

    var body: some View {
        HStack(spacing: 10) {
            Image(systemName: "exclamationmark.circle.fill")
            Text(gap?.warning ?? String(localized: "标的身份待核实，已隐藏存疑期间的行情"))
                .fontWeight(.semibold)
            Spacer()
            if let showCurrent {
                Button("只看当前公司", action: showCurrent)
                    .buttonStyle(.bordered).buttonBorderShape(.roundedRectangle)
            }
        }
        .foregroundStyle(QB.caution)
        .padding(.horizontal, 14).padding(.vertical, 8)
        .background(QB.caution.opacity(0.1), in: RoundedRectangle(cornerRadius: 8))
        .overlay(RoundedRectangle(cornerRadius: 8).stroke(QB.caution.opacity(0.4)))
    }
}

struct SegmentLimitations: View {
    let reasons: [String]

    static func explanation(_ reason: String) -> String? {
        let fields = reason.split(separator: " ")
        guard let code = fields.first, code == "segment_identity_disputed" || code == "segment_gap_liquidation"
        else { return nil }
        let label = QB.formatTradeReason(String(code))
        guard fields.count >= 4 else { return label }
        return "\(fields[1])  \(fields[3])  \(label)"
    }

    var body: some View {
        let messages = reasons.compactMap(Self.explanation)
        ForEach(messages.indices, id: \.self) { index in
            Label(messages[index], systemImage: "exclamationmark.circle").foregroundStyle(QB.caution)
        }
    }
}
