import SwiftUI

/// A faint, slowly turning ring of color around the window while an Agent is working.
struct AgentGlow: View {
    static let colors: [Color] = [
        Color(red: 0.36, green: 0.55, blue: 1.00),
        Color(red: 0.66, green: 0.42, blue: 1.00),
        Color(red: 1.00, green: 0.42, blue: 0.70),
        Color(red: 1.00, green: 0.62, blue: 0.30),
        Color(red: 0.30, green: 0.85, blue: 0.80),
        Color(red: 0.36, green: 0.55, blue: 1.00),
    ]

    var body: some View {
        TimelineView(.animation) { ctx in
            let t = ctx.date.timeIntervalSinceReferenceDate
            let gradient = AngularGradient(colors: Self.colors, center: .center,
                                           angle: .degrees((t * 36).truncatingRemainder(dividingBy: 360)))
            ZStack {
                // Wide, blurred haze reaching into the window.
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .strokeBorder(gradient, lineWidth: 14)
                    .blur(radius: 22)
                    .opacity(0.55)
                // Thin edge line.
                RoundedRectangle(cornerRadius: 16, style: .continuous)
                    .strokeBorder(gradient, lineWidth: 2)
                    .blur(radius: 1.5)
                    .opacity(0.6)
            }
        }
        .ignoresSafeArea()
        .allowsHitTesting(false)
        .accessibilityHidden(true)
    }
}
