import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
@Suite(.serialized)
struct LabelsTests {
    @Test func filtersByNameIDAndTagAndKeepsArchivedOutOfVisible() {
        let momentum = LabelItem(id: "mom_20", name: "Trend")
        let mean = LabelItem(id: "mr_10", name: "Mean Reversion")
        let retired = LabelItem(id: "mom_5", name: "Short Trend")
        let unlabeled = LabelItem(id: "raw", name: "Volume")
        let items = [momentum, mean, retired, unlabeled]
        let labels = [
            momentum.label("Liquid", "Trendline"),
            mean.label("liquid", "Alternative"),
            retired.label("LIQUID", "Short", archived: true),
        ].reduce(into: [LabelKey: ResearchLabel]()) { $0[$1.key] = $1 }

        func expect(_ query: String, _ tag: String?, visible: [LabelItem], archived: [LabelItem]) {
            let result = SidebarFilter.apply(items, labels, query: query, tag: tag)
            #expect(result.visible == visible)
            #expect(result.archived == archived)
        }

        expect("", nil, visible: [momentum, mean, unlabeled], archived: [retired])
        expect("  tReNd  ", "LIQUID", visible: [momentum], archived: [retired])
        expect("mR_10", "liquid", visible: [mean], archived: [])
        expect("Liq", nil, visible: [momentum, mean], archived: [retired])
        expect("SHOr", "Short", visible: [], archived: [retired])
        expect("", "Liq", visible: [], archived: [])
        expect("volume", "liquid", visible: [], archived: [])
        #expect(SidebarFilter.tags(in: items, labels: labels) == ["Alternative", "Liquid", "Short", "Trendline"])
    }

    @Test func validatesTrimmedScalarLength() throws {
        let combining = String(repeating: "e\u{0301}", count: 16)
        #expect(try LabelTagValidation.validate(["  a\u{3000}", combining]) == ["a", combining])
        #expect(throws: LabelTagValidation.length) { try LabelTagValidation.validate(["  "]) }
        #expect(throws: LabelTagValidation.length) { try LabelTagValidation.validate([combining + "a"]) }
    }

    @Test func validatesRawCharacters() throws {
        #expect(try LabelTagValidation.validate(["a，b", "a\u{200D}b"]) == ["a，b", "a\u{200D}b"])
        #expect(throws: LabelTagValidation.characters) { try LabelTagValidation.validate(["a,b"]) }
        for character in ["\n", "\t", "\u{007F}", "\u{0085}"] {
            #expect(throws: LabelTagValidation.characters) { try LabelTagValidation.validate([character + "a"]) }
        }
    }

