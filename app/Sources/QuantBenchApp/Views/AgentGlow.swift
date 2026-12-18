import AppKit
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

    static var staticGradient: AngularGradient {
        AngularGradient(colors: colors, center: .center)
    }

    var body: some View {
        TimelineView(.periodic(from: .now, by: 1.0 / 30.0)) { ctx in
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

/// Small luminous dot shared by the brushed-range capsule and the Agent Ring so the human
/// perceives that both belong to the same Shared Gaze channel.
struct AgentGazeDot: View {
    var pulseToken: Int = 0
    @State private var pulsing = false

    var body: some View {
        ZStack {
            Circle()
                .stroke(AgentGlow.staticGradient, lineWidth: 1.4)
                .frame(width: 8, height: 8)
                .scaleEffect(pulsing ? 2.1 : 1.0)
                .opacity(pulsing ? 0.0 : 0.55)
            Circle()
                .fill(
                    LinearGradient(
                        colors: [AgentGlow.colors[0], AgentGlow.colors[1], AgentGlow.colors[4]],
                        startPoint: .topLeading,
                        endPoint: .bottomTrailing
                    )
                )
                .frame(width: 7, height: 7)
        }
        .onAppear { triggerRipple() }
        .onChange(of: pulseToken) { _, _ in triggerRipple() }
    }

    private func triggerRipple() {
        pulsing = false
        withAnimation(.easeOut(duration: 0.65)) {
            pulsing = true
        }
    }
}

/// Bottom-left 18pt / 2.2pt minimalist Agent Ring:
/// - No bulky 3D puck or drop shadow at rest;
/// - Subtle monochrome 18pt ring when unconfigured;
/// - Calm luminous 18pt iridescent ring when at least one Coding Agent has `quant-bench` MCP added;
/// - Smoothly turning 18pt ring while an Agent is actively calling MCP tools.
struct AgentRingButton: View {
    @EnvironmentObject var appState: AppState
    let isHovered: Bool
    @Binding var showCard: Bool
    @State private var gazeRipple = false

    private var isLit: Bool {
        appState.hasConfiguredAgentMCP || appState.agentWorking
    }

    var body: some View {
        Button {
            appState.refreshAgentMCPStatuses()
            withAnimation(.snappy(duration: 0.18)) {
                showCard.toggle()
            }
        } label: {
            ZStack {
                Circle()
                    .fill(.white.opacity(isHovered || showCard ? 0.09 : 0.0))
                    .frame(width: 28, height: 28)

                if gazeRipple {
                    Circle()
                        .stroke(AgentGlow.staticGradient, lineWidth: 1.5)
                        .frame(width: 18, height: 18)
                        .scaleEffect(gazeRipple ? 1.8 : 1.0)
                        .opacity(gazeRipple ? 0 : 0.8)
                }

                if appState.agentWorking {
                    TimelineView(.periodic(from: .now, by: 1.0 / 30.0)) { ctx in
                        let t = ctx.date.timeIntervalSinceReferenceDate
                        let grad = AngularGradient(
                            colors: AgentGlow.colors,
                            center: .center,
                            angle: .degrees((t * 36).truncatingRemainder(dividingBy: 360))
                        )
                        ZStack {
                            Circle()
                                .stroke(grad, lineWidth: 2.3)
                                .frame(width: 16.5, height: 16.5)
                                .blur(radius: 2.8)
                                .opacity(0.62)
                            Circle()
                                .strokeBorder(grad, lineWidth: 2.3)
                                .frame(width: 18, height: 18)
                        }
                    }
                } else if isLit {
                    ZStack {
                        Circle()
                            .stroke(AgentGlow.staticGradient, lineWidth: 2.2)
                            .frame(width: 16.5, height: 16.5)
                            .blur(radius: 2.6)
                            .opacity(isHovered || showCard ? 0.50 : 0.28)
                        Circle()
                            .strokeBorder(AgentGlow.staticGradient, lineWidth: 2.2)
                            .frame(width: 18, height: 18)
                            .opacity(isHovered || showCard ? 1.0 : 0.86)
                    }
                } else {
                    Circle()
                        .strokeBorder(Color.primary.opacity(isHovered || showCard ? 0.52 : 0.26), lineWidth: 2.0)
                        .frame(width: 18, height: 18)
                }
            }
            .frame(width: 32, height: 32)
            .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .fixedSize()
        .onChange(of: appState.gazePulseToken) { _, _ in
            guard isLit else { return }
            gazeRipple = false
            withAnimation(.easeOut(duration: 0.55)) {
                gazeRipple = true
            }
            Task { @MainActor in
                try? await Task.sleep(for: .milliseconds(600))
                gazeRipple = false
            }
        }
    }
}

/// Beakless floating glass card anchored next to the bottom-left Agent Ring.
/// Contains zero small explanatory helper labels.
struct AgentFloatingCard: View {
    @EnvironmentObject var appState: AppState
    @Binding var isPresented: Bool
    @State private var copiedAgent: CodingAgentKind?
    @State private var errorMsg: String?


    var body: some View {
        VStack(alignment: .leading, spacing: 14) {
            headerRow

            Divider()

            VStack(alignment: .leading, spacing: 8) {
                ForEach(appState.agentMCPStatuses) { item in
                    agentRow(item)
                }
            }

            if let errorMsg {
                Text(errorMsg)
                    .font(.callout)
                    .foregroundStyle(QB.statusError)
                    .fixedSize(horizontal: false, vertical: true)
            }

            Divider()

            viewportPillsRow

            if !appState.recentAgentActions.isEmpty {
                actionTrailRows
            }
        }
        .padding(16)
        .frame(width: 312)
        .background(
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .fill(.regularMaterial)
        )
        .overlay(
            RoundedRectangle(cornerRadius: 16, style: .continuous)
                .strokeBorder(
                    LinearGradient(
                        colors: [.white.opacity(0.24), .white.opacity(0.07), .white.opacity(0.13)],
                        startPoint: .top,
                        endPoint: .bottom
                    ),
                    lineWidth: 1
                )
                .allowsHitTesting(false)
        )
        .shadow(color: .black.opacity(0.38), radius: 22, y: 10)
        .background {
            Button("") {
                withAnimation(.snappy(duration: 0.16)) { isPresented = false }
            }
            .keyboardShortcut(.cancelAction)
            .opacity(0)
            .allowsHitTesting(false)
        }
    }

    private var headerRow: some View {
        HStack(spacing: 9) {
            if appState.hasConfiguredAgentMCP || appState.agentWorking {
                Circle()
                    .strokeBorder(AgentGlow.staticGradient, lineWidth: 1.8)
                    .frame(width: 11, height: 11)
                Text(appState.agentWorking
                     ? "Agent 正在工作\(appState.agentTool.map { " · \($0)" } ?? "")"
                     : "Agent 已就绪")
                    .font(.headline)
            } else {
                Circle()
                    .strokeBorder(.secondary.opacity(0.5), lineWidth: 1.5)
                    .frame(width: 11, height: 11)
                Text("接入 Coding Agent")
                    .font(.headline)
            }
            Spacer()
        }
    }

    private func agentRow(_ item: AgentMCPStatus) -> some View {
        HStack(spacing: 8) {
            Circle()
                .fill(item.isMCPConfigured ? QB.statusOk : Color.secondary.opacity(item.isAgentInstalled ? 0.35 : 0.15))
                .frame(width: 7, height: 7)

            Text(item.kind.displayName)
                .font(.body.weight(item.isMCPConfigured ? .medium : .regular))
                .foregroundStyle(item.isAgentInstalled || item.isMCPConfigured ? .primary : .secondary)

            Spacer()

            if item.isMCPConfigured {
                Image(systemName: "checkmark")
                    .font(.callout.weight(.semibold))
                    .foregroundStyle(QB.statusOk)
                    .frame(height: 22)
            } else {
                Button("添加") {
                    install(item.kind)
                }
                .buttonStyle(.bordered)
                .controlSize(.small)
            }

            Button {
                copySnippet(item.kind)
            } label: {
                Image(systemName: copiedAgent == item.kind ? "checkmark" : "doc.on.doc")
                    .font(.callout)
                    .foregroundStyle(copiedAgent == item.kind ? QB.statusOk : .secondary)
                    .frame(width: 24, height: 22)
                    .contentShape(Rectangle())
            }
            .buttonStyle(.plain)
            .help("复制 \(item.kind.displayName) MCP 配置")
        }
    }

    private var viewportPillsRow: some View {
        HStack(spacing: 6) {
            FactTag(text: appState.selectedTab.title)
            if appState.selectedTab == .chart {
                FactTag(text: appState.selectedSymbol, mono: true)
                if let b = appState.brushedRange, b.count == 2 {
                    FactTag(text: "\(b[0]) – \(b[1])")
                }
            } else if appState.selectedTab == .factors, let fid = appState.selectedFactorId {
                FactTag(text: fid, mono: true)
            } else if appState.selectedTab == .strategies, let run = appState.selectedRun {
                FactTag(text: run.strategyName)
            }
        }
    }

    private var actionTrailRows: some View {
        VStack(alignment: .leading, spacing: 4) {
            ForEach(appState.recentAgentActions.prefix(4)) { act in
                Button {
                    appState.jumpToAgentAction(act)
                    withAnimation(.snappy(duration: 0.16)) { isPresented = false }
                } label: {
                    HStack(spacing: 7) {
                        Image(systemName: act.iconName)
                            .font(.callout)
                            .foregroundStyle(Color.accentColor)
                            .frame(width: 15)
                        Text(act.label)
                            .font(.callout)
                            .lineLimit(1)
                        Spacer()
                        Image(systemName: "arrow.up.right")
                            .font(.caption.weight(.semibold))
                            .foregroundStyle(.tertiary)
                    }
                    .padding(.horizontal, 9)
                    .padding(.vertical, 6)
                    .background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 8, style: .continuous))
                }
                .buttonStyle(.plain)
            }
        }
    }

    private func install(_ kind: CodingAgentKind) {
        do {
            let target = appState.mcpTarget
            try AgentMCPManager.install(kind, workspacePath: target.workspacePath, engineURL: target.engineURL)
            errorMsg = nil
            appState.refreshAgentMCPStatuses()
        } catch {
            errorMsg = error.localizedDescription
        }
    }

    private func copySnippet(_ kind: CodingAgentKind) {
        let target = appState.mcpTarget
        let text = AgentMCPManager.snippet(for: kind, workspacePath: target.workspacePath, engineURL: target.engineURL)
        NSPasteboard.general.clearContents()
        NSPasteboard.general.setString(text, forType: .string)
        copiedAgent = kind
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(1.5))
            if copiedAgent == kind { copiedAgent = nil }
        }
    }
}

