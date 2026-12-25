import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
struct LayoutOverflowTests {
    private static let windowWidth: CGFloat = 1180
    private static let pageWidth: CGFloat = 1092
    private static let height: CGFloat = 740
    private let longName = String(repeating: "W", count: 80)

    @Test func sourcesHaveNoViewThatFits() throws {
        let sources = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("Sources")
        let enumerator = try #require(FileManager.default.enumerator(at: sources, includingPropertiesForKeys: nil))
        let swiftFiles = enumerator.compactMap { $0 as? URL }.filter { $0.pathExtension == "swift" }
        #expect(!swiftFiles.isEmpty)
        let matches = try swiftFiles.flatMap { file in
            let source = try String(contentsOf: file, encoding: .utf8)
            return source.ranges(of: "ViewThatFits").map { _ in file.lastPathComponent }
        }
        #expect(matches.isEmpty, "Sources with ViewThatFits: \(matches)")
    }

    @Test func flowWrapsTagsAndConstrainsAnOversizedTag() {
        let proposal = CGSize(width: 240, height: Self.height)
        let single = NSHostingController(rootView: FlowLayout { FactTag(text: longName, truncates: true) })
            .sizeThatFits(in: proposal)
        let wrapped = NSHostingController(rootView: FlowLayout {
            FactTag(text: longName, truncates: true)
            FactTag(text: "open", truncates: true)
            FactTag(text: "close", truncates: true)
        }).sizeThatFits(in: proposal)
        #expect(single.width <= proposal.width)
        #expect(wrapped.width <= proposal.width)
        #expect(wrapped.height > single.height)
    }

    @Test(arguments: [SidebarTab.factors, .strategies])
    func filterUsesOneRowInNarrowSidebar(_ tab: SidebarTab) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try fixture(tab: tab, in: directory.url)
        let sidebar = tab == .factors ? ResizableSidebarPage.factors : .strategies
        let width = ResizableSidebarPage.widthRange.lowerBound
        preferences.set(width, forKey: sidebar.widthKey)
        let key = try #require(tab == .factors ? state.factors.first?.labelKey : state.runs.first?.labelKey)
        state.labels[key] = ResearchLabel(kind: key.kind, id: key.id,
                                          tags: (1...30).map { "Tag \($0) with a long label" }, archived: false)

        var frames: [LabelSidebarBounds.Part: CGRect] = [:]
        var controls: [String: CGRect] = [:]
        let card = LabelFilterCardState()
        let controller = host(page(tab)
            .environment(\.offscreenLabelFilterCard, card)
            .overlayPreferenceValue(LabelSidebarBounds.self) { anchors in
                GeometryReader { _ in
                    Color.clear.onGeometryChange(for: [LabelSidebarBounds.Part: CGRect].self) { geometry in
                        anchors.mapValues { geometry[$0] }
                    } action: { frames = $0 }
                }
                .allowsHitTesting(false)
            }.modifier(LayoutProbeObserver { _, frames in controls = frames }), state: state, preferences: preferences)
        let window = filterWindow(controller)
        defer { closeFilterWindow(window) }
        let root = controller.view
        let opener = "labels-filter-card-button"
        try await settleFilter(in: root, "Initial filter geometry") {
            controls[opener] != nil && frames[.archive] != nil
        }