    @Test func validatesCountBeforeCaseInsensitiveDeduplication() throws {
        #expect(try LabelTagValidation.validate([]).isEmpty)
        #expect(try LabelTagValidation.validate((1...32).map { "Tag \($0)" }).count == 32)
        #expect(try LabelTagValidation.validate([" One ", "ONE", "Two"]) == ["One", "Two"])
        #expect(try LabelTagValidation.validate(["é", "e\u{0301}"]).count == 2)
        #expect(throws: LabelTagValidation.count) {
            try LabelTagValidation.validate(Array(repeating: "tag", count: 33))
        }
    }

    @Test func decodesLabelsAndUsesTheWireContract() async throws {
        let client = makeClient()
        let labels = try await client.fetchLabels()
        #expect(labels == [
            ResearchLabel(kind: .factor, id: "alpha/beta", tags: ["Daily"], archived: true,
                          archivedAt: "2026-12-01T00:00:00Z", archivedBy: "agent", updatedAt: "2026-12-02T00:00:00Z"),
            ResearchLabel(kind: .run, id: "raw", tags: [], archived: false),
        ])
        let restored = try await client.setLabels(kind: .factor, id: "alpha/beta", tags: nil, archived: false)
        #expect(restored.key == labels[0].key)
        #expect(restored.tags == ["Daily"])
        #expect(!restored.archived && restored.archivedAt == nil && restored.archivedBy == nil)
    }

    @Test func failedWritesRestoreTheConfirmedLabelAndKeepSelection() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try LayoutOverflowTests().fixture(tab: .factors, in: directory.url, client: makeClient()).0
        let key = try #require(state.factors.first?.labelKey)
        let confirmed = ResearchLabel(kind: key.kind, id: key.id, tags: ["Base"], archived: false)
        state.labels[key] = confirmed

        try state.editLabel(key, .archive(true))
        #expect(state.labels[key]?.archived == true)
        #expect(state.selectedFactorId == key.id)
        try await waitUntil { state.labels[key] == confirmed && state.statusBanner != nil }
        #expect(state.statusBanner?.contains("Rejected") == true)
        #expect(state.selectedFactorId == key.id)
    }

    @Test func detailTagRendersInGrayWithoutCloseButton() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try LayoutOverflowTests().fixture(tab: .factors, in: directory.url).0
        let key = try #require(state.factors.first?.labelKey)
        let tag = "Momentum"
        state.labels[key] = ResearchLabel(kind: key.kind, id: key.id, tags: [tag, "Daily"], archived: false)
        let foregroundPID = NSWorkspace.shared.frontmostApplication?.processIdentifier
        let window = offscreenWindow(width: 320, height: 100) {
            LabelEditor(key: key)
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .background(.white)
                .accentColor(.blue)
                .environment(\.colorScheme, .light)
                .environmentObject(state)
        }
        defer { close(window) }
        let root = try #require(window.contentView)
        try await Task.sleep(for: .milliseconds(80))
        root.layoutSubtreeIfNeeded()
        let bitmap = try #require(root.bitmapImageRepForCachingDisplay(in: root.bounds))
        root.cacheDisplay(in: root.bounds, to: bitmap)
        let scale = CGFloat(bitmap.pixelsWide) / root.bounds.width
        let y = Int(12 * scale)
        let fill = try #require(bitmap.colorAt(x: Int(4 * scale), y: y)?.usingColorSpace(.sRGB))
        #expect(fill.redComponent < 0.99 && fill.redComponent > 0.7)
        #expect(abs(fill.redComponent - fill.blueComponent) < 0.03)

        // At the capsule's midline, the first white pixel after the fill marks its trailing edge.
        let trailing = try #require((Int(4 * scale)..<bitmap.pixelsWide).first { x in
            guard let pixel = bitmap.colorAt(x: x, y: y)?.usingColorSpace(.sRGB) else { return false }
            return min(pixel.redComponent, pixel.greenComponent, pixel.blueComponent) > 0.995
        })
        let text = NSHostingView(rootView: Text(verbatim: tag).font(.callout.weight(.medium)))
        let expectedWidth = text.fittingSize.width + 16
        #expect(abs(CGFloat(trailing) / scale - expectedWidth) <= 1,
                "The capsule must fit the label text and its padding with no inline close control")
        #expect(NSWorkspace.shared.frontmostApplication?.processIdentifier == foregroundPID)
    }

    @Test func detailTagMenuAndAccessibilityHandlerUsePersistedDeletion() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try LayoutOverflowTests().fixture(tab: .factors, in: directory.url, client: makeClient()).0
        let key = try #require(state.factors.first?.labelKey)
        let confirmed = ResearchLabel(kind: key.kind, id: key.id, tags: ["Momentum", "Daily"], archived: false)
        state.labels[key] = confirmed
        let foregroundPID = NSWorkspace.shared.frontmostApplication?.processIdentifier

        // The hidden SwiftUI host exposes neither its AX children nor menu(for:).
        // Materialize the production context-menu content without presenting it.
        let removal = LabelEditor.TagRemoval(state: state, key: key, tag: "Momentum")
        let menu = NSHostingMenu(rootView: removal.menuItem)
        menu.update()
        #expect(menu.items.map(\.title) == [String(localized: "删除标签")])
        let item = try #require(menu.items.first)
        #expect(item.isEnabled)
        menu.performActionForItem(at: 0)
        #expect(state.labels[key]?.tags == ["Daily"])
        try await waitUntil { state.labels[key] == confirmed && state.statusBanner != nil }
        #expect(state.statusBanner?.contains("Rejected") == true)

        // Exercise the production handler wired to the named VoiceOver action.
        LabelEditor.TagRemoval(state: state, key: key, tag: "Daily").perform()
        #expect(state.labels[key]?.tags == ["Momentum"])
        try await waitUntil { state.labels[key]?.updatedAt == "detail-confirmed" }
        #expect(state.labels[key]?.tags == ["Momentum"])
        #expect(NSWorkspace.shared.frontmostApplication?.processIdentifier == foregroundPID)
    }

    @Test func deleteTagUsesTheGlossaryInAllLanguages() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let compiled = try CompiledCatalog(in: directory.url)
        for (language, expected) in [("zh-Hans", "删除标签"), ("zh-Hant", "刪除標籤"), ("en", "Delete Tag")] {
            let bundle = try compiled.bundle(for: language)
            #expect(bundle.localizedString(forKey: "删除标签", value: nil, table: nil) == expected)
        }
    }

    @Test func quickEditsReplayOverTheLastAcknowledgedState() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try LayoutOverflowTests().fixture(tab: .factors, in: directory.url, client: makeClient()).0
        let key = LabelKey(kind: .factor, id: "queued")
        state.labels[key] = ResearchLabel(kind: key.kind, id: key.id, tags: ["Base"], archived: false)

        try state.editLabel(key, .add("First"))
        try state.editLabel(key, .add("Second"))
        try state.editLabel(key, .archive(true))
        #expect(state.labels[key]?.tags == ["Base", "First", "Second"])
        #expect(state.labels[key]?.archived == true)
        try await waitUntil { state.labels[key]?.updatedAt == "archive-confirmed" }
        #expect(state.statusBanner?.contains("Rejected") == true)
        #expect(state.labels[key]?.tags == ["Base", "Second"])
        #expect(state.labels[key]?.archived == true)
    }

    @Test func aPendingFailureCannotRollBackAcrossWorkspaceGenerations() async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = try LayoutOverflowTests().fixture(tab: .factors, in: directory.url, client: makeClient()).0
        let key = try #require(state.factors.first?.labelKey)
        try state.editLabel(key, .archive(true))
        await Task.yield()
        state.shutdownEngine()
        let next = ResearchLabel(kind: key.kind, id: key.id, tags: ["New workspace"], archived: false)
        state.labels[key] = next
        try await Task.sleep(for: .milliseconds(180))
        #expect(state.labels[key] == next)
        #expect(state.statusBanner == nil)
    }

    @Test(arguments: [SidebarTab.factors, .strategies])
    func listHitTestsPassBelowFilter(_ tab: SidebarTab) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let (state, preferences) = try LayoutOverflowTests().fixture(tab: tab, in: directory.url)
        let key = try #require(tab == .factors ? state.factors.first?.labelKey : state.runs.first?.labelKey)
        state.labels[key] = ResearchLabel(kind: key.kind, id: key.id, tags: ["Daily", "Liquid"], archived: false)
        var filterBounds: CGRect?
        let window = offscreenWindow {
            page(tab)
                .environmentObject(state)
                .defaultAppStorage(preferences)
                .overlayPreferenceValue(LabelSidebarBounds.self) { anchors in
                    GeometryReader { _ in
                        Color.clear.onGeometryChange(for: CGRect?.self) { geometry in
                            anchors[.filter].map { geometry[$0] }
                        } action: { filterBounds = $0 }
                    }
                    .allowsHitTesting(false)
                }
        }
        defer { close(window) }
        let root = try #require(window.contentView)
        try await waitUntil {
            root.layoutSubtreeIfNeeded()
            return filterBounds != nil && descendants(root).contains { ($0 as? NSTableView)?.numberOfRows ?? 0 > 1 }
        }

        let filter = try #require(filterBounds)
        let table = try #require(descendants(root).compactMap { $0 as? NSTableView }.first)
        let row = table.rect(ofRow: 1)
        for x in [30.0, 80.0, 150.0] {
            let local = NSPoint(x: x, y: row.midY)
            let inRoot = table.convert(local, to: root)
            let yFromTop = root.isFlipped ? inRoot.y : root.bounds.height - inRoot.y
            #expect(yFromTop > filter.maxY)
            #expect(table.row(at: local) == 1)
            let hit = try #require(root.hitTest(root.convert(inRoot, to: root.superview)))
            #expect(hit === table || hit.isDescendant(of: table))
        }
    }

    @Test func countsExcludeArchivesAndDeduplicateTagsPerItem() {
        let first = LabelItem(id: "first", name: "First")
        let second = LabelItem(id: "second", name: "Second")
        let untagged = LabelItem(id: "untagged", name: "Untagged")
        let archived = LabelItem(id: "archived", name: "Archived")
        let labels = [
            first.labelKey: first.label("Momentum", "MOMENTUM", "Daily"),
            second.labelKey: second.label("momentum"),
            archived.labelKey: archived.label("Momentum", "Old", archived: true),
        ]
        let items = [first, second, untagged, archived]
        let counts = LabelFilterCounts(items: items, labels: labels)
        #expect(counts.count(for: nil) == 3)
        #expect(counts.count(for: "momentum") == 2)
        #expect(counts.count(for: "DAILY") == 1)
        #expect(counts.count(for: "Old") == 0)
        #expect(SidebarFilter.tags(in: items, labels: labels).contains("Old"))
    }

    @Test func cardChipSeparatesTagNameAndCountBySixPoints() async throws {
        var frames: [String: CGRect] = [:]
        let window = offscreenWindow(width: 240, height: 80) {
            LabelFilterChip(tag: "Momentum", selection: nil, count: 12) {}
                .modifier(LayoutProbeObserver { _, rectangles in frames = rectangles })
        }
        defer { close(window) }
        let root = try #require(window.contentView)
        try await waitUntil {
            root.layoutSubtreeIfNeeded()
            return frames["label-filter-chip-name"] != nil && frames["label-filter-chip-count"] != nil
        }
        let name = try #require(frames["label-filter-chip-name"])
        let count = try #require(frames["label-filter-chip-count"])
        #expect(name.width > 0 && count.width > 0)
        #expect(abs(count.minX - name.maxX - 6) < 0.01)
    }

    @Test(arguments: [5, 6])
    func cardSearchAppearsAtSixTags(_ quantity: Int) async throws {
        let item = LabelItem(id: "item", name: "Fixture")
        let tags = (1...quantity).map { "Tag \($0)" }
        let label = ResearchLabel(kind: item.labelKey.kind, id: item.id, tags: tags, archived: false)
        let counts = LabelFilterCounts(items: [item], labels: [item.labelKey: label])
        var frames: [String: CGRect] = [:]
        let window = offscreenWindow(width: 300, height: 450) {
            LabelFilterCard(state: LabelFilterCardState(), selection: .constant(nil), tags: tags, counts: counts)
                .modifier(LayoutProbeObserver { _, rectangles in frames = rectangles })
        }
        defer { close(window) }
        let root = try #require(window.contentView)
        try await waitUntil {
            root.layoutSubtreeIfNeeded()
            return frames["label-card-option-all"] != nil
        }
        #expect((frames["label-card-search"] != nil) == (quantity == 6))
        if quantity == 5 {
            let card = try #require(frames["label-filter-card"])
            let content = try #require(frames["label-card-content"])
            #expect(abs(card.height - content.height - 32) < 0.01)
        }
    }

    @Test func cardLabelsUseTheTagGlossaryInAllLanguages() throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let compiled = try CompiledCatalog(in: directory.url)
        for (language, open, clear, search, noMatches) in [
            ("zh-Hans", "按标签筛选", "清除标签筛选", "搜索标签", "没有匹配的标签"),
            ("zh-Hant", "依標籤篩選", "清除標籤篩選", "搜尋標籤", "沒有相符的標籤"),
            ("en", "Filter by tag", "Clear tag filter", "Search tags", "No matching tags"),
        ] {
            let bundle = try compiled.bundle(for: language)
            #expect(bundle.localizedString(forKey: "按标签筛选", value: nil, table: nil) == open)
            #expect(bundle.localizedString(forKey: "清除标签筛选", value: nil, table: nil) == clear)
            #expect(bundle.localizedString(forKey: "搜索标签", value: nil, table: nil) == search)
            #expect(bundle.localizedString(forKey: "没有匹配的标签", value: nil, table: nil) == noMatches)
        }
    }

    @Test func cardSearchAlwaysKeepsAllFirstAndReturnChoosesTheFirstMatch() {
        let card = LabelFilterCardState()
        let tags = ["Liquid Equity", "Daily", "ILLIQUID", "Weekly"]
        var selection: String? = "Daily"
        let binding = Binding(get: { selection }, set: { selection = $0 })
        card.open()
        #expect(card.options(in: tags) == [nil, "Liquid Equity", "Daily", "ILLIQUID", "Weekly"])
        card.query = " LiQuId "
        #expect(card.options(in: tags) == [nil, "Liquid Equity", "ILLIQUID"])
        card.submit(in: tags, selection: binding)
        #expect(selection == "Liquid Equity")
        #expect(!card.isOpen)
        #expect(card.query.isEmpty)

        card.open()
        card.query = "missing"
        #expect(card.options(in: tags) == [nil])
        card.submit(in: tags, selection: binding)
        #expect(selection == "Liquid Equity")
        #expect(card.isOpen)
        #expect(card.query == "missing")
        card.dismiss() // Esc and the popover dismissal binding both use this action.
        #expect(selection == "Liquid Equity")
        #expect(!card.isOpen)
        #expect(card.query.isEmpty)
        card.open()
        card.query = "weekly"
        card.open()
        #expect(card.query.isEmpty)
        card.submit(in: tags, selection: binding)
        #expect(selection == nil)
        #expect(!card.isOpen)
    }

    @Test func clickingCardTagClosesItAndChangesSelection() async throws {
        let card = LabelFilterCardState()
        let item = LabelItem(id: "item", name: "Fixture")
        let tags = (1...30).map { "Tag \($0)" }
        let labels = [item.labelKey: ResearchLabel(kind: item.labelKey.kind, id: item.id,
                                                   tags: tags, archived: false)]
        let counts = LabelFilterCounts(items: [item], labels: labels)
        let ordered = SidebarFilter.tags(in: [item], labels: labels)
        let target = "Tag 26"
        let input = SidebarFilterInput()
        var frames: [String: CGRect] = [:]
        var probes: [String: LayoutProbe] = [:]
        let window = offscreenWindow(width: 540, height: 450) {
            SidebarSelectionHarness(selection: nil) { selection in
                HStack(alignment: .top, spacing: 0) {
                    LabelSidebarFilter(query: .constant(input.query), selection: selection, items: [item], labels: labels)
                        .frame(width: 220)
                        .environment(\.offscreenLabelFilterCard, card)
                    LabelFilterCard(state: card, selection: selection, tags: ordered, counts: counts)
                }
                .onChange(of: selection.wrappedValue) { _, tag in input.selection = tag }
                .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                .modifier(LayoutProbeObserver { probes = $0; frames = $1 })
            }
        }
        defer { close(window) }
        let root = try #require(window.contentView)
        func click(_ key: String) throws {
            let rect = try #require(frames[key])
            let point = CGPoint(x: rect.midX, y: root.isFlipped ? rect.midY : root.bounds.height - rect.midY)
            let hit = try #require(root.hitTest(root.convert(point, to: root.superview)))
            try #require(hit as? NSButton).performClick(nil)
        }
        let button = "labels-filter-card-button"
        let option = "label-card-option-tag-\(target)"
        let active = "labels-filter-selection"
        try await waitUntil("Sidebar filter button") {
            root.layoutSubtreeIfNeeded()
            return frames[button] != nil
        }
        #expect(frames[active] == nil)
        try click(button)
        try await waitUntil("Card opens") { card.isOpen }
        card.query = "tAg 26"
        try await waitUntil("Card filters its options") {
            root.layoutSubtreeIfNeeded()
            return frames[option] != nil && frames["label-card-option-tag-Tag 25"] == nil
        }
        #expect(probes[option]?.titles == ["1"])
        #expect(probes["label-card-option-all"]?.titles == ["1"])
        try click(option)
        try await waitUntil("Card click updates selection") { input.selection == target }
        #expect(!card.isOpen)
        #expect(card.query.isEmpty)
        #expect(input.query == "sidebar query")
    }

    @Test func clearFilterButtonRestoresAll() async throws {
        let item = LabelItem(id: "item", name: "Fixture")
        var selection: String? = "Daily"
        var frames: [String: CGRect] = [:]
        let window = offscreenWindow(width: 250, height: 120) {
            SidebarSelectionHarness(selection: "Daily") { selectionBinding in
                LabelSidebarFilter(query: .constant(""), selection: selectionBinding,
                                   items: [item], labels: [item.labelKey: item.label("Daily")])
                    .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
                    .onChange(of: selectionBinding.wrappedValue) { _, tag in selection = tag }
                    .modifier(LayoutProbeObserver { _, rectangles in frames = rectangles })
            }
        }
        defer { close(window) }
        let root = try #require(window.contentView)
        try await waitUntil("Selected tag and its clear button") {
            root.layoutSubtreeIfNeeded()
            return frames["labels-filter-clear"] != nil
        }
        let chip = try #require(frames["labels-filter-selection"])
        let search = try #require(frames["labels-sidebar-search"])
        #expect(chip.minY > search.maxY)
        let rect = try #require(frames["labels-filter-clear"])
        let point = CGPoint(x: rect.midX, y: root.isFlipped ? rect.midY : root.bounds.height - rect.midY)
        let hit = root.hitTest(root.convert(point, to: root.superview)) as? NSButton
        try #require(hit).performClick(nil)
        try await waitUntil("Clearing restores the unfiltered selection") {
            root.layoutSubtreeIfNeeded()
            return selection == nil && frames["labels-filter-selection"] == nil
        }
    }

    @Test func sidebarSearchDoesNotChangeFilterCounts() async throws {
        let momentum = LabelItem(id: "momentum", name: "Momentum")
        let reversal = LabelItem(id: "reversal", name: "Reversal")
        let items = [momentum, reversal]
        let labels = [momentum.labelKey: momentum.label("Daily"),
                      reversal.labelKey: reversal.label("Weekly")]
        @Bindable var input = SidebarFilterInput()
        input.query = ""
        var queryAtReadout: String?
        var counts: [String] = []
        let window = offscreenWindow(width: 300, height: 120) {
            LabelSidebarFilter(query: $input.query, selection: $input.selection, items: items, labels: labels)
                .overlayPreferenceValue(LayoutProbeKey.self) { probes in
                    Color.clear.onChange(of: input.query, initial: true) { _, query in
                        queryAtReadout = query
                        counts = probes["labels-filter-card-button"]?.titles ?? []
                    }.allowsHitTesting(false)
                }
        }
        defer { close(window) }
        let root = try #require(window.contentView)
        try await waitUntil {
            root.layoutSubtreeIfNeeded()
            return queryAtReadout == ""
        }
        #expect(counts == ["2", "Daily 1", "Weekly 1"])
        input.query = "Reversal"
        try await waitUntil {
            root.layoutSubtreeIfNeeded()
            return queryAtReadout == "Reversal"
        }
        #expect(SidebarFilter.apply(items, labels, query: input.query, tag: nil).visible == [reversal])
        #expect(counts == ["2", "Daily 1", "Weekly 1"])
    }

    @Test func onlyLabelChipsAndPreservedUsesHaveCapsules() throws {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("Sources/QuantBenchApp")
        let files = try #require(FileManager.default.enumerator(at: root, includingPropertiesForKeys: nil))
            .compactMap { $0 as? URL }.filter { $0.pathExtension == "swift" }
        var matches: [String] = []
        for file in files {
            let source = try String(contentsOf: file, encoding: .utf8)
            #expect(source.range(of: #"(?m)^\s*import\s+Charts\b"#, options: .regularExpression) == nil)
            guard file.lastPathComponent != "LabelChips.swift" else { continue }
            let path = file.path.replacingOccurrences(of: root.path + "/", with: "")
            let lines = source.components(separatedBy: .newlines)
            for index in lines.indices {
                let line = lines[index]
                let uses = line.ranges(of: #/\bCapsule\b/#)
                if uses.isEmpty { continue }
                let precedingLines = switch path {
                case "Views/FactorsView.swift": 4
                case "Views/DataView.swift" where line.contains(".background"): 5
                default: 2
                }
                let start = max(0, index - precedingLines)
                let control = path == "Views/CompareViews.swift"
                    ? lines[..<index].last(where: { $0.contains("private var ") }).map {
                        $0.trimmingCharacters(in: .whitespaces) + " | "
                    } ?? "" : ""
                let end = min(lines.count - 1, index + 2)
                let context = lines[start...end].map { $0.trimmingCharacters(in: .whitespaces) }
                    .filter { !$0.isEmpty }.joined(separator: " | ")
                matches.append(contentsOf: uses.map { _ in "\(path): \(control)\(context)" })
            }
        }
        let preserved = [
            "Theme.swift: HStack(spacing: 2) { | ForEach(0..<3, id: \\.self) { _ in | Capsule().fill(color).frame(width: 4, height: 2) | } | }",
            "Theme.swift: } | } else { | Capsule().fill(color).frame(width: 14, height: 2.5) | } | Text(label)",
            "Views/ChartReplayView.swift: .padding(.vertical, 4) | .frame(maxWidth: 260) | .background(Color.accentColor.opacity(0.16), in: Capsule()) | }",
            "Views/CompareViews.swift: private var runChips: some View { | .menuStyle(.borderlessButton) | .fixedSize() | .background(.fill.quaternary, in: Capsule()) | } | }",
            "Views/ContentView.swift: } | Capsule() | .fill(Color(nsColor: .separatorColor)) | .frame(width: 26, height: 1)",
            "Views/ContentView.swift: .glassEffect(.regular.interactive(), in: .capsule) | .overlay { | Capsule() | .strokeBorder( | LinearGradient(colors: [.white.opacity(0.34), .white.opacity(0.08), .white.opacity(0.16)],",
            "Views/ContentView.swift: .glassEffect(.regular, in: .capsule) | .overlay { | Capsule().strokeBorder(.white.opacity(0.18), lineWidth: 1) | } | .shadow(color: .black.opacity(0.3), radius: 12, y: 6)",
            "Views/ContentView.swift: .padding(.vertical, 8) | .glassEffect(.regular, in: .capsule) | .contentShape(Capsule()) | .frame(maxWidth: Self.maximumWidth, alignment: .leading) | }",
            "Views/ContentView.swift: .padding(.horizontal, 14) | .padding(.vertical, 8) | .background(.regularMaterial, in: Capsule()) | .shadow(color: .black.opacity(0.15), radius: 8, y: 2) | }",
            "Views/DataView.swift: Text(\"默认数据源\") | .font(.callout.weight(.medium)) | .foregroundStyle(Color.accentColor) | .padding(.horizontal, 9) | .padding(.vertical, 3) | .background(Color.accentColor.opacity(0.14), in: Capsule()) | } | Spacer()",
            "Views/DataView.swift: .padding(.horizontal, 9) | .padding(.vertical, 3) | .overlay(Capsule().strokeBorder(.separator)) | }",
            "Views/DataView.swift: Text(\"默认标的池\") | .font(.callout.weight(.medium)) | .foregroundStyle(Color.accentColor) | .padding(.horizontal, 9) | .padding(.vertical, 3) | .background(Color.accentColor.opacity(0.14), in: Capsule()) | } | Spacer()",
            "Views/DataView.swift: .padding(.horizontal, 6) | .padding(.vertical, 2) | .overlay(Capsule().strokeBorder(.separator)) | .help(\"该市场的默认数据源：因子和策略未指定数据源时使用\") | }",
            "Views/FactorsView.swift: Text(label) | .font(.caption.monospaced()) | .padding(.horizontal, 8) | .padding(.vertical, 3) | .background(.fill.quaternary, in: Capsule()) | } | .buttonStyle(.plain)",
            "Views/OverviewView.swift: .foregroundStyle(.secondary) | GeometryReader { geo in | Capsule() | .fill(QB.signColor(pt.oosCagr).opacity(0.7)) | .frame(width: max(3, geo.size.width * abs(pt.oosCagr) / maxAbs), height: 6)",
            "Views/OverviewView.swift: .padding(.horizontal, 5) | .padding(.vertical, 1) | .background(.fill.tertiary, in: Capsule()) | } | }",
            "Views/OverviewView.swift: ZStack(alignment: pnl >= 0 ? .leading : .trailing) { | Color.clear.frame(width: Self.barMaxWidth, height: 6) | Capsule() | .fill(QB.signColor(pnl).opacity(0.68)) | .frame(width: barW, height: 6)",
        ]
        #expect(matches.sorted() == preserved.sorted())
    }

    @Test func factorCompareMenuAndCategoryPresetsHaveFivePointCorners() throws {
        let root = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent().appendingPathComponent("Sources/QuantBenchApp/Views")
        let compare = try String(contentsOf: root.appendingPathComponent("CompareViews.swift"), encoding: .utf8)
        let menu = try #require(compare.range(of: #"(?s)ForEach\(remainingFactors\).*?\.fixedSize\(\)\s*(\.background\([^\n]+)"#,
                                             options: .regularExpression))
        #expect(compare[menu].hasSuffix(".background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 5))"))

        let factors = try String(contentsOf: root.appendingPathComponent("FactorsView.swift"), encoding: .utf8)
        let preset = try #require(factors.range(of: #"(?s)Text\(preset\.name\).*?(\.background\([^\n]+)"#,
                                               options: .regularExpression))
        #expect(factors[preset].hasSuffix(".background(.fill.quaternary, in: RoundedRectangle(cornerRadius: 5))"))
    }

    private func makeClient() -> EngineClient {
        let config = URLSessionConfiguration.ephemeral
        config.protocolClasses = [LabelFixtureProtocol.self]
        let client = EngineClient(configuration: config)
        client.connect(to: URL(string: "https://labels.fixture.invalid")!)
        return client
    }

    private func waitUntil(_ milestone: String = "", _ condition: () -> Bool) async throws {
        let deadline = ContinuousClock.now + .seconds(15)
        while !condition(), ContinuousClock.now < deadline {
            try await Task.sleep(for: .milliseconds(10))
        }
        try #require(condition(), Comment(rawValue: milestone))
    }

    @ViewBuilder private func page(_ tab: SidebarTab) -> some View {
        if tab == .factors { FactorsView() } else { StrategiesView() }
    }

    private func offscreenWindow(width: CGFloat = 1180, height: CGFloat = 740,
                                 @ViewBuilder content: () -> some View) -> NSWindow {
        let frame = CGRect(x: -10_000, y: -10_000, width: width, height: height)
        let window = NSWindow(contentRect: frame, styleMask: .borderless, backing: .buffered, defer: false)
        window.isReleasedWhenClosed = false
        window.contentViewController = NSHostingController(rootView: content())
        window.setFrame(frame, display: false)
        window.contentView?.layoutSubtreeIfNeeded()
        #expect(NSScreen.screens.allSatisfy { !$0.frame.intersects(window.frame) })
        #expect(!window.isVisible && !window.isKeyWindow)
        return window
    }

    private func close(_ window: NSWindow) {
        #expect(!window.isVisible && !window.isKeyWindow)
        window.contentViewController = nil
        window.close()
    }

    private func descendants(_ view: NSView) -> [NSView] {
        view.subviews.flatMap { [$0] + descendants($0) }
    }
}

