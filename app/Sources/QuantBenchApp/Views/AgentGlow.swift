import AppKit
import SwiftUI

/// A faint, slowly turning ring of color around the window while an Agent is working.
struct AgentGlow: View {
    @Environment(\.isLiveResizing) private var isLiveResizing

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
        TimelineView(.animation(minimumInterval: 1.0 / 30.0, paused: isLiveResizing)) { ctx in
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
    nonisolated static let hitTargetSize: CGFloat = 32
    nonisolated static let hitTargetCenterFromWindowLeft: CGFloat = 32
    nonisolated static let hitTargetCenterFromWindowBottom: CGFloat = 32
    nonisolated static let visibleDiameter: CGFloat = 18
    // Match the measured effective radius of the macOS 26 window corner.
    nonisolated static let centerFromWindowLeft: CGFloat = 26
    nonisolated static let centerFromWindowBottom: CGFloat = 26

    nonisolated static let hitTargetLeading = hitTargetCenterFromWindowLeft - hitTargetSize / 2
    nonisolated static let hitTargetBottom = hitTargetCenterFromWindowBottom - hitTargetSize / 2
    nonisolated static let hitTargetTrailing = hitTargetCenterFromWindowLeft + hitTargetSize / 2
    nonisolated static let cardLeading = centerFromWindowLeft + 26
    private nonisolated static let visibleOffset = CGSize(
        width: centerFromWindowLeft - hitTargetCenterFromWindowLeft,
        height: hitTargetCenterFromWindowBottom - centerFromWindowBottom
    )

    nonisolated static func visibleCenter(in hitTarget: CGRect) -> CGPoint {
        CGPoint(x: hitTarget.midX + visibleOffset.width, y: hitTarget.midY + visibleOffset.height)
    }

    nonisolated static func landingCenter(windowHeight: CGFloat) -> CGPoint {
        CGPoint(x: centerFromWindowLeft, y: windowHeight - centerFromWindowBottom)
    }

    @EnvironmentObject var appState: AppState
    @Environment(\.isLiveResizing) private var isLiveResizing
    let isHovered: Bool
    let landingPulseToken: Int?
    @Binding var showCard: Bool
    @State private var rippleToken = 0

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

                Circle()
                    .strokeBorder(AgentGlow.staticGradient, lineWidth: 1.5)
                    .frame(width: Self.visibleDiameter, height: Self.visibleDiameter)
                    .keyframeAnimator(initialValue: 1.0, trigger: rippleToken) { ring, progress in
                        ring.scaleEffect(1 + 0.8 * progress)
                            .opacity(0.8 * (1 - progress))
                    } keyframes: { _ in
                        MoveKeyframe(0.0)
                        LinearKeyframe(1.0, duration: 0.55, timingCurve: .easeOut)
                    }

                if appState.agentWorking {
                    TimelineView(.animation(minimumInterval: 1.0 / 30.0, paused: isLiveResizing)) { ctx in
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
                                .frame(width: Self.visibleDiameter, height: Self.visibleDiameter)
                        }
                        .clipShape(Circle())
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
                            .frame(width: Self.visibleDiameter, height: Self.visibleDiameter)
                            .opacity(isHovered || showCard ? 1.0 : 0.86)
                    }
                    .clipShape(Circle())
                } else {
                    Circle()
                        .strokeBorder(Color.primary.opacity(isHovered || showCard ? 0.52 : 0.26), lineWidth: 2.0)
                        .frame(width: Self.visibleDiameter, height: Self.visibleDiameter)
                }
            }
            .offset(Self.visibleOffset)
            .frame(width: Self.hitTargetSize, height: Self.hitTargetSize)
            .anchorPreference(key: RailAnchorKey.self, value: .bounds) { [.agent: $0] }
            .contentShape(.interaction, AgentRingHitShape(), eoFill: false)
        }
        .buttonStyle(.plain)
        .fixedSize()
        .onChange(of: appState.gazePulseToken) { _, token in
            if isLit || token == landingPulseToken { rippleToken += 1 }
        }
    }
}

struct AgentRingHitShape: Shape {
    func path(in rect: CGRect) -> Path {
        let center = AgentRingButton.visibleCenter(in: rect)
        let diameter = AgentRingButton.visibleDiameter
        var path = Path()
        // Both ellipses wind in the same direction, so nonzero winding fills their union.
        path.addEllipse(in: rect)
        path.addEllipse(in: CGRect(x: center.x - diameter / 2, y: center.y - diameter / 2,
                                   width: diameter, height: diameter))
        return path
    }
}