        let filter = try #require(frames[.filter])
        let list = try #require(frames[.list])
        let archive = try #require(frames[.archive])
        let sidebarBounds = CGRect(x: 0, y: 0, width: width, height: Self.height)
        expectHorizontalContainment(filter, in: sidebarBounds, label: "tag filter")
        expectHorizontalContainment(list, in: sidebarBounds, label: "filtered list")
        expectHorizontalContainment(archive, in: sidebarBounds, label: "archive disclosure")
        #expect(filter.maxY <= list.minY)
        #expect(list.maxY <= archive.minY)
        #expect(controls["labels-filter-selection"] == nil)
        let button = try #require(controls[opener])
        let search = try #require(controls["labels-sidebar-search"])
        #expect(search.maxX <= button.minX && button.maxX <= filter.maxX)
        #expect(abs(button.midY - search.midY) <= 1)
        #expect(filter.height <= max(button.height, search.height) + 16.5)
        #expect(!descendants(of: root).compactMap { $0 as? NSScrollView }.contains {
            $0.bounds.width <= width && ($0.documentView?.bounds.width ?? 0) > width + 1
        })
        try clickFilterControl(button, in: root)
        try await settleFilter(in: root, "Opening the card") { card.isOpen }
        card.dismiss()
    }

    @Test func strategyCardCountsFollowTheSweepToggle() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try fixture(tab: .strategies, in: directory.url)
        let source = try #require(state.sources.first)
        let universe = try #require(state.workspace?.universes.first)
        let sweep = try fixtureRun(source: source, universe: universe, factors: state.factors,
                                   id: "scan-child", sweepID: "test-sweep")
        state.runs.append(sweep)
        state.labels[sweep.labelKey] = ResearchLabel(kind: .run, id: sweep.runId, tags: ["Scan"],
                                                    archived: false)
        var counts: [String] = []
        var sweepToggle: Binding<Double>?
        let controller = host(StrategiesView()
            .toggleStyle(OffscreenSweepToggleStyle())
            .overlayPreferenceValue(LayoutProbeKey.self) { probes in
                Color.clear.onChange(of: probes["labels-filter-card-button"]?.titles ?? [], initial: true) { _, titles in
                    counts = titles
                    sweepToggle = probes["test-sweep-toggle"]?.value
                }.allowsHitTesting(false)
            }, state: state, preferences: preferences)
        let window = filterWindow(controller)
        defer { closeFilterWindow(window) }
        let root = controller.view
        try await settleFilter(in: root, "Counts with scan children hidden") {
            counts == ["3"] && sweepToggle != nil
        }
        let toggle = try #require(sweepToggle)
        toggle.wrappedValue = 1
        try await settleFilter(in: root, "Counts with scan children shown") { counts == ["4", "Scan 1"] }
        toggle.wrappedValue = 0
        try await settleFilter(in: root, "Counts after hiding scan children again") { counts == ["3"] }
    }

    @Test func cardWrapsThirtyLabelsWithinItsPaddedWidth() async throws {
        let tags = [String(repeating: "W", count: 32)] + (2...30).map { "Research tag \($0)" }
        let state = LabelFilterCardState()
        let counts = LabelFilterCounts(items: [FactorSpec](), labels: [:])
        var controls: [String: CGRect] = [:]
        let controller = NSHostingController(rootView:
            LabelFilterCard(state: state, selection: .constant(nil), tags: tags, counts: counts)
                .modifier(LayoutProbeObserver { _, frames in controls = frames }))
        let frame = CGRect(x: -10_000, y: -10_000, width: 300, height: 450)
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentViewController = controller
        window.setFrame(frame, display: false)
        defer {
            #expect(!window.isVisible && !window.isKeyWindow && NSApp?.isActive != true)
            window.contentViewController = nil
            window.close()
        }
        let root = controller.view
        try await settleFilter(in: root, "All 31 option frames") {
            controls.keys.filter { $0.hasPrefix("label-card-option-") }.count == 31
        }
        let card = try #require(controls["label-filter-card"])
        let content = try #require(controls["label-card-content"])
        let options = controls.filter { $0.key.hasPrefix("label-card-option-") }.map(\.value)
        #expect(card.width == 300)
        let search = try #require(controls["label-card-search"])
        #expect(card.height == 240 + 32 + 8 + search.height)
        #expect((300...330).contains(card.height))
        #expect(content.width == 268)
        #expect(content.minX == card.minX + 16)
        #expect(Set(options.map(\.minY)).count > 1, "Options must wrap onto multiple rows")
        for option in options {
            expectHorizontalContainment(option, in: content, label: "card option")
        }
        let scroll = try #require(descendants(of: root).compactMap { $0 as? NSScrollView }.first)
        #expect(!scroll.hasVerticalScroller)
        #expect(abs(scroll.contentView.bounds.height - 240) <= 1)
        #expect(content.height > scroll.contentView.bounds.height)
        let clip = scroll.contentView
        let document = try #require(scroll.documentView)
        let end = document.bounds.maxY - clip.bounds.height
        clip.scroll(to: CGPoint(x: clip.bounds.minX, y: end))
        scroll.reflectScrolledClipView(clip)
        #expect(abs(scroll.documentVisibleRect.maxY - document.bounds.maxY) <= 1)

        state.query = "Research tag 30"
        try await settleFilter(in: root, "Filtered card shrinks to fit") {
            controls["label-card-option-tag-Research tag 29"] == nil
                && (controls["label-filter-card"]?.height ?? .infinity) < 100
        }
        #expect(controls["label-card-option-all"] != nil)
        #expect(controls["label-card-option-tag-Research tag 30"] != nil)
    }

    private func filterWindow(_ controller: NSViewController) -> NSWindow {
        let frame = CGRect(x: -10_000, y: -10_000, width: Self.windowWidth, height: Self.height)
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentViewController = controller
        window.setFrame(frame, display: false)
        return window
    }

    private func closeFilterWindow(_ window: NSWindow) {
        #expect(NSScreen.screens.allSatisfy { !$0.frame.intersects(window.frame) })
        #expect(!window.isVisible && !window.isKeyWindow && NSApp?.isActive != true)
        window.contentViewController = nil
        window.close()
    }

    private func settleFilter(in root: NSView, _ milestone: String, until condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(5)
        repeat {
            root.layoutSubtreeIfNeeded()
            if condition() { return }
            try await Task.sleep(for: .milliseconds(15))
        } while ContinuousClock.now < deadline
        try #require(condition(), Comment(rawValue: milestone))
    }

    private func clickFilterControl(_ rect: CGRect, in root: NSView) throws {
        let point = CGPoint(x: rect.midX, y: root.isFlipped ? rect.midY : root.bounds.height - rect.midY)
        let hit = try #require(root.hitTest(root.convert(point, to: root.superview)))
        // Use the native button under the pointer without dispatching a system mouse event.
        let button = try #require(hit as? NSButton)
        button.performClick(nil)
    }

    private struct OffscreenSweepToggleStyle: ToggleStyle {
        // Expose the actual toggle binding without dispatching events into a hidden window.
        func makeBody(configuration: Configuration) -> some View {
            configuration.label.layoutProbe("test-sweep-toggle", value: Binding(
                get: { configuration.isOn ? 1 : 0 },
                set: { configuration.isOn = $0 == 1 }
            ))
        }
    }

    @Test(arguments: SidebarTab.allCases)
    func pageFitsNarrowWindow(_ tab: SidebarTab) throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try fixture(tab: tab, in: directory.url)
        let width = host(page(tab), state: state, preferences: preferences)
            .sizeThatFits(in: CGSize(width: Self.pageWidth, height: Self.height)).width

        print("Narrow layout [\(tab.rawValue)]: \(width) / \(Self.pageWidth) pt")
        #expect(width > 0 && width <= Self.pageWidth)
    }

    @Test(arguments: SidebarTab.allCases, [false, true])
    func pageAndRailStayWithinWindowBounds(_ tab: SidebarTab, _ forceProbe: Bool) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try fixture(tab: tab, in: directory.url)
        var railMinX: CGFloat?
        var pageFrames: [PageBoundsKey.Part: CGRect] = [:]
        var probeFrames: [String: CGRect] = [:]
        let root = ProposalFillLayout(minWidth: ContentView.minimumWindowWidth, minHeight: Self.height) {
            ContentView(chartReplay: ChartReplayView(includesWebChart: false))
                .overlayPreferenceValue(RailAnchorKey.self) { anchors in
                    GeometryReader { _ in
                        Color.clear.onGeometryChange(for: CGFloat?.self) { geometry in
                            anchors[.tab(tab)].map { geometry[$0].minX - ContentView.railButtonInset }
                        } action: { railMinX = $0 }
                    }
                }
                .overlayPreferenceValue(PageBoundsKey.self) { anchors in
                    GeometryReader { _ in
                        Color.clear.onGeometryChange(for: [PageBoundsKey.Part: CGRect].self) { geometry in
                            anchors.mapValues { geometry[$0] }
                        } action: { pageFrames = $0 }
                    }
                }
        }
        .clipped()
        .modifier(LayoutProbeObserver { _, frames in probeFrames = frames })
        let controller = host(root, state: state, preferences: preferences)
        let proposal = CGSize(width: Self.windowWidth, height: Self.height)
        controller.view.setFrameSize(proposal)
        controller.view.layoutSubtreeIfNeeded()
        await Task.yield()
        controller.view.layoutSubtreeIfNeeded()

        let viewport = try #require(pageFrames[.viewport])
        let content = try #require(pageFrames[tab == .chart ? .chart : .content])
        print("Narrow layout [\(tab.rawValue) shell]: page \(content), clip \(viewport), rail minX \(String(describing: railMinX))")
        #expect(controller.view.window == nil)
        #expect(railMinX == 12)
        #expect(viewport.minX == Self.windowWidth - Self.pageWidth)
        #expect(viewport.width == Self.pageWidth)
        #expect(viewport.maxX == Self.windowWidth)
        #expect(content.width > 0)
        #expect(content.minX >= viewport.minX && content.maxX <= viewport.maxX)

        if tab == .chart {
            expectHorizontalContainment(try chartControls(in: controller.view, probes: probeFrames, forceProbe: forceProbe), in: viewport,
                                        label: "chart controls")
            return
        }

        let detailViewport = try #require(pageFrames[.detailViewport])
        let detailContent = try #require(pageFrames[.detailContent])
        #expect(detailViewport.minX == viewport.minX + 420 + ResizableSidebarPage.dividerWidth)
        #expect(detailViewport.maxX == viewport.maxX)
        expectHorizontalContainment(detailContent, in: detailViewport, label: "\(tab.rawValue) detail")

        if tab == .data {
            let fields = try dataDetailFields(in: controller.view, viewport: detailViewport, probes: probeFrames, forceProbe: forceProbe)
            expectHorizontalContainment(fields, in: detailViewport, label: "data detail document fields")
        } else {
            let body = try #require(pageFrames[.detailBody])
            expectHorizontalContainment(body, in: detailViewport, label: "\(tab.rawValue) inner detail")
            if tab == .strategies {
                expectHorizontalContainment(try #require(pageFrames[.strategyHeader]), in: detailViewport, label: "strategies header")
                expectHorizontalContainment(try #require(pageFrames[.strategyArchive]), in: detailViewport, label: "strategies archive")
                let recipe = try #require(pageFrames[.strategyRecipe])
                expectHorizontalContainment(recipe, in: detailViewport, label: "strategies recipe")
            }
        }
    }

    private func expectHorizontalContainment(_ content: CGRect, in viewport: CGRect, label: String) {
        let overflow = max(0, content.maxX - viewport.maxX)
        let measurement = "\(label): viewport x \(viewport.minX)...\(viewport.maxX), "
            + "content x \(content.minX)...\(content.maxX) (\(content.width) pt), right overflow \(overflow) pt"
        print(measurement)
        #expect(content.width.isFinite && content.width > 0, Comment(rawValue: measurement))
        #expect(content.minX >= viewport.minX - 0.5, Comment(rawValue: measurement))
        #expect(overflow <= 0.5, Comment(rawValue: measurement))
    }

    private func chartControls(in hostView: NSView, probes: [String: CGRect], forceProbe: Bool) throws -> CGRect {
        let views = descendants(of: hostView)
        let split = try #require(views.compactMap { $0 as? NSSplitView }.first { !$0.isVertical })
        let splitTop = split.convert(split.bounds, to: hostView).minY
        let controls = views.compactMap { $0 as? NSControl }.filter { control in
            !control.isDescendant(of: split) && !control.isHiddenOrHasHiddenAncestor && !control.bounds.isEmpty
                && control.convert(control.bounds, to: hostView).maxY <= splitTop + 0.5
        }
        // Require both selector- and replay-row controls before using their union.
        let selector = try #require(probes["chart-source"])
        let replay = try #require(probes["chart-replay"])
        #expect(selector.width > 0 && selector.height > 0 && selector.maxY <= splitTop + 0.5)
        #expect(replay.width > 0 && replay.height > 0 && replay.maxY <= splitTop + 0.5)
        #expect(controls.contains { $0 is NSSegmentedControl })
        if !forceProbe && controls.contains(where: { $0 is NSPopUpButton }) {
            print("CONTROL PATH chart-source AppKit")
            return controls.reduce(CGRect.null) { $0.union($1.convert($1.bounds, to: hostView)) }
        }
        if !forceProbe, let element = accessibilityNode("chart-source", in: hostView) {
            print("CONTROL PATH chart-source AX")
            #expect(!element.accessibilityFrame().isEmpty)
        } else {
            print("CONTROL PATH chart-source anchor")
            #expect(forceProbe || ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 27)
        }
        return controls.reduce(selector.union(replay)) { $0.union($1.convert($1.bounds, to: hostView)) }
    }

    private func dataDetailFields(in hostView: NSView, viewport: CGRect, probes: [String: CGRect], forceProbe: Bool) throws -> CGRect {
        let scroll = try #require(descendants(of: hostView).compactMap { $0 as? NSScrollView }.first { scroll in
            abs(scroll.convert(scroll.bounds, to: hostView).minX - viewport.minX) <= 0.5
        })
        let document = try #require(scroll.documentView)
        let fields = descendants(of: document).compactMap { $0 as? NSTextField }
            .filter { !$0.isHiddenOrHasHiddenAncestor && !$0.bounds.isEmpty }
        let observed = probes.filter { $0.key.hasPrefix("source-field-") }.map(\.value)
        try #require(observed.count == 6)
        #expect(observed.allSatisfy { $0.width > 0 && $0.height > 0 })
        if !forceProbe && !fields.isEmpty {
            print("CONTROL PATH source-fields AppKit")
            return fields.reduce(CGRect.null) { $0.union($1.convert($1.bounds, to: hostView)) }
        }
        if !forceProbe, let element = accessibilityNode("source-detail-path", in: hostView) {
            print("CONTROL PATH source-fields AX")
            #expect(!element.accessibilityFrame().isEmpty)
        } else {
            print("CONTROL PATH source-fields anchor")
            #expect(forceProbe || ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 27)
        }
        return observed.reduce(CGRect.null) { $0.union($1) }
    }

    private func descendants(of view: NSView) -> [NSView] {
        view.subviews.flatMap { [$0] + descendants(of: $0) }
    }

    private func host<V: View>(_ view: V, state: AppState, preferences: InMemoryTestPreferences)
        -> NSHostingController<some View> {
        NSHostingController(rootView: view.environmentObject(state).defaultAppStorage(preferences))
    }

    @ViewBuilder private func page(_ tab: SidebarTab) -> some View {
        switch tab {
        case .factors: FactorsView()
        case .strategies: StrategiesView()
        case .data: DataView()
        case .chart: ChartReplayView(includesWebChart: false)
        }
    }

    func fixture(tab: SidebarTab, in directory: URL, client: EngineClient? = nil) throws -> (AppState, InMemoryTestPreferences) {
        let widths: [String: Any] = Dictionary(uniqueKeysWithValues: ResizableSidebarPage.allCases.map {
            ($0.widthKey, 420.0)
        })
        let preferences = InMemoryTestPreferences(values: widths)
        let state = AppState(preferences: preferences,
                             recentStore: RecentWorkspacesStore(fileURL: directory.appendingPathComponent("recent.json")),
                             engineManager: EngineProcessManager(binaryURL: directory.appendingPathComponent("qb"),
                                                                 logURL: directory.appendingPathComponent("engine.log"),
                                                                 symlinkURL: directory.appendingPathComponent("bin/qb")),
                             client: client, defaultWorkspaceURL: directory, environment: [:], detectMCPStatuses: { [] })
        let source = try decodeWire(SourceInfo.self, from: """
        {"id":"\(longName)","name":"\(longName)","market":"US","frequency":"1d","timezone":"America/New_York",
         "currency":"USD","adjustment":"\(longName)","path":"fixtures/prices","adapter":"csv",
         "fields":["open","close"],"memberships":[]}
        """)
        let universe = UniverseInfo(id: "fixture", name: longName, market: "US", kind: "all",
                                    source: source.id, membership: nil, symbols: [])
        state.workspace = WorkspaceInfo(name: "Layout fixture", rootDir: directory.path, baseCurrency: "USD",
                                        defaultUniverse: universe.id, registryPath: "fixtures/registry",
                                        sources: [source], universes: [universe], markets: [])
        state.sources = [source]
        state.evalSourceId = source.id
        state.factors = (0..<8).map { index in
            FactorSpec(id: "factor-\(index)", name: longName, version: "1", category: "momentum",
                       source: FactorSource(type: "dsl", expression: "rank(returns(close, 20))"),
                       tags: [], description: "Layout fixture", createdBy: "test",
                       requires: (0..<20).map { "\($0)_\(longName)" })
        }
        state.selectedFactorId = state.factors.first?.id
        let run = try fixtureRun(source: source, universe: universe, factors: state.factors)
        let parent = try fixtureRun(source: source, universe: universe, factors: state.factors, id: "parent", parent: nil)
        let child = try fixtureRun(source: source, universe: universe, factors: state.factors, id: "child", parent: run.runId)
        state.runs = [parent, run, child]
        state.selectedRunId = run.runId
        let equityStart = try #require(QB.date("2025-01-01"))
        state.equityCurves[run.runId] = (0..<520).map { index in
            let date = QB.dateParser.string(from: equityStart.addingTimeInterval(Double(index) * 86_400))
            return EquityPoint(date: date, equity: 1 + Double(index) / 1000, drawdown: -Double(index % 31) / 100,
                               benchmarkEquity: 1 + Double(index) / 2000, benchmarkDrawdown: 0, dailyReturn: 0,
                               grossExposure: 1, cash: nil, marginUsed: nil, netExposure: nil)
        }
        state.selectedSymbol = "US:\(longName)"
        state.chartFactorId = state.selectedFactorId
        state.brushedRange = ["2026-01-01T09:30:00-05:00", "2026-01-31T16:00:00-05:00"]
        state.selectedTab = tab
        return (state, preferences)
    }

    private func fixtureRun(source: SourceInfo, universe: UniverseInfo, factors: [FactorSpec],
                            id: String = "layout-run", parent: String? = "parent",
                            sweepID: String? = nil) throws -> BacktestRunSummary {
        let signals = factors.enumerated().map { index, factor in
            "{\"factor_id\":\"\(factor.id)\",\"weight\":\(Double(index + 1) / 36)}"
        }.joined(separator: ",")
        let spec = try decodeWire(StrategySpecSummary.self, from: """
        {"id":"fixture","name":"\(longName)","signals":[\(signals)],
         "portfolio":{"direction":"long_only","weighting":"equal","rebalance":"weekly_mon"}}
        """)
        let metrics = PerformanceMetrics(totalReturn: 0, cagr: 0, annualVol: 0, sharpe: 0, sortino: 0,
                                         maxDd: 0, calmar: 0, turnoverAnnual: 0, winRate: 0, tradeCount: 0)
        return BacktestRunSummary(
            runId: id, strategyId: spec.id, strategyName: spec.name,
            universeId: universe.id, sourceId: source.id, timeframe: "1d", window: nil, benchmark: nil,
            execution: nil, parentRunId: parent, sweepId: sweepID, purpose: nil, hypothesisId: nil,
            changeNote: "", createdAt: "2026-01-01", createdBy: "Claude", verdict: "unreviewed", verdictReason: "",
            snoopingGuard: SnoopingGuard(oosWindow: [], oosAccessCount: 0, isTrulyUnseen: true, complianceWarnings: []),
            metrics: RunMetricsBundle(full: metrics, inSample: metrics, outOfSample: metrics,
                                      benchmarkFull: metrics, benchmarkOos: metrics),
            costSensitivity: [], yearlyReturns: [], spec: spec, origin: nil
        )
    }
}

