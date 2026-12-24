import Foundation
import Testing
@testable import QuantBenchApp

struct DsrHoverTests {
    @Test func opensAfterHoverDelay() {
        var state = DsrHoverState()
        state.hoverCard(true)
        #expect(state.timer == .open)
        #expect(state.timer?.delay == .milliseconds(220))
        #expect(!state.isPresented)
        state.openTimerFired()
        #expect(state.isPresented)
        #expect(!state.pinned)
    }

    @Test func leavingAfter100MillisecondsCancelsPendingOpen() {
        var state = DsrHoverState()
        state.hoverCard(true)
        #expect(.milliseconds(100) < (state.timer?.delay ?? .zero))
        state.hoverCard(false)
        #expect(state.timer == nil)
        state.openTimerFired()
        #expect(!state.isPresented)
    }

    @Test func enteringPopoverCancelsCloseUntilBothRegionsAreExited() {
        var state = DsrHoverState()
        state.hoverCard(true)
        state.openTimerFired()
        state.hoverCard(false)
        #expect(state.timer == .close)
        #expect(state.timer?.delay == .milliseconds(250))
        state.hoverPopover(true)
        #expect(state.timer == nil)
        state.closeTimerFired(at: .now)
        #expect(state.isPresented)
        state.hoverCard(true)
        state.hoverPopover(false)
        #expect(state.timer == nil)
        state.hoverCard(false)
        #expect(state.timer == .close)
        state.closeTimerFired(at: .now)
        #expect(!state.isPresented)
    }

    @Test(arguments: [false, true])
    func clickingPinsThenCloses(alreadyHoveredOpen: Bool) {
        var state = DsrHoverState()
        state.hoverCard(true)
        if alreadyHoveredOpen { state.openTimerFired() }
        state.click(at: .now)
        #expect(state.isPresented && state.pinned)
        state.hoverCard(false)
        #expect(state.timer == nil)
        state.closeTimerFired(at: .now)
        #expect(state.isPresented)
        state.hoverCard(true)
        state.click(at: .now)
        #expect(!state.isPresented && !state.pinned)
        #expect(state.timer == nil)
    }

    @Test func dismissalClearsPinAndRequiresAnotherCardEntry() {
        var state = DsrHoverState()
        state.hoverCard(true)
        state.click(at: .now)
        state.hoverPopover(true)
        state.dismissed(at: .now)
        #expect(!state.isPresented && !state.pinned && !state.overPopover)
        #expect(state.timer == nil)
        state.openTimerFired()
        #expect(!state.isPresented)
        state.hoverCard(false)
        state.hoverCard(true)
        #expect(state.timer == .open)
        state.openTimerFired()
        #expect(state.isPresented)
    }

    @Test(arguments: [300, 400])
    func dismissalSuppressesClickUntilCooldownEnds(milliseconds: Int) {
        var state = DsrHoverState()
        let now = ContinuousClock.Instant.now
        state.click(at: now)
        let dismissedAt = now + .seconds(1)
        state.dismissed(at: dismissedAt)
        state.click(at: dismissedAt + .milliseconds(100))
        #expect(!state.isPresented && !state.pinned)
        state.click(at: dismissedAt + .milliseconds(milliseconds))
        #expect(state.isPresented && state.pinned)
    }

    @Test func loadingRejectsClickAndPendingOpen() {
        var state = DsrHoverState()
        state.hoverCard(true)
        state.hoverPopover(true)
        state.click(isEnabled: false, at: .now)
        state.openTimerFired(isEnabled: false)
        #expect(!state.isPresented && !state.pinned && !state.overPopover)
    }

    @Test func popoverTracksHoverOnItsRoot() throws {
        let source = Catalog.appDirectory.appendingPathComponent("Sources/QuantBenchApp/Views/OverviewView.swift")
        let code = try String(contentsOf: source, encoding: .utf8)
        let binding = #/\.popover\(isPresented: showingDetails, arrowEdge: \.bottom\)\s*\{\s*if let current\s*\{\s*details\(current\)\s*\.onHover\s*\{\s*hover\.hoverPopover\(\$0\)\s*\}/#
        #expect(code.contains(binding), "The DSR popover content root must forward hover events")
    }
}
