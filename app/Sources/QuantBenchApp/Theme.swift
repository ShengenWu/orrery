import SwiftUI
import os

enum AppearanceMode: String, CaseIterable, Identifiable {
    case dark = "dark"
    case light = "light"
    case system = "system"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .dark: return String(localized: "深色")
        case .light: return String(localized: "浅色")
        case .system: return String(localized: "跟随系统")
        }
    }

    var preferredColorScheme: ColorScheme? {
        switch self {
        case .dark: return .dark
        case .light: return .light
        case .system: return nil
        }
    }
}

enum PriceColorMode: String, CaseIterable, Identifiable {
    case greenUp = "green_up"
    case redUp = "red_up"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .greenUp: return String(localized: "绿涨红跌")
        case .redUp: return String(localized: "红涨绿跌")
        }
    }

    static let green = Color(red: 0.20, green: 0.70, blue: 0.47)
    static let red = Color(red: 0.90, green: 0.33, blue: 0.31)
    static let greenHex = "#33b378"
    static let redHex = "#e6544f"

    var gainColor: Color { self == .greenUp ? Self.green : Self.red }
    var lossColor: Color { self == .greenUp ? Self.red : Self.green }
    var upHex: String { self == .greenUp ? Self.greenHex : Self.redHex }
    var downHex: String { self == .greenUp ? Self.redHex : Self.greenHex }
}

// MARK: - Design tokens

/// One small palette used everywhere, so colors carry meaning instead of decoration:
/// strategy = accent blue, benchmark = gray, gain/loss follow market up/down convention,
/// while system health/errors always stay semantic green/red.
enum QB {
    static let strategy = Color.accentColor
    static let benchmark = Color.secondary
    static let caution = Color.orange
    static let statusOk = PriceColorMode.green
    static let statusError = PriceColorMode.red
    static let cardRadius: CGFloat = 12

    static var priceMode: PriceColorMode {
        let raw = UserDefaults.standard.string(forKey: "priceColorMode") ?? PriceColorMode.greenUp.rawValue
        return PriceColorMode(rawValue: raw) ?? .greenUp
    }

    static var gain: Color { priceMode.gainColor }
    static var loss: Color { priceMode.lossColor }

    static func signColor(_ v: Double) -> Color { v >= 0 ? gain : loss }

    static func pct(_ v: Double, digits: Int = 2) -> String {
        String(format: "%.\(digits)f%%", v * 100)
    }

    static func signedPct(_ v: Double, digits: Int = 2) -> String {
        String(format: "%+.\(digits)f%%", v * 100)
    }

    static func num(_ v: Double, digits: Int = 2) -> String {
        String(format: "%.\(digits)f", v)
    }

    private static let tradeReasons = [
        "segment_identity_disputed": String(localized: "标的身份存疑，已冻结持仓"),
        "segment_gap_liquidation": String(localized: "行情长期中断，已清仓"),
        "entry_rank": String(localized: "排序入选"), "entry_rule": String(localized: "规则入场"), "buffer_keep": String(localized: "缓冲持有"),
        "rebalance_exit": String(localized: "调仓离场"), "rule_exit": String(localized: "规则离场"), "stop": String(localized: "止损触发"),
        "limit": String(localized: "限价触发"), "scale_add": String(localized: "加仓"), "scale_reduce": String(localized: "减仓"), "overlay": String(localized: "敞口调节"),
        "budget": String(localized: "预算约束"), "drift": String(localized: "漂移调仓"), "liquidation": String(localized: "保证金强平"), "subprocess": String(localized: "子进程策略")
    ]

    static func formatTradeReason(_ raw: String?) -> String {
        guard let raw, !raw.isEmpty else { return "—" }
        let parts = raw.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
        guard let label = tradeReasons[String(parts[0])] else { return raw }
        guard parts.count == 2 else { return label }
        let index = parts[1]
        guard !index.isEmpty, index.utf8.allSatisfy({ (48...57).contains($0) }) else { return raw }
        return "\(label) #\(index)"
    }