@MainActor
@Test(arguments: [CGFloat(620), CGFloat(900)])
func evaluationLoadingKeepsScopeAndMetricsInPlace(width: CGFloat) async throws {
    let result = FactorEvaluation(factorId: "demo", universeId: "demo", sourceId: "demo",
                                  window: [], forwardDays: 5, meanIc: 0, stdIc: 0, icir: 0,
                                  meanRankIc: 0, rankIcir: 0, icPositiveRatio: 0, avgDailyTurnover: 0,
                                  quantileCagr: [], longShortCagr: 0, icSeries: [], quantileCurves: [])

    func positions(isLoading: Bool) async throws -> (CGRect, CGRect) {
        var scope: CGRect?
        var metrics: CGRect?
        let coordinateSpace = "evaluation-test-viewport"
        let view = VStack(alignment: .leading, spacing: 16) {
            Text("Scope").onGeometryChange(for: CGRect.self) {
                $0.frame(in: .named(coordinateSpace))
            } action: { scope = $0 }
            FactorsView.EvaluationMetrics(result: isLoading ? nil : result, isLoading: isLoading)
                .onGeometryChange(for: CGRect.self) {
                    $0.frame(in: .named(coordinateSpace))
                } action: { metrics = $0 }
        }
        let controller = NSHostingController(rootView: view.fixedSize(horizontal: false, vertical: true)
            .frame(width: width, height: 360)
            .coordinateSpace(name: coordinateSpace))
        let window = NSWindow(contentRect: CGRect(x: -10_000, y: -10_000, width: width, height: 360),
                              styleMask: [.titled], backing: .buffered, defer: false)
        window.contentViewController = controller
        defer { window.contentViewController = nil }
        controller.view.superview?.layoutSubtreeIfNeeded()
        controller.view.layoutSubtreeIfNeeded()
        await Task.yield()
        controller.view.layoutSubtreeIfNeeded()
        #expect(!window.isVisible)
        if isLoading {
            let before = (scope, metrics)
            try await Task.sleep(for: .milliseconds(5300))
            controller.view.layoutSubtreeIfNeeded()
            #expect(before.0 == scope)
            #expect(before.1 == metrics)
        }
        return try (#require(scope), #require(metrics))
    }

    let loading = try await positions(isLoading: true)
    let loaded = try await positions(isLoading: false)
    #expect(loading.0.minY == loaded.0.minY, "The controls above metrics moved during loading")
    #expect(loading.1.minY == loaded.1.minY)
    #expect(loading.1.height == loaded.1.height)
    #expect(loaded.1.height == (width < 830 ? 162 : 76))
}