/// Launch: the app icon's `Q` is written at the centre and waits there while the workspace loads;
/// then its ring lands as the Agent ring in the rail and the page fades in beneath it.
struct LaunchQIntroOverlay: View {
    let targetCenter: CGPoint?
    let isLit: Bool
    let isReady: Bool
    let onLanding: () -> Void
    let onFinished: () -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var written = 0.0
    @State private var landing = 0.0
    @State private var veil = 1.0
    @State private var appeared = Date()
    @State private var didLand = false

    private static let minHold: TimeInterval = 1.1
    private static let maxHold: TimeInterval = 3.0

    var body: some View {
        GeometryReader { geo in
            let centre = CGPoint(x: geo.size.width / 2, y: geo.size.height / 2)
            let dest = targetCenter ?? CGPoint(x: 44, y: geo.size.height - 32)
            ZStack {
                Color(nsColor: .windowBackgroundColor)
                    .opacity(veil)
                    .ignoresSafeArea()
                TimelineView(.animation) { ctx in
                    let spin = ctx.date.timeIntervalSince(appeared) * 120
                    Color.clear.modifier(QMark(
                        written: written, landing: landing,
                        from: centre, to: dest, lit: isLit, spin: spin
                    ))
                }
            }
        }
        .allowsHitTesting(false)
        .accessibilityHidden(true)
        .onAppear {
            if reduceMotion { return finish() }
            appeared = Date()
            withAnimation(.easeInOut(duration: 1.0)) { written = 1 }
            Task { @MainActor in
                try? await Task.sleep(for: .seconds(Self.maxHold))
                land()
            }
            if isReady { landWhenHeld() }
        }
        .onChange(of: isReady) { _, ready in
            if ready { landWhenHeld() }
        }
    }