    static func tradeDirection(_ trade: TradeRecord) -> String {
        let before = abs(trade.weightBefore) < 1e-12 ? 0 : trade.weightBefore
        let after = abs(trade.weightAfter) < 1e-12 ? 0 : trade.weightAfter
        let direction: String
        switch trade.side {
        case "buy" where before == 0 && after > 0: direction = String(localized: "开多")
        case "buy" where before > 0 && after > before: direction = String(localized: "加多")
        case "buy" where before < after && after < 0: direction = String(localized: "减空")
        case "buy" where before < 0 && after == 0: direction = String(localized: "平空")
        case "buy" where before < 0 && after > 0: direction = String(localized: "买")
        case "sell" where before > after && after > 0: direction = String(localized: "减多")
        case "sell" where before > 0 && after == 0: direction = String(localized: "平多")
        case "sell" where before == 0 && after < 0: direction = String(localized: "开空")
        case "sell" where after < before && before < 0: direction = String(localized: "加空")
        case "sell" where before > 0 && after < 0: direction = String(localized: "卖")
        default: direction = "—"
        }
        return trade.partial == true ? String(localized: "\(direction)（部分成交）") : direction
    }

    static func equitySampleIndices(
        _ points: [EquityPoint], preserving series: [KeyPath<EquityPoint, Double>] = [\.equity]
    ) -> [Int] {
        let limit = 500
        guard points.count > limit else { return Array(points.indices) }
        let bucketCount = (limit - 2) / (2 * series.count)
        let interiorCount = points.count - 2
        var selected = [0]
        for bucket in 0..<bucketCount {
            let start = 1 + bucket * interiorCount / bucketCount
            let end = 1 + (bucket + 1) * interiorCount / bucketCount
            var extrema: Set<Int> = []
            for path in series {
                var low = start
                var high = start
                for index in (start + 1)..<end {
                    let value = points[index][keyPath: path]
                    if value < points[low][keyPath: path] { low = index }
                    if value > points[high][keyPath: path] { high = index }
                }
                extrema.insert(low)
                extrema.insert(high)
            }
            selected.append(contentsOf: extrema.sorted())
        }
        selected.append(points.count - 1)
        return selected
    }

    static let dateParser: DateFormatter = {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.calendar = Calendar(identifier: .gregorian)
        formatter.timeZone = utc
        formatter.isLenient = false
        formatter.dateFormat = "yyyy-MM-dd"
        return formatter
    }()

    private static let localDateFormatter: DateFormatter = {
        let formatter = DateFormatter()
        formatter.locale = Locale(identifier: "en_US_POSIX")
        formatter.calendar = Calendar(identifier: .gregorian)
        formatter.timeZone = .current
        formatter.dateFormat = "yyyy-MM-dd"
        return formatter
    }()

    static func localToday(now: Date = Date()) -> String {
        localDateFormatter.string(from: now)
    }

    private static let barTime = Date.ISO8601FormatStyle()
    private static let fractionalBarTime = Date.ISO8601FormatStyle(includingFractionalSeconds: true)
    private static let utc = TimeZone(secondsFromGMT: 0)!
    enum BarTimeStyle: Equatable, Hashable {
        case date
        case intraday(TimeZone)

        init(timeframe: String?, timezone: String?) {
            switch timeframe {
            case nil, "", "1d", "1w": self = .date
            default: self = .intraday(timezone.flatMap(TimeZone.init(identifier:)) ?? QB.utc)
            }
        }
    }

    private static let barTimeFormatters = OSAllocatedUnfairLock(initialState: [BarTimeStyle: DateFormatter]())

    static func date(_ s: String) -> Date? {
        parseBarTime(s)
    }

    static func parseBarTime(_ s: String) -> Date? {
        if let parsed = s.utf8.withContiguousStorageIfAvailable({ bytes -> Date? in
            let end = bytes.count
            if end == 10 { return fastParseYMD(bytes) }
            guard end >= 20, bytes[10] == 84 else { return nil } // T
            let zulu = bytes[end - 1] == 90 // Z
            let zone = zulu ? end - 1 : end - 6
            guard zone >= 19,
                  zulu || ((bytes[zone] == 43 || bytes[zone] == 45) && bytes[end - 3] == 58) else { return nil }
            if zone == 19 { return try? barTime.parse(s) }
            guard zone > 20, bytes[19] == 46,
                  bytes[20..<zone].allSatisfy({ (48...57).contains($0) }) else { return nil }
            return try? fractionalBarTime.parse(s)
        }) { return parsed }
        if s.utf8.count == 10 { return dateParser.date(from: s)?.addingTimeInterval(12 * 60 * 60) }
        return (try? barTime.parse(s)) ?? (try? fractionalBarTime.parse(s))
    }

    static func formatBarTime(_ raw: String, timeframe: String? = "4h", timezone: String?) -> String {
        formatBarTime(raw, style: BarTimeStyle(timeframe: timeframe, timezone: timezone))
    }