@Observable
private final class SidebarFilterInput {
    var query = "sidebar query"
    var selection: String?
}

private struct SidebarSelectionHarness<Content: View>: View {
    @State private var selection: String?
    @ViewBuilder var content: (Binding<String?>) -> Content

    init(selection: String?, @ViewBuilder content: @escaping (Binding<String?>) -> Content) {
        _selection = State(initialValue: selection)
        self.content = content
    }

    var body: some View { content($selection) }
}

private struct LabelItem: SidebarItem, Equatable {
    let id: String
    let name: String
    var labelKey: LabelKey { LabelKey(kind: .factor, id: id) }
    var sidebarName: String { name }

    func label(_ tags: String..., archived: Bool = false) -> ResearchLabel {
        ResearchLabel(kind: .factor, id: id, tags: tags, archived: archived)
    }
}

private final class LabelFixtureProtocol: URLProtocol {
    override class func canInit(with request: URLRequest) -> Bool { true }
    override class func canonicalRequest(for request: URLRequest) -> URLRequest { request }
    override func stopLoading() {}

    override func startLoading() {
        do {
            let (status, body) = try response()
            let url = try #require(request.url)
            let response = try #require(HTTPURLResponse(url: url, statusCode: status, httpVersion: nil,
                                                        headerFields: ["Content-Type": "application/json"]))
            DispatchQueue.global().asyncAfter(deadline: .now() + .milliseconds(100)) { [weak self] in
                guard let self, let client else { return }
                client.urlProtocol(self, didReceive: response, cacheStoragePolicy: .notAllowed)
                client.urlProtocol(self, didLoad: Data(body.utf8))
                client.urlProtocolDidFinishLoading(self)
            }
        } catch {
            client?.urlProtocol(self, didFailWithError: error)
        }
    }

    private func response() throws -> (Int, String) {
        let url = try #require(request.url?.absoluteString)
        if request.httpMethod == "GET" {
            try #require(url.hasSuffix("/api/v1/labels?include_archived=true"))
            return (200, """
            {"labels":[
              {"kind":"factor","id":"alpha/beta","tags":["Daily"],"archived":true,
               "archived_at":"2026-12-01T00:00:00Z","archived_by":"agent","updated_at":"2026-12-02T00:00:00Z"},
              {"kind":"run","id":"raw","tags":[],"archived":false,"archived_at":null,"archived_by":null,"updated_at":null}
            ]}
            """)
        }
        try #require(request.httpMethod == "PATCH")
        try #require(request.value(forHTTPHeaderField: "Content-Type") == "application/json")
        let data: Data
        if let body = request.httpBody {
            data = body
        } else {
            let stream = try #require(request.httpBodyStream)
            stream.open()
            defer { stream.close() }
            var buffer = [UInt8](repeating: 0, count: 4096)
            let count = stream.read(&buffer, maxLength: buffer.count)
            try #require(count > 0)
            data = Data(buffer.prefix(count))
        }
        let patch = try #require(JSONSerialization.jsonObject(with: data) as? [String: Any])
        if url.hasSuffix("/api/v1/labels/factor/alpha%2Fbeta") {
            try #require(Set(patch.keys) == ["archived"] && patch["archived"] as? Bool == false)
            return (200, #"{"kind":"factor","id":"alpha/beta","tags":["Daily"],"archived":false}"#)
        }
        if url.hasSuffix("/api/v1/labels/factor/queued") {
            if patch["tags"] as? [String] == ["Base", "Second"] {
                try #require(Set(patch.keys) == ["tags"])
                return (200, #"{"kind":"factor","id":"queued","tags":["Base","Second"],"archived":false}"#)
            }
            if patch["archived"] as? Bool == true {
                try #require(Set(patch.keys) == ["archived"])
                return (200, #"{"kind":"factor","id":"queued","tags":["Base","Second"],"archived":true,"updated_at":"archive-confirmed"}"#)
            }
            try #require(patch["tags"] as? [String] == ["Base", "First"])
        } else {
            try #require(url.hasSuffix("/api/v1/labels/factor/factor-0"))
            if patch.keys.contains("tags") {
                if patch["tags"] as? [String] == ["Momentum"] {
                    try #require(Set(patch.keys) == ["tags"])
                    return (200, #"{"kind":"factor","id":"factor-0","tags":["Momentum"],"archived":false,"updated_at":"detail-confirmed"}"#)
                }
                try #require(Set(patch.keys) == ["tags"] && patch["tags"] as? [String] == ["Daily"])
            } else {
                try #require(patch["archived"] as? Bool == true)
            }
        }
        return (409, #"{"error":"Rejected"}"#)
    }
}