    private func landWhenHeld() {
        let wait = max(0, Self.minHold - Date().timeIntervalSince(appeared))
        Task { @MainActor in
            try? await Task.sleep(for: .seconds(wait))
            land()
        }
    }

    private func land() {
        guard !didLand else { return }
        didLand = true
        onLanding()
        withAnimation(.easeOut(duration: 0.4)) { veil = 0 }
        withAnimation(.spring(response: 0.62, dampingFraction: 0.84)) {
            landing = 1
        } completion: {
            finish()
        }
    }

    private func finish() {
        if !didLand { onLanding() }
        didLand = true
        onFinished()
    }
}

/// The `Q` mark at a point between the centre (`landing` 0, icon proportions) and the rail's
/// Agent ring (`landing` 1, drawn exactly as the resting ring).
private struct QMark: ViewModifier, Animatable {
    var written: Double
    var landing: Double
    let from: CGPoint
    let to: CGPoint
    let lit: Bool
    let spin: Double

    var animatableData: AnimatablePair<Double, Double> {
        get { AnimatablePair(written, landing) }
        set { written = newValue.first; landing = newValue.second }
    }

    // Centre: ring of light 120 pt across; rail: the Agent ring, midline 15.8.
    private static let bigDiameter = 120.0
    private static let smallDiameter = 15.8

