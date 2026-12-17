import SwiftUI

enum AppearanceMode: String, CaseIterable, Identifiable {
    case dark = "dark"
    case light = "light"
    case system = "system"

    var id: String { rawValue }

    var label: String {
        switch self {
        case .dark: return "深色"
        case .light: return "浅色"
        case .system: return "跟随系统"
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

// MARK: - Design tokens

/// One small palette used everywhere, so colors carry meaning instead of decoration:
/// strategy = accent blue, benchmark = gray, gain = green, loss = red, caution = orange.
enum QB {
    static let strategy = Color.accentColor
    static let benchmark = Color.secondary
    static let gain = Color(red: 0.20, green: 0.70, blue: 0.47)
    static let loss = Color(red: 0.90, green: 0.33, blue: 0.31)
    static let caution = Color.orange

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

    static let dateParser: DateFormatter = ISO8601DateFormatter.yyyyMMdd

    static func date(_ s: String) -> Date? { dateParser.date(from: s) }
}

// MARK: - Verdict

/// Human-readable verdict, replacing the old uppercase capsule badge.
struct VerdictLabel: View {
    let verdict: String

    var body: some View {
        HStack(spacing: 5) {
            Circle().fill(color).frame(width: 7, height: 7)
            Text(title)
        }
        .font(.callout)
        .foregroundStyle(.secondary)
    }

    var title: String {
        switch verdict {
        case "supported": return "结论成立"
        case "unsupported": return "结论不成立"
        case "insufficient_evidence": return "证据不足"
        case "unreviewed": return "未审核"
        default: return verdict.replacingOccurrences(of: "_", with: " ")
        }
    }

    var color: Color {
        switch verdict {
        case "supported": return QB.gain
        case "unsupported": return QB.loss
        case "insufficient_evidence": return QB.caution
        default: return .gray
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
                Text(title)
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

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(label).font(.callout).foregroundStyle(.secondary)
            Text(value)
                .font(.system(size: 26, weight: .semibold).monospacedDigit())
                .foregroundStyle(color)
                .lineLimit(1)
                .minimumScaleFactor(0.7)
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

    var body: some View {
        Text(text)
            .font(mono ? .callout.monospaced() : .callout.monospacedDigit())
            .foregroundStyle(.secondary)
            .padding(.horizontal, 9)
            .padding(.vertical, 3)
            .overlay(Capsule().strokeBorder(.separator))
    }
}