    static func formatBarTime(_ raw: String, style: BarTimeStyle) -> String {
        guard raw.utf8.count != 10, let date = parseBarTime(raw) else { return raw }
        return formatBarTime(date, style: style)
    }

    static func formatBarTime(_ date: Date, style: BarTimeStyle) -> String {
        let formatter = barTimeFormatters.withLock { formatters in
            if let formatter = formatters[style] { return formatter }
            let formatter = DateFormatter()
            formatter.locale = Locale(identifier: "en_US_POSIX")
            switch style {
            case .date:
                formatter.timeZone = utc
                formatter.dateFormat = "yyyy-MM-dd"
            case .intraday(let zone):
                formatter.timeZone = zone
                formatter.dateFormat = "yyyy-MM-dd HH:mm"
            }
            formatters[style] = formatter
            return formatter
        }
        return formatter.string(from: date)
    }

    /// Fast pure-Swift parser for `YYYY-MM-DD`, anchored at 12:00 UTC.
    private static func fastParseYMD(_ buf: UnsafeBufferPointer<UInt8>) -> Date? {
        guard buf.count == 10, buf[4] == 45, buf[7] == 45 else { return nil }
        let d0 = Int(buf[0]) - 48, d1 = Int(buf[1]) - 48, d2 = Int(buf[2]) - 48, d3 = Int(buf[3]) - 48
        let m0 = Int(buf[5]) - 48, m1 = Int(buf[6]) - 48
        let a0 = Int(buf[8]) - 48, a1 = Int(buf[9]) - 48
        guard (0...9).contains(d0), (0...9).contains(d1), (0...9).contains(d2), (0...9).contains(d3),
              (0...9).contains(m0), (0...9).contains(m1),
              (0...9).contains(a0), (0...9).contains(a1) else { return nil }
        let y = d0 * 1000 + d1 * 100 + d2 * 10 + d3
        let m = m0 * 10 + m1
        let d = a0 * 10 + a1
        guard (1...12).contains(m), (1...31).contains(d) else { return nil }
        var yr = y
        if m <= 2 { yr -= 1 }
        let era = (yr >= 0 ? yr : yr - 399) / 400
        let yoe = yr - era * 400
        let mp = m + (m > 2 ? -3 : 9)
        let doy = (153 * mp + 2) / 5 + d - 1
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy
        let days = era * 146097 + doe - 719468
        return Date(timeIntervalSince1970: TimeInterval(days * 86400 + 43200))
    }
}

// MARK: - Verdict

/// Human-readable verdict, replacing the old uppercase capsule badge.
struct VerdictLabel: View {
    let verdict: String

    var body: some View {
        HStack(spacing: 5) {
            Circle().fill(color).frame(width: 7, height: 7)
            Text(verbatim: title)
        }
        .font(.callout)
        .foregroundStyle(.secondary)
    }

    var title: String {
        switch verdict {
        case "supported": return String(localized: "结论成立")
        case "unsupported": return String(localized: "结论不成立")
        case "insufficient_evidence": return String(localized: "证据不足")
        case "unreviewed": return String(localized: "未审核")
        default: return verdict.replacingOccurrences(of: "_", with: " ")
        }
    }

    var color: Color {
        switch verdict {
        case "supported": return QB.statusOk
        case "unsupported": return QB.statusError
        case "insufficient_evidence": return QB.caution
        default: return .gray
        }
    }
}

struct FormulaSurface: ViewModifier {
    @Environment(\.colorScheme) private var colorScheme

    func body(content: Content) -> some View {
        let shape = RoundedRectangle(cornerRadius: QB.cardRadius, style: .continuous)
        if colorScheme == .light {
            content
                .background(Color.black.opacity(0.05), in: shape)
        } else {
            content.background(.fill.quinary, in: shape)
        }
    }
}

extension View {
    func formulaSurface() -> some View {
        modifier(FormulaSurface())
    }

    /// The toolbar draws a hard line above a page with no scroll view at its top edge. An empty one behind it prevents that,
    /// but only while it can scroll and may show its indicator.
    func softToolbarEdge() -> some View {
        background {
            ScrollView { Color.clear.frame(height: 1) }
                .allowsHitTesting(false)
                .accessibilityHidden(true)
        }
    }
}

// MARK: - Panel

