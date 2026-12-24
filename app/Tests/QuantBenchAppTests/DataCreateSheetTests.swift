import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
struct DataCreateSheetTests {
    @Test(arguments: [false, true]) func tabsHaveEqualSizeAndKeepLocalizedControlsInsideSheet(_ forceProbe: Bool) async throws {
        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let catalog = try CompiledCatalog(in: directory.url)
        for (language, source, universe, cancel, register, create, frequency) in [
            ("zh-Hans", "数据源", "标的池", "取消", "检查并注册", "创建标的池", "日线 (1d)"),
            ("zh-Hant", "資料來源", "標的池", "取消", "檢查並註冊", "建立標的池", "日線 (1d)"),
            ("en", "Data source", "Universe", "Cancel", "Check & Register", "Create Universe", "Daily (1d)")
        ] {
            let bundle = try catalog.bundle(for: language)
            let state = fixture(in: directory.url)
            state.dataCreateTab = .source
            var layout: Layout?
            var probes: [String: LayoutProbe] = [:]
            var frames: [String: CGRect] = [:]
            let controller = NSHostingController(rootView: SheetProbe(state: state, bundle: bundle, onLayout: { layout = $0 })
                .modifier(LayoutProbeObserver { probes = $0; frames = $1 }))
            let window = NSWindow(contentRect: CGRect(x: -10_000, y: -10_000, width: 560, height: 500),
                                  styleMask: [.titled], backing: .buffered, defer: true)
            window.isReleasedWhenClosed = false
            window.contentViewController = controller
            defer {
                #expect(!window.isVisible && !window.isKeyWindow)
                window.close()
            }
            #expect(!window.isVisible && !window.isKeyWindow)

            var heights: [CGFloat] = []
            for tab: DataCreateTab in [.source, .universe] {
                state.dataCreateTab = tab
                let deadline = ContinuousClock.now + .seconds(5)
                repeat {
                    controller.view.superview?.layoutSubtreeIfNeeded()
                    controller.view.layoutSubtreeIfNeeded()
                    if layout?.tab == tab, layout?.frames[.actions(tab)] != nil { break }
                    try await Task.sleep(for: .milliseconds(20))
                } while ContinuousClock.now < deadline

                let measured = try #require(layout)
                try #require(measured.tab == tab)
                let size = controller.sizeThatFits(in: CGSize(width: 560, height: 700))
                heights.append(size.height)
                #expect(size.width == 560 && measured.width == 560)
                let sourceFrame = try #require(measured.frames[.tab(.source)])
                let universeFrame = try #require(measured.frames[.tab(.universe)])
                let actions = try #require(measured.frames[.actions(tab)])
                // Compare live control bounds with independently rendered translations.
                #expect(abs(sourceFrame.width - tabWidth(source, icon: "internaldrive")) <= 2)
                #expect(abs(universeFrame.width - tabWidth(universe, icon: "list.bullet.rectangle")) <= 2)
                let save = tab == .source ? register : create
                #expect(abs(actions.width - footerWidth(cancel: cancel, save: save)) <= 2)
                if tab == .source {
                    let pickerTitles = popUpTitles(in: controller.view)
                    let probe = try #require(probes["source-frequency"])
                    let frame = try #require(frames["source-frequency"])
                    #expect(frame.width > 0 && frame.height > 0)
                    #expect(probe.selected == "1d")
                    #expect(probe.titles.count == 4)
                    #expect(probe.titles.first == frequency, "Rendered picker titles: \(probe.titles)")
                    if !forceProbe && !pickerTitles.isEmpty {
                        print("CONTROL PATH source-frequency AppKit")
                        #expect(pickerTitles.contains(frequency), "Rendered picker titles: \(pickerTitles)")
                    } else if !forceProbe, let element = accessibilityNode("source-frequency", in: controller.view) {
                        print("CONTROL PATH source-frequency AX")
                        #expect(String(describing: element.accessibilityValue()).contains(frequency))
                    } else {
                        print("CONTROL PATH source-frequency anchor")
                        #expect(forceProbe || ProcessInfo.processInfo.operatingSystemVersion.majorVersion >= 27)
                    }
                }
                let overflow = max(0, max(sourceFrame.maxX, universeFrame.maxX, actions.maxX) - measured.width)
                print("Data create [\(language), \(tab)]: \(size.width) × \(size.height) pt, tabs \(source)/\(universe) x \(sourceFrame.minX)…\(universeFrame.maxX), actions \(cancel)/\(save) x \(actions.minX)…\(actions.maxX), right overflow \(overflow) pt, visible \(window.isVisible)")
                #expect([sourceFrame, universeFrame, actions].allSatisfy { $0.width > 0 && $0.minX >= 0 })
                #expect(overflow <= 0.5)
            }
            state.dataCreateTab = nil
            // The parent falls back to source while the sheet animates out.
            for _ in 0..<10 {
                controller.view.layoutSubtreeIfNeeded()
                try await Task.sleep(for: .milliseconds(10))
            }
            #expect(layout?.tab == .source)
            #expect(layout?.frames[.actions(.universe)] != nil)
            #expect(layout?.frames[.actions(.source)] == nil)
            let heightDelta = abs(heights[0] - heights[1])
            #expect(heightDelta <= 0.5, "\(language) source height \(heights[0]) pt, universe height \(heights[1]) pt")
        }
    }

