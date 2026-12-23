import SwiftUI

struct CreatorBadge: View {
    enum Style { case sidebar, detail }

    let creator: String
    var style: Style = .sidebar

    static func displayName(_ raw: String) -> String? {
        let name = raw.trimmingCharacters(in: .whitespacesAndNewlines)
        let key = name.lowercased()
        if key == "agent" || key.hasPrefix("agent:") || key == "import:agent" { return "Agent" }
        if ["", "user", "engine", "python", "import", "qb bench", "test", "fixture"].contains(key)
            || key.hasPrefix("human:") || key.hasPrefix("system:") || key.hasPrefix("import:") {
            return nil
        }
        return name
    }

    var body: some View {
        if let name = Self.displayName(creator) {
            Text(verbatim: name)
                .font(.system(size: style == .sidebar ? 11 : 12, weight: .medium))
                .lineLimit(1)
                .truncationMode(.tail)
                .foregroundStyle(Color.accentColor)
                .padding(.horizontal, 6)
                .padding(.vertical, 2)
                .background(Color.accentColor.opacity(0.12), in: RoundedRectangle(cornerRadius: 5, style: .continuous))
                .frame(maxWidth: style == .sidebar ? 120 : 180, alignment: .leading)
                .fixedSize(horizontal: true, vertical: false)
        }
    }
}