/// Plain content panel: a sentence-case title, optional trailing detail, and a quiet fill.
/// No icons, no gradient rims, no uppercase tracking.
struct Panel<Content: View, Accessory: View>: View {
    let title: String
    var detail: String? = nil
    @ViewBuilder let accessory: () -> Accessory
    @ViewBuilder let content: () -> Content

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(alignment: .firstTextBaseline) {
                Text(verbatim: title)
                    .font(.headline)
                if let detail {
                    Text(detail)
                        .font(.callout)
                        .foregroundStyle(.secondary)
                }
                Spacer(minLength: 8)
                accessory()
            }
            content()
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }
}

extension Panel where Accessory == EmptyView {
    init(title: String, detail: String? = nil, @ViewBuilder content: @escaping () -> Content) {
        self.title = title
        self.detail = detail
        self.accessory = { EmptyView() }
        self.content = content
    }
}

/// A labelled number: label above, value below. Used for every metric in the app.
struct Stat: View {
    let label: String
    let value: String
    var color: Color = .primary
    var help: String? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 3) {
            Text(label)
                .font(.caption)
                .foregroundStyle(.secondary)
            Text(value)
                .font(.title3.monospacedDigit().weight(.medium))
                .foregroundStyle(color)
        }
        .help(help ?? "")
    }
}

/// Small legend swatch for charts.
struct LegendItem: View {
    let label: String
    let color: Color
    var dashed: Bool = false

    var body: some View {
        HStack(spacing: 5) {
            if dashed {
                HStack(spacing: 2) {
                    ForEach(0..<3, id: \.self) { _ in
                        Capsule().fill(color).frame(width: 4, height: 2)
                    }
                }
            } else {
                Capsule().fill(color).frame(width: 14, height: 2.5)
            }
            Text(label)
        }
        .font(.caption)
        .foregroundStyle(.secondary)
    }
}

/// A number with its label, all tiles the same size: the page shows facts, not prose.
struct MetricTile: View {
    let label: String
    let value: String
    var color: Color = .primary
    var detail: String? = nil

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(.callout).foregroundStyle(.secondary)
            Text(value)
                .font(.system(size: 26, weight: .semibold).monospacedDigit())
                .foregroundStyle(color)
                .lineLimit(1)
                .minimumScaleFactor(0.7)
            if let detail {
                Text(detail).font(.caption).foregroundStyle(.secondary).lineLimit(1)
            }
        }
        .padding(14)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(.fill.quinary, in: RoundedRectangle(cornerRadius: 12, style: .continuous))
    }
}

/// A short fact (field, scope, window) in an outlined capsule.
struct FactTag: View {
    let text: String
    var mono = false
    var truncates = false

    @ViewBuilder var body: some View {
        if truncates {
            label.help(text)
        } else {
            label
        }
    }

    private var label: some View {
        Text(verbatim: text)
            .font(mono ? .callout.monospaced() : .callout.monospacedDigit())
            .foregroundStyle(.secondary)
            .lineLimit(1)
            .truncationMode(.middle)
            .fixedSize(horizontal: !truncates, vertical: false)
            .padding(.horizontal, 9)
            .padding(.vertical, 3)
            .overlay(RoundedRectangle(cornerRadius: 5).strokeBorder(.separator))
    }
}

/// Custom dual-candlestick vector glyph (two candles with upper and lower wicks) so the K-line
/// icon is unmistakable next to a line-chart strategy icon, with zero text needed.
struct CandlestickGlyph: View {
    var size: CGFloat = 18