    func body(content: Content) -> some View {
        Canvas { ctx, _ in
            let l = landing
            let lc = min(1, max(0, l))
            let pos = CGPoint(x: from.x + (to.x - from.x) * l, y: from.y + (to.y - from.y) * l)
            // Even shrink: interpolate the size on a log scale.
            let d = Self.bigDiameter * pow(Self.smallDiameter / Self.bigDiameter, l)
            let r = d / 2
            func mix(_ a: Double, _ b: Double) -> Double { a + (b - a) * lc }

            // Written as one stroke of light: the ring, then the swash.
            let ringDone = min(1, written / 0.72)
            let tailDone = max(0, (written - 0.72) / 0.28)
            let startAngle = 121.0  // where the swash begins, so the pen runs on into it
            let headAngle = startAngle + 360 * ringDone

            var ring = Path()
            ring.addArc(center: pos, radius: r, startAngle: .degrees(startAngle),
                        endAngle: .degrees(headAngle), clockwise: false)

            // Colour flows while waiting and turns back to the resting angle as it lands.
            let angle = Angle.degrees(spin.truncatingRemainder(dividingBy: 360) * (1 - lc))
            let rainbow = GraphicsContext.Shading.conicGradient(
                Gradient(colors: AgentGlow.colors), center: pos, angle: angle)
            let breathe = 0.5 + 0.5 * sin(spin / 120 * 2.6)
            let round = StrokeStyle(lineWidth: 1, lineCap: .round)

            let fade = lc * lc
            let lightAlpha = lit ? 1.0 : 1 - fade
            var light = ctx
            light.blendMode = .plusLighter

            // 0. Far bloom that lights the window around the ring.
            var bloom = light
            bloom.opacity = lightAlpha * mix(0.38 + 0.14 * breathe, 0)
            bloom.addFilter(.blur(radius: mix(44, 4)))
            bloom.stroke(ring, with: rainbow, style: { var s = round; s.lineWidth = mix(34, 2); return s }())

            // 1. Wide haze, the same material as the window glow while an Agent works.
            var haze = light
            haze.opacity = lightAlpha * mix(0.75 + 0.2 * breathe, 0.28)
            haze.addFilter(.blur(radius: mix(16, 2.6)))
            haze.stroke(ring, with: rainbow, style: { var s = round; s.lineWidth = mix(16, 2.2); return s }())

            // 2. Inner glow hugging the line.
            var glow = light
            glow.opacity = lightAlpha * mix(1, 0)
            glow.addFilter(.blur(radius: mix(5, 1)))
            glow.stroke(ring, with: rainbow, style: { var s = round; s.lineWidth = mix(7, 2.2); return s }())

            // 3. Thin bright edge; lands as the rail ring's 2.2 pt line.
            var edge = ctx
            edge.opacity = lightAlpha * (lit ? mix(1, 0.86) : 1)
            edge.stroke(ring, with: rainbow, style: { var s = round; s.lineWidth = mix(2.6, 2.2); return s }())

            if !lit && fade > 0 {
                var mono = ctx
                mono.opacity = 0.26 * fade
                mono.stroke(Path(ellipseIn: CGRect(x: pos.x - r, y: pos.y - r, width: d, height: d)),
                            with: .foreground, lineWidth: 2.0)
            }

            // Pen tip while the ring is being written: a white spark with a short bright trail.
            if ringDone > 0 && ringDone < 1 {
                var trail = Path()
                trail.addArc(center: pos, radius: r, startAngle: .degrees(max(startAngle, headAngle - 50)),
                             endAngle: .degrees(headAngle), clockwise: false)
                var tctx = light
                tctx.opacity = 0.8
                tctx.addFilter(.blur(radius: 1.5))
                tctx.stroke(trail, with: .linearGradient(
                    Gradient(colors: [.white.opacity(0), .white]),
                    startPoint: Self.point(pos, r, max(startAngle, headAngle - 50)),
                    endPoint: Self.point(pos, r, headAngle)), style: { var s = round; s.lineWidth = 2.4; return s }())
                Self.spark(light, at: Self.point(pos, r, headAngle), size: 5)
            }

            // Tail: a calligraphic swash under the ring, gone within the first part of the flight.
            let tailAlpha = 1 - min(1, lc / 0.25)
            if tailDone > 0 && tailAlpha > 0 {
                let maxW = mix(5.5, 1)
                let (shape, spine, tip) = Self.swash(center: pos, radius: r, upTo: tailDone, maxWidth: maxW)
                var swashHaze = light
                swashHaze.opacity = 0.55 * tailAlpha
                swashHaze.addFilter(.blur(radius: 12))
                swashHaze.stroke(spine, with: .color(.white), style: { var s = round; s.lineWidth = 14; return s }())
                var swashGlow = light
                swashGlow.opacity = 0.9 * tailAlpha
                swashGlow.addFilter(.blur(radius: 3))
                swashGlow.fill(shape, with: .color(.white))
                var swashCore = ctx
                swashCore.opacity = 0.97 * tailAlpha
                swashCore.fill(shape, with: .color(.white))
                if tailDone < 1 { Self.spark(light, at: tip, size: 4) }
            }
        }
    }

