import OSLog
import SwiftUI
import WebKit

enum IndicatorAction: String {
    case toggle, remove, settings
}

struct TradingViewChartWebView: NSViewRepresentable {
    @Environment(\.colorScheme) private var colorScheme
    var isActive: Bool = true
    let bundle: ChartBundle?
    let focusRange: [String]?
    var selectedTradeId: String? = nil
    var priceMode: PriceColorMode = .greenUp
    var brushRange: [String]? = nil
    var brushMode: Bool = false
    var indicators: IndicatorConfig = .defaults
    let onVisibleRangeChanged: (String, String) -> Void
    let onMarkerSelected: (String, String) -> Void
    var onBrush: ([String]?) -> Void = { _ in }
    var onIndicatorAction: (UUID, IndicatorAction) -> Void = { _, _ in }

    private static let messageNames = [
        "onChartReady", "onVisibleRangeChanged", "onMarkerSelected", "onLog", "onBrush", "onIndicatorAction"
    ]

    private static var indicatorLabels: [String: String] {
        var labels = [
            "title": String(localized: "K 线图"),
            "language": Bundle.main.preferredLocalizations.first ?? "zh-Hans",
            "open": String(localized: "开"),
            "high": String(localized: "高"),
            "low": String(localized: "低"),
            "close": String(localized: "收"),
            "show": String(localized: "显示"),
            "hide": String(localized: "隐藏"),
            "remove": String(localized: "删除"),
            "settings": String(localized: "设置"),
            "macdHistogram": String(localized: "柱 = DIF − DEA")
        ]
        for kind in IndicatorKind.allCases { labels[kind.rawValue] = kind.name }
        return labels
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeNSView(context: Context) -> ChartContainer {
        let contentController = WKUserContentController()
        for name in Self.messageNames {
            contentController.add(context.coordinator, name: name)
        }

        let config = WKWebViewConfiguration()
        config.userContentController = contentController
        config.defaultWebpagePreferences.allowsContentJavaScript = true
        config.websiteDataStore = .nonPersistent()

        let webView = WKWebView(frame: .zero, configuration: config)
        webView.setValue(false, forKey: "drawsBackground")
        webView.isInspectable = true
        context.coordinator.webView = webView
        webView.navigationDelegate = context.coordinator

        if let htmlURL = Bundle.module.url(forResource: "chart", withExtension: "html", subdirectory: "Resources/ChartWeb") {
            webView.loadFileURL(htmlURL, allowingReadAccessTo: htmlURL.deletingLastPathComponent())
        }
        return ChartContainer(webView: webView)
    }

    func updateNSView(_ nsView: ChartContainer, context: Context) {
        let coordinator = context.coordinator
        nsView.setActive(isActive)
        coordinator.pendingIsActive = isActive
        coordinator.pendingBundle = bundle
        coordinator.pendingFocusRange = focusRange
        coordinator.pendingSelectedTradeId = selectedTradeId
        coordinator.pendingTheme = colorScheme == .dark ? "dark" : "light"
        coordinator.pendingUpHex = priceMode.upHex
        coordinator.pendingDownHex = priceMode.downHex
        coordinator.pendingBrush = brushRange
        coordinator.pendingBrushMode = brushMode
        coordinator.pendingIndicators = indicators
        coordinator.onVisibleRangeChanged = onVisibleRangeChanged
        coordinator.onMarkerSelected = onMarkerSelected
        coordinator.onBrush = onBrush
        coordinator.onIndicatorAction = onIndicatorAction
        coordinator.flushPending()
    }

    static func dismantleNSView(_ nsView: ChartContainer, coordinator: Coordinator) {
        let webView = nsView.webView
        coordinator.pendingIsActive = false
        coordinator.webView = nil
        webView.navigationDelegate = nil
        for name in messageNames {
            webView.configuration.userContentController.removeScriptMessageHandler(forName: name)
        }
        webView.evaluateJavaScript("window.qbChart?.dispose();", completionHandler: nil)
        webView.stopLoading()
    }

    /// SwiftUI can lay out the retained container while another tab is visible.
    /// The child keeps its last frame until the chart becomes active again.
    final class ChartContainer: NSView {
        let webView: WKWebView
        private var isActive = false

        init(webView: WKWebView) {
            self.webView = webView
            super.init(frame: .zero)
            addSubview(webView)
        }

        @available(*, unavailable)
        required init?(coder: NSCoder) { fatalError() }

        func setActive(_ active: Bool) {
            guard active != isActive else { return }
            isActive = active
            resizeWebView()
        }

        override func setFrameSize(_ newSize: NSSize) {
            super.setFrameSize(newSize)
            resizeWebView()
        }

        private func resizeWebView() {
            if isActive, webView.frame != bounds {
                webView.frame = bounds
            }
        }
    }

    final class Coordinator: NSObject, WKScriptMessageHandler, WKNavigationDelegate {
        private static let logger = Logger(subsystem: "dev.quantbench.app", category: "chart")

        weak var webView: WKWebView?
        private var isReady = false
        var pendingIsActive = false
        var pendingBundle: ChartBundle?
        var pendingFocusRange: [String]?
        var pendingSelectedTradeId: String?
        var pendingTheme = "dark"
        var pendingUpHex = PriceColorMode.greenHex
        var pendingDownHex = PriceColorMode.redHex
        var pendingBrush: [String]?
        var pendingBrushMode = false
        var pendingIndicators = IndicatorConfig.defaults

        private var shownActive = false
        private var shownBrush: [String]?
        private var shownBrushMode = false
        private var renderedBundle: ChartBundle?
        private var renderedIndicators: IndicatorConfig?
        private var lastFocusRange: [String]?
        private var lastSelectedTradeId: String?
        private var lastPaletteKey = ""

        var onVisibleRangeChanged: (String, String) -> Void = { _, _ in }
        var onMarkerSelected: (String, String) -> Void = { _, _ in }
        var onBrush: ([String]?) -> Void = { _ in }
        var onIndicatorAction: (UUID, IndicatorAction) -> Void = { _, _ in }

        func webViewWebContentProcessDidTerminate(_ webView: WKWebView) {
            isReady = false
            webView.reload()
        }

        func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
            guard webView != nil, message.frameInfo.isMainFrame else { return }
            if message.name == "onChartReady" {
                // A new document has none of the state sent to its predecessor.
                isReady = true
                shownActive = false
                lastPaletteKey = ""
                renderedIndicators = nil
                renderedBundle = nil
                shownBrush = nil
                shownBrushMode = false
                lastFocusRange = nil
                lastSelectedTradeId = nil
                flushPending()
                return
            }
            if message.name == "onLog", let line = message.body as? String {
                // WebKit stack frames include the absolute URL of local chart resources.
                let diagnostic = line.replacingOccurrences(
                    of: #"file://\S+?(?=:\d+(?::\d+)?(?:\s|$))|file://\S+"#,
                    with: "<chart resource>", options: .regularExpression
                )
                if diagnostic.hasPrefix("JS error: ") || diagnostic.hasPrefix("indicator ") {
                    Self.logger.error("\(diagnostic, privacy: .public)")
                } else if diagnostic.hasPrefix("rendered ") {
                    Self.logger.log("\(diagnostic, privacy: .public)")
                }
                return
            }
            guard pendingIsActive else { return }
            let payload = message.body as? [String: String] ?? [:]
            switch message.name {
            case "onVisibleRangeChanged":
                if let from = payload["from"], let to = payload["to"] {
                    onVisibleRangeChanged(from, to)
                }
            case "onMarkerSelected":
                if let tradeId = payload["tradeId"], let time = payload["time"] {
                    onMarkerSelected(tradeId, time)
                }
            case "onBrush":
                if let from = payload["from"], let to = payload["to"] {
                    let range = from.isEmpty ? nil : [from, to]
                    shownBrush = range
                    onBrush(range)
                }
            case "onIndicatorAction":
                if let rawID = payload["id"], let id = UUID(uuidString: rawID),
                   let rawAction = payload["action"], let action = IndicatorAction(rawValue: rawAction) {
                    onIndicatorAction(id, action)
                }
            default:
                break
            }
        }

        func flushPending() {
            guard isReady, let webView else { return }
            var calls: [String] = []
            func call(_ method: String, _ arguments: String...) {
                calls.append("chart.\(method)(\(arguments.joined(separator: ", ")));")
            }
            func json<T: Encodable>(_ value: T) -> String? {
                (try? JSONEncoder().encode(value)).map { String(decoding: $0, as: UTF8.self) }
            }
            defer {
                if !calls.isEmpty {
                    // The page coalesces indicator rendering after this batch, so
                    // simultaneous bundle and parameter changes use the latest pair.
                    let commands = calls.joined(separator: "\n")
                    webView.evaluateJavaScript("if (window.qbChart) { const chart = window.qbChart; \(commands) }",
                                               completionHandler: nil)
                }
            }

            if pendingIsActive != shownActive {
                shownActive = pendingIsActive
                call("setVisible", String(pendingIsActive))
            }
            guard pendingIsActive else { return }

            let paletteKey = "\(pendingTheme)|\(pendingUpHex)|\(pendingDownHex)"
            if paletteKey != lastPaletteKey {
                lastPaletteKey = paletteKey
                call("setTheme", "\"\(pendingTheme)\"", "\"\(pendingUpHex)\"", "\"\(pendingDownHex)\"")
            }
            if pendingIndicators != renderedIndicators,
               let settings = pendingIndicators.encoded(), let labels = json(TradingViewChartWebView.indicatorLabels) {
                renderedIndicators = pendingIndicators
                call("setIndicators", settings, labels)
            }
            let bundleChanged = pendingBundle != renderedBundle
            if bundleChanged {
                if let bundle = pendingBundle {
                    let labels = bundle.trades.reduce(into: [String: String]()) { labels, trade in
                        labels[trade.id] = String(localized: "\(QB.tradeDirection(trade))：\(QB.formatTradeReason(trade.reason))")
                    }
                    if let data = json(bundle), let localized = json(labels) {
                        call("setBundle", data, localized)
                        renderedBundle = bundle
                    }
                } else {
                    call("setBundle", "{}")
                    renderedBundle = nil
                }
                lastFocusRange = nil
            }
            if pendingSelectedTradeId != lastSelectedTradeId, let id = json(pendingSelectedTradeId) {
                lastSelectedTradeId = pendingSelectedTradeId
                call("setSelectedTrade", id)
            }
            if pendingBrushMode != shownBrushMode {
                shownBrushMode = pendingBrushMode
                call("setBrushMode", String(pendingBrushMode))
            }
            if bundleChanged || pendingBrush != shownBrush {
                shownBrush = pendingBrush
                if let range = pendingBrush, range.count == 2, let from = json(range[0]), let to = json(range[1]) {
                    call("setBrush", from, to)
                } else {
                    call("setBrush", "null", "null")
                }
            }
            if pendingFocusRange != lastFocusRange {
                lastFocusRange = pendingFocusRange
                if let range = pendingFocusRange, range.count == 2, let from = json(range[0]), let to = json(range[1]) {
                    call("focusRange", from, to)
                }
            }
        }
    }
}
