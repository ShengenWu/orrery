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

/// Apple Weather-inspired atmospheric backdrop that subtly shifts hue with strategy regime,
/// giving Liquid Glass navigation and floating controls real color & luminance to refract.
struct AtmosphericBackground: View {
    @Environment(\.colorScheme) private var scheme
    var accentMood: Mood = .neutral

    enum Mood {
        case positive
        case negative
        case neutral
    }

    var body: some View {
        ZStack {
            LinearGradient(
                colors: baseGradient,
                startPoint: .topLeading,
                endPoint: .bottomTrailing
            )

            RadialGradient(
                colors: [topGlow.opacity(scheme == .dark ? 0.34 : 0.24), .clear],
                center: UnitPoint(x: 0.22, y: 0.08),
                startRadius: 20,
                endRadius: 560
            )

            RadialGradient(
                colors: [secondaryGlow.opacity(scheme == .dark ? 0.20 : 0.14), .clear],
                center: UnitPoint(x: 0.85, y: 0.78),
                startRadius: 30,
                endRadius: 520
            )
        }
        .ignoresSafeArea()
    }

    private var baseGradient: [Color] {
        if scheme == .dark {
            return [
                Color(red: 0.055, green: 0.075, blue: 0.125),
                Color(red: 0.045, green: 0.058, blue: 0.095),
                Color(red: 0.035, green: 0.042, blue: 0.068)
            ]
        } else {
            return [
                Color(red: 0.90, green: 0.935, blue: 0.975),
                Color(red: 0.94, green: 0.955, blue: 0.985),
                Color(red: 0.96, green: 0.97, blue: 0.99)
            ]
        }
    }

    private var topGlow: Color {
        switch accentMood {
        case .positive: return Color(red: 0.10, green: 0.78, blue: 0.72)
        case .negative: return Color(red: 0.92, green: 0.38, blue: 0.34)
        case .neutral: return Color(red: 0.22, green: 0.56, blue: 0.98)
        }
    }

    private var secondaryGlow: Color {
        switch accentMood {
        case .positive: return Color(red: 0.25, green: 0.45, blue: 0.95)
        case .negative: return Color(red: 0.45, green: 0.28, blue: 0.78)
        case .neutral: return Color(red: 0.42, green: 0.35, blue: 0.88)
        }
    }
}

/// Apple Weather-style translucent Bento module: crisp uppercase eyebrow + thin specular rim,
/// floating gently above the atmospheric canvas without abusing Liquid Glass on content layers.
struct WeatherBentoCard<Content: View>: View {
    @Environment(\.colorScheme) private var scheme
    let title: String
    let systemImage: String
    var trailing: String? = nil
    @ViewBuilder let content: () -> Content

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            HStack(spacing: 6) {
                Image(systemName: systemImage)
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.secondary)
                Text(title.uppercased())
                    .font(.caption2.weight(.semibold))
                    .tracking(0.7)
                    .foregroundStyle(.secondary)
                Spacer()
                if let trailing {
                    Text(trailing)
                        .font(.caption2.monospaced())
                        .foregroundStyle(.tertiary)
                }
            }
            content()
        }
        .padding(16)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .fill(scheme == .dark ? Color.white.opacity(0.055) : Color.white.opacity(0.68))
        )
        .overlay(
            RoundedRectangle(cornerRadius: 20, style: .continuous)
                .strokeBorder(
                    LinearGradient(
                        colors: [
                            Color.white.opacity(scheme == .dark ? 0.16 : 0.85),
                            Color.white.opacity(scheme == .dark ? 0.04 : 0.25)
                        ],
                        startPoint: .topLeading,
                        endPoint: .bottomTrailing
                    ),
                    lineWidth: 1
                )
        )
    }
}

/// Apple Weather-style horizontal gradient gauge bar with glowing indicator dot.
struct WeatherRangeGauge: View {
    let value: Double // normalized 0...1
    let gradient: [Color]

    var body: some View {
        GeometryReader { geo in
            let clamped = min(max(value, 0), 1)
            ZStack(alignment: .leading) {
                Capsule()
                    .fill(.primary.opacity(0.10))
                    .frame(height: 6)
                Capsule()
                    .fill(LinearGradient(colors: gradient, startPoint: .leading, endPoint: .trailing))
                    .frame(height: 6)
                Circle()
                    .fill(.white)
                    .frame(width: 10, height: 10)
                    .shadow(color: .black.opacity(0.35), radius: 2, y: 1)
                    .offset(x: max(0, geo.size.width * clamped - 5))
            }
        }
        .frame(height: 10)
    }
}

struct SettingsView: View {
    @AppStorage("appearanceMode") private var appearanceRaw: String = AppearanceMode.dark.rawValue
    @AppStorage("engineURL") private var engineURL: String = "http://127.0.0.1:17321"

    var body: some View {
        Form {
            Section("外观") {
                Picker("主题模式", selection: $appearanceRaw) {
                    ForEach(AppearanceMode.allCases) { mode in
                        Text(mode.label).tag(mode.rawValue)
                    }
                }
                .pickerStyle(.segmented)
                Text("默认深色金融终端模式；切换后会即时同步更新主画布、图表与 K 线主题。")
                    .font(.caption)
                    .foregroundStyle(.secondary)
            }

            Section("Rust 引擎连接") {
                TextField("Engine URL", text: $engineURL)
                    .font(.body.monospaced())
            }
        }
        .formStyle(.grouped)
        .frame(width: 440, height: 220)
    }
}