    /// The swash as a filled, tapered stroke (thin entry, full body, hairline exit), its centre line, and the pen tip.
    private static func swash(center c: CGPoint, radius r: Double, upTo done: Double, maxWidth: Double)
        -> (Path, Path, CGPoint) {
        // Cubic in ring radii: enters inside the ring's lower left, dips under the bowl, flicks out to the right.
        let p0 = CGPoint(x: c.x - 0.30 * r, y: c.y + 0.50 * r)
        let p1 = CGPoint(x: c.x - 0.05 * r, y: c.y + 1.45 * r)
        let p2 = CGPoint(x: c.x + 0.80 * r, y: c.y + 0.70 * r)
        let p3 = CGPoint(x: c.x + 1.65 * r, y: c.y + 1.30 * r)
        func at(_ t: Double) -> CGPoint {
            let u = 1 - t
            let a = u * u * u, b = 3 * u * u * t, cc = 3 * u * t * t, d = t * t * t
            return CGPoint(x: a * p0.x + b * p1.x + cc * p2.x + d * p3.x,
                           y: a * p0.y + b * p1.y + cc * p2.y + d * p3.y)
        }
        let n = 56
        let steps = max(2, Int(Double(n) * done))
        var left: [CGPoint] = [], right: [CGPoint] = []
        var spine = Path()
        for k in 0...steps {
            let t = done * Double(k) / Double(steps)
            let p = at(t)
            let q = at(min(1, t + 0.002)), o = at(max(0, t - 0.002))
            var nx = -(q.y - o.y), ny = q.x - o.x
            let len = max(1e-6, (nx * nx + ny * ny).squareRoot())
            nx /= len; ny /= len
            let w = maxWidth * max(0.18, pow(sin(.pi * min(1, t * 1.08)), 0.65)) / 2
            left.append(CGPoint(x: p.x + nx * w, y: p.y + ny * w))
            right.append(CGPoint(x: p.x - nx * w, y: p.y - ny * w))
            if k == 0 { spine.move(to: p) } else { spine.addLine(to: p) }
        }
        var shape = Path()
        shape.addLines(left + right.reversed())
        shape.closeSubpath()
        return (shape, spine, at(done))
    }

    private static func point(_ c: CGPoint, _ radius: Double, _ degrees: Double) -> CGPoint {
        let a = degrees * .pi / 180
        return CGPoint(x: c.x + radius * cos(a), y: c.y + radius * sin(a))
    }

    private static func spark(_ ctx: GraphicsContext, at p: CGPoint, size: Double) {
        var halo = ctx
        halo.opacity = 0.7
        halo.addFilter(.blur(radius: size * 1.6))
        halo.fill(Path(ellipseIn: CGRect(x: p.x - size * 1.5, y: p.y - size * 1.5, width: size * 3, height: size * 3)),
                  with: .color(.white))
        ctx.fill(Path(ellipseIn: CGRect(x: p.x - size / 2, y: p.y - size / 2, width: size, height: size)),
                 with: .color(.white))
    }
}