    @Test func creationEntryPointsSelectSourceAndWorkspaceHandoffClearsIt() async throws {
        let sources = Catalog.appDirectory.appendingPathComponent("Sources/QuantBenchApp/Views")
        let toolbar = try String(contentsOf: sources.appendingPathComponent("ContentView.swift"), encoding: .utf8)
        let emptyState = try String(contentsOf: sources.appendingPathComponent("DataView.swift"), encoding: .utf8)
        #expect(toolbar.contains(#"Button { appState.dataCreateTab = .source } label: { Label("新建", systemImage: "plus") }"#))
        #expect(emptyState.contains(#"Button("注册数据源") { appState.dataCreateTab = .source }"#))

        let directory = try TemporaryTestDirectory()
        defer { directory.remove() }
        let state = fixture(in: directory.url)
        #expect(state.dataCreateTab == nil)
        state.dataCreateTab = .source
        #expect(state.dataCreateTab == .source)
        state.dataCreateTab = .universe

        let target = directory.url.appendingPathComponent("next", isDirectory: true)
        try FileManager.default.createDirectory(at: target, withIntermediateDirectories: false)
        try Data("[workspace]\nname = \"fixture\"\n".utf8).write(to: target.appendingPathComponent("quant-bench.toml"))
        // The fixture's log URL is a directory, so the handoff reaches the reset without launching an engine.
        await state.performWorkspaceSwitch(to: target)
        #expect(state.workspaceGeneration == 1)
        #expect(state.engineStartError?.hasPrefix(String(localized: "无法写入引擎日志：\("")")) == true)
        #expect(state.dataCreateTab == nil)
    }

    @Test func appSourcesContainNoRetiredSheetOrInspectorState() throws {
        let root = Catalog.appDirectory.appendingPathComponent("Sources")
        let files = try #require(FileManager.default.enumerator(at: root, includingPropertiesForKeys: [.isRegularFileKey]))
            .compactMap { $0 as? URL }
        let retired = ["showRegisterSource", "showRegisterUniverse", "showInspector", "InspectorPanel"]
        for file in files where try file.resourceValues(forKeys: [.isRegularFileKey]).isRegularFile == true {
            let contents = try Data(contentsOf: file)
            for symbol in retired {
                #expect(contents.range(of: Data(symbol.utf8)) == nil, "Retired \(symbol) found in \(file.lastPathComponent)")
            }
        }
    }

    private struct Layout: Equatable {
        let tab: DataCreateTab
        let width: CGFloat
        let frames: [DataCreateBoundsKey.Part: CGRect]
    }

    private struct SheetProbe: View {
        @ObservedObject var state: AppState
        let bundle: Bundle
        let onLayout: (Layout) -> Void

        var body: some View {
            let tab = state.dataCreateTab ?? .source
            DataCreateSheet(tab: $state.dataCreateTab,
                            localizationBundle: bundle, sourceAdvancedExpanded: true,
                            onClose: { state.dataCreateTab = nil })
                .environmentObject(state)
                .environment(\.locale, Locale(identifier: bundle.bundleURL.deletingPathExtension().lastPathComponent))
                .overlayPreferenceValue(DataCreateBoundsKey.self) { anchors in
                    GeometryReader { _ in
                        Color.clear.onGeometryChange(for: Layout.self) { geometry in
                            Layout(tab: tab, width: geometry.size.width, frames: anchors.mapValues { geometry[$0] })
                        } action: { onLayout($0) }
                    }
                }
        }
    }

    private func tabWidth(_ title: String, icon: String) -> CGFloat {
        NSHostingController(rootView: Label { Text(verbatim: title) } icon: { Image(systemName: icon) }
            .font(.system(size: 13)).fixedSize().padding(.horizontal, 12))
            .sizeThatFits(in: CGSize(width: 560, height: 500)).width
    }

    private func footerWidth(cancel: String, save: String) -> CGFloat {
        NSHostingController(rootView: HStack {
            Button {} label: { Text(verbatim: cancel) }.keyboardShortcut(.cancelAction)
            Button {} label: { Text(verbatim: save) }.keyboardShortcut(.defaultAction).disabled(true)
        }.fixedSize(horizontal: true, vertical: false))
            .sizeThatFits(in: CGSize(width: 560, height: 500)).width
    }

    private func popUpTitles(in view: NSView) -> [String] {
        view.subviews.flatMap { ($0 as? NSPopUpButton).map { [$0.title] } ?? popUpTitles(in: $0) }
    }

    private func fixture(in directory: URL) -> AppState {
        AppState(preferences: InMemoryTestPreferences(),
                 recentStore: RecentWorkspacesStore(fileURL: directory.appendingPathComponent("recent.json")),
                 engineManager: EngineProcessManager(binaryURL: directory.appendingPathComponent("unused-qb"),
                                                     logURL: directory, symlinkURL: directory.appendingPathComponent("bin/qb")),
                 defaultWorkspaceURL: directory, environment: [:], detectMCPStatuses: { [] })
    }
}
