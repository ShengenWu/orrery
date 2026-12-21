import Foundation
import Testing
@testable import QuantBenchApp

@MainActor
@Suite
struct AgentToastTests {
    @Test func locksToastAndBannerLayout() {
        #expect(AgentToastBubble.leading == 56)
        #expect(AgentToastBubble.centerFromBottom == 26)
        #expect(AgentToastBubble.maximumWidth == 360)
        #expect(AgentToastBubble.maximumLines == 2)
        #expect(StatusBanner.maximumWidth == 720)
        #expect(StatusBanner.insetEdge == .top)
    }

    @Test func toastSpendsOnlyUnhoveredTimeAndLeavesBannerInPlace() throws {
        let state = AppState(preferences: InMemoryTestPreferences(), environment: [:])
        let start = ContinuousClock.now
        state.statusBanner = "Engine error"
        state.recordAgentFocusMessage("First", at: start)
        let initial = try #require(state.agentToast)
        #expect(initial.deadline == start + .seconds(6))
        #expect(initial.isVisible(introCompleted: true, cardOpen: false))
        #expect(!initial.isVisible(introCompleted: false, cardOpen: false))
        #expect(!initial.isVisible(introCompleted: true, cardOpen: true))

        state.setAgentToastHovered(true, at: start + .seconds(2))
        #expect(state.agentToast?.deadline == nil)
        #expect(state.agentToast?.remaining == .seconds(4))
        state.expireAgentToast(initial, at: start + .seconds(20))
        #expect(state.agentToast?.message == "First")
        state.setAgentToastHovered(false, at: start + .seconds(20))
        let resumed = try #require(state.agentToast)
        #expect(resumed.deadline == start + .seconds(24))
        state.expireAgentToast(resumed, at: start + .seconds(23))
        #expect(state.agentToast != nil)
        state.expireAgentToast(resumed, at: start + .seconds(24))
        #expect(state.agentToast == nil)
        #expect(state.statusBanner == "Engine error")
    }

    @Test func replacementGetsFullTimeAndOpeningCardDiscardsRatherThanQueues() throws {
        let state = AppState(preferences: InMemoryTestPreferences(), environment: [:])
        let start = ContinuousClock.now
        state.recordAgentFocusMessage("First", at: start)
        let first = try #require(state.agentToast)
        state.setAgentToastHovered(true, at: start + .seconds(4))
        state.recordAgentFocusMessage("Second", at: start + .seconds(5))
        #expect(state.agentToast?.id != first.id)
        #expect(state.agentToast?.message == "Second")
        #expect(state.agentToast?.deadline == nil)
        #expect(state.agentToast?.remaining == .seconds(6))
        state.setAgentToastHovered(false, at: start + .seconds(9))
        state.expireAgentToast(first, at: start + .seconds(10))
        #expect(state.agentToast?.deadline == start + .seconds(15))

        state.showAgentCard = true
        #expect(state.agentToast == nil)
        state.recordAgentFocusMessage("Third", at: start + .seconds(11))
        #expect(state.agentToast == nil)
        state.showAgentCard = false
        #expect(state.agentToast == nil)
        #expect(state.recentAgentLog == ["Focus: Third", "Focus: Second", "Focus: First"])
        #expect(state.recentAgentFocusMessages == ["Third", "Second", "First"])
        #expect(state.statusBanner == nil)
    }
}