    var body: some View {
        Canvas { ctx, canvasSize in
            let w = canvasSize.width
            let h = canvasSize.height
            let wickWidth = max(1.4, w * 0.085)
            let bodyWidth = w * 0.26
            let radius = bodyWidth * 0.28

            // Left candle (lower)
            let x1 = w * 0.29
            let wick1 = Path(CGRect(x: x1 - wickWidth / 2, y: h * 0.22, width: wickWidth, height: h * 0.68))
            let body1 = Path(roundedRect: CGRect(x: x1 - bodyWidth / 2, y: h * 0.40, width: bodyWidth, height: h * 0.34), cornerRadius: radius)
            ctx.fill(wick1, with: .foreground)
            ctx.fill(body1, with: .foreground)

            // Right candle (higher, hollow-stroked body for classic bull/bear contrast)
            let x2 = w * 0.71
            let topWick2 = Path(CGRect(x: x2 - wickWidth / 2, y: h * 0.08, width: wickWidth, height: h * 0.16))
            let botWick2 = Path(CGRect(x: x2 - wickWidth / 2, y: h * 0.62, width: wickWidth, height: h * 0.22))
            let bodyRect2 = CGRect(x: x2 - bodyWidth / 2, y: h * 0.24, width: bodyWidth, height: h * 0.38)
            let body2 = Path(roundedRect: bodyRect2, cornerRadius: radius)
            ctx.fill(topWick2, with: .foreground)
            ctx.fill(botWick2, with: .foreground)
            ctx.stroke(body2, with: .foreground, lineWidth: max(1.5, w * 0.09))
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

/// Custom floating 3-disc database vector glyph: crisp separated elliptical discs with open
/// air gaps between tiers instead of a heavy soup-can cylinder, matching Apple Tahoe monoline weight.
struct DatabaseGlyph: View {
    var size: CGFloat = 19

    var body: some View {
        Canvas { ctx, canvasSize in
            let w = canvasSize.width
            let h = canvasSize.height
            let cx = w * 0.50
            let rx = w * 0.36
            let ry = h * 0.13
            let line = max(1.5, w * 0.084)
            let style = StrokeStyle(lineWidth: line, lineCap: .round, lineJoin: .round)

            // Top disc (full ellipse with subtle inner tint for glass depth)
            let topRect = CGRect(x: cx - rx, y: h * 0.23 - ry, width: rx * 2, height: ry * 2)
            let topEllipse = Path(ellipseIn: topRect)
            var fillCtx = ctx
            fillCtx.opacity = 0.14
            fillCtx.fill(topEllipse, with: .foreground)
            ctx.stroke(topEllipse, with: .foreground, style: style)

            // Middle & bottom floating disc trays (short side rims + smooth bottom half-ellipse)
            for (rimTop, centerY) in [(h * 0.43, h * 0.50), (h * 0.69, h * 0.76)] {
                var tray = Path()
                tray.move(to: CGPoint(x: cx - rx, y: rimTop))
                tray.addLine(to: CGPoint(x: cx - rx, y: centerY))
                // Approximate bottom half of ellipse with two cubic Bézier quadrants
                let k: CGFloat = 0.55228475
                tray.addCurve(
                    to: CGPoint(x: cx, y: centerY + ry),
                    control1: CGPoint(x: cx - rx, y: centerY + ry * k),
                    control2: CGPoint(x: cx - rx * k, y: centerY + ry)
                )
                tray.addCurve(
                    to: CGPoint(x: cx + rx, y: centerY),
                    control1: CGPoint(x: cx + rx * k, y: centerY + ry),
                    control2: CGPoint(x: cx + rx, y: centerY + ry * k)
                )
                tray.addLine(to: CGPoint(x: cx + rx, y: rimTop))
                ctx.stroke(tray, with: .foreground, style: style)
            }
        }
        .frame(width: size, height: size)
        .accessibilityHidden(true)
    }
}

/// Trailing hover toggle on sidebar rows for zero-text multi-select comparison discovery.
struct HoverCompareToggle: View {
    let isIncluded: Bool
    let isVisible: Bool
    let action: () -> Void

    var body: some View {
        Button(action: action) {
            ZStack {
                Circle()
                    .strokeBorder(isIncluded ? Color.accentColor : Color.secondary.opacity(0.45), lineWidth: 1.4)
                    .background(Circle().fill(isIncluded ? Color.accentColor : Color.clear))
                Image(systemName: isIncluded ? "checkmark" : "plus")
                    .font(.system(size: 9, weight: .bold))
                    .foregroundStyle(isIncluded ? Color.white : Color.secondary)
            }
            .frame(width: 18, height: 18)
            .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .opacity(isVisible || isIncluded ? 1 : 0)
        .allowsHitTesting(isVisible || isIncluded)
        .help(isIncluded ? String(localized: "移出对比") : String(localized: "加入对比"))
    }
}

/// Color-coded removable entity chip at the top of comparison views.
struct CompareItemChip: View {
    let title: String
    let color: Color
    let onRemove: () -> Void

    var body: some View {
        HStack(spacing: 6) {
            Circle()
                .fill(color)
                .frame(width: 8, height: 8)
            Text(verbatim: title)
                .font(.callout.weight(.medium))
                .lineLimit(1)
            Button(action: onRemove) {
                Image(systemName: "xmark")
                    .font(.system(size: 9, weight: .bold))
                    .foregroundStyle(.secondary)
                    .frame(width: 16, height: 16)
                    .contentShape(Circle())
            }
            .buttonStyle(.plain)
            .help("移出对比")
        }
        .padding(.leading, 10)
        .padding(.trailing, 6)
        .padding(.vertical, 4)
        .background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 5))
    }
}