struct AgentCardBacking: View {
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        RoundedRectangle(cornerRadius: 16, style: .continuous)
            .fill(scheme == .dark ? Color.black.opacity(0.35) : Color.white.opacity(0.55))
    }
}

struct AgentCardSurface: View {
    var body: some View {
        RoundedRectangle(cornerRadius: 16, style: .continuous)
            .fill(.regularMaterial)
            .background { AgentCardBacking() }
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

            if appState.engineManager.isTranslocated {
                Text(AgentMCPManager.moveToApplications)
                    .font(.callout)
                    .fixedSize(horizontal: false, vertical: true)
            }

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

            ForEach(Array(appState.recentAgentFocusMessages.enumerated()), id: \.offset) { _, message in
                Text(message)
                    .font(.callout)
                    .foregroundStyle(.secondary)
                    .lineLimit(2)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
        .padding(16)
        .frame(width: 312)
        .background { AgentCardSurface() }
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
            Button(String()) {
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
                     ? appState.agentWorkingLabel
                     : String(localized: "Agent 已就绪"))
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

            Text(verbatim: item.kind.displayName)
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
                .disabled(appState.engineManager.isTranslocated)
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

/// Supplies event time, display frames and the completion of the landing animation.
struct LaunchIntroTiming {
    var now: () -> Date = { .now }
    var schedule: AnimationTimelineSchedule = .animation
    var frameDate: (Date) -> Date = { $0 }
    var animate: (Animation, () -> Void, @escaping () -> Void) -> Void = { animation, changes, completion in
        withAnimation(animation, changes, completion: completion)
    }
}

extension EnvironmentValues {
    @Entry var launchIntroTiming = LaunchIntroTiming()
}

/// Writes the Orrery wordmark while the workspace opens, then lands its O on the Agent ring.
struct LaunchWordmarkIntro: View {
    enum Mode { case guided, quick }

    let mode: Mode
    let targetCenter: CGPoint?
    let isLit: Bool
    let isReady: Bool
    let timing: LaunchIntroTiming
    let onFinished: (_ completed: Bool) -> Void

    @Environment(\.accessibilityReduceMotion) private var reduceMotion
    @State private var startedAt: Date
    @State private var readyAt: TimeInterval?
    @State private var landing = 0.0
    @State private var veil = 1.0
    @State private var skippedAt: Date?
    @State private var finished = false

    init(mode: Mode, targetCenter: CGPoint?, isLit: Bool, isReady: Bool, timing: LaunchIntroTiming,
         onFinished: @escaping (_ completed: Bool) -> Void) {
        self.mode = mode
        self.targetCenter = targetCenter
        self.isLit = isLit
        self.isReady = isReady
        self.timing = timing
        self.onFinished = onFinished
        _startedAt = State(initialValue: timing.now())
    }

    struct MountedKey: PreferenceKey {
        static var defaultValue: Bool { false }
        static func reduce(value: inout Bool, nextValue: () -> Bool) { value = value || nextValue() }
    }

    struct InputMonitor: NSViewRepresentable {
        let mode: Mode
        let skip: () -> Void

        final class InputView: NSView {
            var mode: Mode = .guided
            var skip: (() -> Void)?
            private var monitor: Any?

            override func hitTest(_ point: NSPoint) -> NSView? { nil }

            override func viewDidMoveToWindow() {
                super.viewDidMoveToWindow()
                stop()
                guard window != nil else { return }
                monitor = NSEvent.addLocalMonitorForEvents(matching: [
                    .leftMouseDown, .rightMouseDown, .otherMouseDown, .keyDown, .scrollWheel,
                ]) { [weak self] event in
                    guard let self else { return event }
                    return self.handle(event)
                }
            }

            func handle(_ event: NSEvent) -> NSEvent? {
                guard event.windowNumber != 0, let window, event.window === window else { return event }
                let command = event.type == .keyDown && event.modifierFlags.contains(.command)
                switch event.type {
                case .leftMouseDown, .rightMouseDown, .otherMouseDown:
                    if event.locationInWindow.y >= window.contentLayoutRect.maxY { return event }
                case .scrollWheel:
                    return mode == .guided ? nil : event
                case .keyDown:
                    break
                default:
                    return event
                }
                if mode == .quick { skip?() }
                return command ? event : nil
            }

            func stop() {
                if let monitor { NSEvent.removeMonitor(monitor) }
                monitor = nil
            }
        }

        func makeNSView(context: Context) -> InputView { InputView() }
        func updateNSView(_ view: InputView, context: Context) {
            view.mode = mode
            view.skip = skip
        }
        static func dismantleNSView(_ view: InputView, coordinator: ()) { view.stop() }
    }

    private static let writeDuration = 0.9
    private static let orbitDuration = 1.6
    private static let minHold = 0.5
    private static let maxHold = 3.0
    private static let retractDuration = 0.3
    private static let reducedHold = 0.4
    private static let reducedEnd = 0.6
    private static let quickMinHold = 0.35
    private static let quickMaxHold = 2.5
    private static let quickFade = 0.2
    private static let startAngle = 40.0

    struct Frame: Equatable {
        var written = 1.0
        var share = 1.0
        var cometAngle = 40.0
        var trailLength = 50.0
        var opacity = 1.0
        var isFlying = false
    }

    var body: some View {
        GeometryReader { geo in
            let center = CGPoint(x: geo.size.width / 2, y: geo.size.height / 2)
            let destination = targetCenter ?? AgentRingButton.landingCenter(windowHeight: geo.size.height)
            TimelineView(timing.schedule) { timeline in
                let date = timing.frameDate(timeline.date)
                let elapsed = elapsed(at: date)
                let spin = (reduceMotion ? Self.writeDuration + Self.orbitDuration : elapsed) * 120
                let frame = mode == .guided
                    ? Self.frame(at: elapsed, readyAt: readyAt, reduceMotion: reduceMotion)
                    : Frame(cometAngle: Self.startAngle + spin,
                            opacity: quickFrameOpacity(at: date, elapsed: elapsed))
                ZStack {
                    Color(nsColor: .windowBackgroundColor)
                        .ignoresSafeArea()
                        .opacity(veil)
                    WordmarkMark(
                        frame: frame, landing: landing,
                        center: center, destination: destination, lit: isLit,
                        spin: spin
                    )
                }
                .opacity(frame.opacity)
                .onChange(of: frame.isFlying) { _, flying in
                    if flying { fly() }
                }
                .onChange(of: frame.opacity == 0, initial: true) { _, faded in
                    if faded { finish(completed: mode == .guided) }
                }
            }
        }
        .background { if !finished { InputMonitor(mode: mode, skip: skip) } }
        .preference(key: MountedKey.self, value: true)
        .allowsHitTesting(false)
        .accessibilityHidden(true)
        .onAppear { startedAt = timing.now() }
        .onChange(of: isReady, initial: true) { _, ready in
            readyAt = ready ? elapsed(at: timing.now()) : nil
        }
    }

    private func elapsed(at date: Date) -> TimeInterval {
        max(0, date.timeIntervalSince(startedAt))
    }

    static func quickOpacity(at elapsed: TimeInterval, readyAt: TimeInterval?) -> Double {
        let departure = min(quickMaxHold, max(quickMinHold, readyAt ?? quickMaxHold))
        if elapsed >= departure + quickFade { return 0 }
        return 1 - easeInOut((elapsed - departure) / quickFade)
    }

    private func quickFrameOpacity(at date: Date, elapsed: TimeInterval) -> Double {
        let opacity = Self.quickOpacity(at: elapsed, readyAt: readyAt)
        guard let skippedAt else { return opacity }
        let skipOpacity = 1 - Self.easeInOut(date.timeIntervalSince(skippedAt) / Self.quickFade)
        return min(opacity, skipOpacity)
    }

    static func frame(at elapsed: TimeInterval, readyAt: TimeInterval?, reduceMotion: Bool) -> Frame {
        if reduceMotion {
            let fade = (elapsed - reducedHold) / (reducedEnd - reducedHold)
            return Frame(opacity: 1 - easeInOut(fade))
        }

        let orbitEnd = writeDuration + orbitDuration
        if elapsed < writeDuration {
            let written = easeInOut(elapsed / writeDuration)
            return Frame(written: written, share: 0,
                         cometAngle: startAngle + 360 * written, trailLength: min(50, 360 * written))
        }
        if elapsed < orbitEnd {
            let t = (elapsed - writeDuration) / orbitDuration
            let progress = (1 - cos(.pi * t)) / 2
            return Frame(share: progress, cometAngle: startAngle + 360 + 360 * progress,
                         trailLength: 50 + 25 * sin(.pi * progress))
        }

        let earliestDeparture = orbitEnd + minHold
        let latestDeparture = orbitEnd + maxHold
        let departure = min(latestDeparture, max(earliestDeparture, readyAt ?? latestDeparture))
        let retract = (elapsed - departure) / retractDuration
        return Frame(share: 1 - easeInOut(retract),
                     cometAngle: startAngle + 720 + 40 * (elapsed - orbitEnd),
                     isFlying: elapsed >= departure + retractDuration)
    }

    private static func easeInOut(_ progress: Double) -> Double {
        let t = min(1, max(0, progress))
        return t < 0.5 ? 2 * t * t : 1 - 2 * (1 - t) * (1 - t)
    }

    private func skip() {
        guard skippedAt == nil, !finished else { return }
        skippedAt = timing.now()
    }

    private func finish(completed: Bool) {
        guard !finished else { return }
        finished = true
        onFinished(completed)
    }

    private func fly() {
        guard skippedAt == nil, !finished else { return }
        withAnimation(.easeOut(duration: 0.4)) { veil = 0 }
        timing.animate(.spring(response: 0.62, dampingFraction: 0.84), {
            landing = 1
        }, {
            if skippedAt == nil { finish(completed: true) }
        })
    }
}

private struct WordmarkMark: View, Animatable {
    let frame: LaunchWordmarkIntro.Frame
    var landing: Double
    let center: CGPoint
    let destination: CGPoint
    let lit: Bool
    let spin: Double

    var animatableData: Double {
        get { landing }
        set { landing = newValue }
    }

    // Icon track proportions at the centre, Agent ring midline at the destination.
    private static let ringRadius = 46.0
    private static let trackWidth = ringRadius * 82 / 244
    private static let agentRadius = 7.9
    private static let agentWidth = 2.2

    var body: some View {
        Canvas { context, size in
            let progress = min(1, max(0, landing))
            let radius = Self.ringRadius * pow(Self.agentRadius / Self.ringRadius, progress)
            let trackWidth = Self.trackWidth + (Self.agentWidth - Self.trackWidth) * progress

            let word = context.resolve(
                Text(verbatim: "rrery")
                    .font(.system(size: Self.ringRadius / 0.43 * 1.38, weight: .semibold))
                    .tracking(-3)
                    .foregroundStyle(Color.primary)
            )
            let textSize = word.measure(in: CGSize(width: CGFloat.infinity, height: CGFloat.infinity))
            let gap = Self.ringRadius * 0.12
            let finalOx = center.x - (gap + textSize.width) / 2
            let ox = center.x + (finalOx - center.x) * frame.share
            let position = CGPoint(x: ox + (destination.x - ox) * progress,
                                   y: center.y + (destination.y - center.y) * progress)

            if frame.share > 0 {
                let edge = position.x + radius + trackWidth / 2 + gap * 0.3
                var text = context
                let revealWidth = (textSize.width + gap * 1.5) * frame.share
                text.clip(to: Path(CGRect(x: edge, y: 0, width: revealWidth, height: size.height)))
                text.opacity = min(1, frame.share * 2.5)
                let x = edge + gap * 0.7 - (1 - frame.share) * textSize.width * 0.35
                let y = position.y + Self.ringRadius * 0.98 - word.firstBaseline(in: textSize)
                text.draw(word, at: CGPoint(x: x, y: y), anchor: .topLeading)
            }

            if frame.written > 0 {
                drawRing(in: context, center: position, radius: radius, progress: progress)
            }

            let cometOpacity = 1 - min(1, progress / 0.35)
            if cometOpacity > 0 {
                drawComet(in: context, center: position, radius: radius,
                          width: trackWidth * 1.5, opacity: cometOpacity)
            }
        }
    }

    private func drawRing(in context: GraphicsContext, center: CGPoint, radius: Double, progress: Double) {
        let bounds = CGRect(x: center.x - radius, y: center.y - radius,
                            width: radius * 2, height: radius * 2)
        let ring: Path
        if frame.written == 1 {
            ring = Path(ellipseIn: bounds)
        } else {
            ring = Self.arc(center: center, radius: radius, from: 40, to: 40 + 360 * frame.written)
        }

        // Colour flows while waiting and turns back to the resting angle as it lands.
        let angle = Angle.degrees(spin.truncatingRemainder(dividingBy: 360) * (1 - progress))
        let rainbow = GraphicsContext.Shading.conicGradient(
            Gradient(colors: AgentGlow.colors), center: center, angle: angle)
        let breathe = 0.5 + 0.5 * sin(spin / 120 * 2.6)
        func mix(_ a: Double, _ b: Double) -> Double { a + (b - a) * progress }

        let fade = progress * progress
        let lightAlpha = lit ? 1.0 : 1 - fade
        var light = context
        light.blendMode = .plusLighter

        // Far bloom, wide haze, inner glow, and thin edge use the existing Agent light.
        var bloom = light
        bloom.opacity = lightAlpha * mix(0.38 + 0.14 * breathe, 0)
        bloom.addFilter(.blur(radius: mix(44, 4)))
        bloom.stroke(ring, with: rainbow, style: StrokeStyle(lineWidth: mix(34, 2), lineCap: .round))

        var haze = light
        haze.opacity = lightAlpha * mix(0.75 + 0.2 * breathe, 0.28)
        haze.addFilter(.blur(radius: mix(16, 2.6)))
        haze.stroke(ring, with: rainbow, style: StrokeStyle(lineWidth: mix(16, 2.2), lineCap: .round))

        var glow = light
        glow.opacity = lightAlpha * mix(1, 0)
        glow.addFilter(.blur(radius: mix(5, 1)))
        glow.stroke(ring, with: rainbow, style: StrokeStyle(lineWidth: mix(7, 2.2), lineCap: .round))

        var edge = context
        edge.opacity = lightAlpha * (lit ? mix(1, 0.86) : 1)
        edge.stroke(ring, with: rainbow, style: StrokeStyle(lineWidth: mix(2.6, 2.2), lineCap: .round))

        if !lit && fade > 0 {
            var mono = context
            mono.opacity = 0.26 * fade
            mono.stroke(Path(ellipseIn: bounds), with: .foreground, lineWidth: 2.0)
        }
    }

    private func drawComet(in context: GraphicsContext, center: CGPoint, radius: Double,
                           width: Double, opacity: Double) {
        let head = frame.cometAngle.truncatingRemainder(dividingBy: 360)
        let degrees = head * .pi / 180
        let tip = CGPoint(x: center.x + radius * cos(degrees), y: center.y + radius * sin(degrees))

        if frame.trailLength > 0 {
            let tail = head - frame.trailLength
            let segments = 24
            for (blur, strokeWidth, strength) in [(0.45, 1.0, 0.32), (0.06, 0.42, 1.0)] {
                var pass = context
                pass.addFilter(.blur(radius: width * blur))
                pass.drawLayer { layer in
                    for segment in 0..<segments {
                        let start = Double(segment) / Double(segments)
                        let end = Double(segment + 1) / Double(segments)
                        let k = pow(end, 1.8)
                        let trail = Self.arc(center: center, radius: radius,
                                             from: tail + frame.trailLength * start,
                                             to: tail + frame.trailLength * end + 0.002 * 180 / .pi)
                        layer.opacity = opacity * strength * k
                        layer.stroke(trail, with: .color(.white),
                                     style: StrokeStyle(lineWidth: width * strokeWidth * (0.35 + 0.65 * k),
                                                        lineCap: .round))
                    }
                }
            }
        }

        var halo = context
        halo.opacity = opacity * 0.75
        halo.addFilter(.blur(radius: width * 0.3))
        halo.fill(Self.dot(at: tip, radius: width * 0.42), with: .color(.white))

        var core = context
        core.opacity = opacity
        core.fill(Self.dot(at: tip, radius: width * 0.2), with: .color(.white))
    }

    private static func arc(center: CGPoint, radius: Double, from: Double, to: Double) -> Path {
        Path { path in
            path.addArc(center: center, radius: radius, startAngle: .degrees(from),
                        endAngle: .degrees(to), clockwise: false)
        }
    }

    private static func dot(at center: CGPoint, radius: Double) -> Path {
        Path(ellipseIn: CGRect(x: center.x - radius, y: center.y - radius,
                               width: radius * 2, height: radius * 2))
    }
}
