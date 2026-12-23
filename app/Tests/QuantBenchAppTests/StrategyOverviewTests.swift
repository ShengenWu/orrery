import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
struct StrategyOverviewTests {
    @Test func overviewSources() throws {
        let sources = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("Sources")
        let views = sources.appendingPathComponent("QuantBenchApp/Views")
        let overview = try String(contentsOf: views.appendingPathComponent("OverviewView.swift"), encoding: .utf8)
        let glow = try String(contentsOf: views.appendingPathComponent("AgentGlow.swift"), encoding: .utf8)
        #expect(!overview.contains("FactTag("))
        #expect(!overview.contains("Capsule().strokeBorder"))
        #expect(overview.contains("LineageCommands(run: run, children: children)"))
        #expect(overview.contains("Button(\"与全部衍生实验对比\")"))
        #expect(!glow.contains("struct AgentBadge"))
        try LayoutOverflowTests().sourcesHaveNoViewThatFits()
    }

    @Test func auditSubtitle() {
        let unseen = SnoopingGuard(oosWindow: [], oosAccessCount: 1, isTrulyUnseen: true, complianceWarnings: [])
        let seen = SnoopingGuard(oosWindow: [], oosAccessCount: 3, isTrulyUnseen: false, complianceWarnings: [])
        #expect(DsrCard.subtitle(7, unseen) == "试错 7 次 首次未见")
        #expect(DsrCard.subtitle(7, seen) == "试错 7 次 样本外查看 3 次")
    }

    @Test func lineageActions() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try LayoutOverflowTests().fixture(
            tab: .strategies, in: directory.url, client: RunFactTests().client()
        )
        let controller = NSHostingController(rootView: OverviewView().environmentObject(state).defaultAppStorage(preferences))
        let window = NSWindow(contentRect: CGRect(x: -10000, y: -10000, width: 950, height: 3000),
                              styleMask: .borderless, backing: .buffered, defer: true)
        window.contentViewController = controller
        defer { window.contentViewController = nil }
        controller.view.layoutSubtreeIfNeeded()
        await Task.yield()
        controller.view.layoutSubtreeIfNeeded()
        func buttons(_ view: NSView) -> [NSButton] {
            view.subviews.flatMap { child in
                (child as? NSButton).map { [$0] } ?? buttons(child)
            }
        }
        let controls = buttons(controller.view)
        // AppKit materializes the menu lazily. Host its commands without opening a popup.
        #expect(controls.compactMap { $0 as? NSPopUpButton }.contains { $0.title == "衍生 1" })
        let run = try #require(state.selectedRun)
        let children = state.runs.filter { $0.parentRunId == run.runId }
        let commands = NSHostingController(rootView: VStack {
            OverviewView.LineageCommands(run: run, children: children)
        }.buttonStyle(.link).environmentObject(state).defaultAppStorage(preferences))
        commands.view.setFrameSize(CGSize(width: 400, height: 120))
        commands.view.layoutSubtreeIfNeeded()
        let items = buttons(commands.view)
        try #require(items.count == children.count + 1)
        let compareAll = try #require(items.max { a, b in
            a.convert(a.bounds, to: commands.view).midY < b.convert(b.bounds, to: commands.view).midY
        })
        compareAll.performClick(nil)
        try await expectComparison(["layout-run", "child"], in: state)

        let links = controls.filter { !($0 is NSPopUpButton) }.sorted {
            $0.convert($0.bounds, to: nil).minX < $1.convert($1.bounds, to: nil).minX
        }
        try #require(links.count == 2)
        links[1].performClick(nil)
        try await expectComparison(["parent", "layout-run"], in: state)
        links[0].performClick(nil)
        #expect(state.selectedRunId == "parent")
        #expect(!window.isVisible)
    }

    private func expectComparison(_ expected: [String], in state: AppState) async throws {
        let deadline = ContinuousClock.now + .seconds(5)
        while state.compareRunIds != expected && ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        #expect(state.compareRunIds == expected)
    }
}
