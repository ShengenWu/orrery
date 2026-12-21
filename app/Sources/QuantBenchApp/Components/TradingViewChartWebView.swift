import SwiftUI
import WebKit

struct TradingViewChartWebView: NSViewRepresentable {
    @Environment(\.colorScheme) private var colorScheme
    var isActive: Bool = true
    let bundle: ChartBundle?
    let focusRange: [String]?
    var selectedTradeId: String? = nil
    var priceMode: PriceColorMode = .greenUp
    var brushRange: [String]? = nil
    var brushMode: Bool = false
    let onVisibleRangeChanged: (String, String) -> Void
    let onMarkerSelected: (String, String) -> Void
    var onBrush: ([String]?) -> Void = { _ in }

    func makeCoordinator() -> Coordinator {
        Coordinator(
            onVisibleRangeChanged: onVisibleRangeChanged,
            onMarkerSelected: onMarkerSelected,
            onBrush: onBrush
        )
    }

    func makeNSView(context: Context) -> WKWebView {
        let contentController = WKUserContentController()
        contentController.add(context.coordinator, name: "onChartReady")
        contentController.add(context.coordinator, name: "onVisibleRangeChanged")
        contentController.add(context.coordinator, name: "onMarkerSelected")
        contentController.add(context.coordinator, name: "onLog")
        contentController.add(context.coordinator, name: "onBrush")
        if let script = Self.legendLocalizationScript {
            contentController.addUserScript(WKUserScript(source: script, injectionTime: .atDocumentEnd,
                                                         forMainFrameOnly: true))
        }

        let config = WKWebViewConfiguration()
        config.userContentController = contentController
        config.defaultWebpagePreferences.allowsContentJavaScript = true

        let webView = WKWebView(frame: .zero, configuration: config)
        webView.setValue(false, forKey: "drawsBackground")
        webView.isInspectable = true
        context.coordinator.webView = webView

        if let htmlURL = Bundle.module.url(forResource: "chart", withExtension: "html", subdirectory: "Resources/ChartWeb") {
            webView.loadFileURL(htmlURL, allowingReadAccessTo: htmlURL.deletingLastPathComponent())
        }
        return webView
    }

    private static var legendLocalizationScript: String? {
        let labels = [
            String(localized: "Orrery K 线图"),
            String(localized: "开"), String(localized: "高"),
            String(localized: "低"), String(localized: "收"),
        ]
        guard let data = try? JSONEncoder().encode(labels) else { return nil }
        let json = String(decoding: data, as: UTF8.self)
        // ChartWeb owns the crosshair and rewrites this legend on every update.
        // Replace just its OHLC suffix, leaving symbols, dates and prices intact.
        return #"""
        (() => {
            const [title, open, high, low, close] = \#(json);
            document.title = title;
            const legend = document.getElementById('legend');
            if (!legend) return;
            const localize = () => {
                const text = legend.textContent;
                const translation = text.replace(
                    /   \u5f00 (\S+)   \u9ad8 (\S+)   \u4f4e (\S+)   \u6536 (\S+)$/,
                    (_, o, h, l, c) => `   ${open} ${o}   ${high} ${h}   ${low} ${l}   ${close} ${c}`
                );
                if (translation !== text) legend.textContent = translation;
            };
            new MutationObserver(localize).observe(legend, { childList: true, characterData: true, subtree: true });
            localize();
        })();
        """#
    }

    func updateNSView(_ nsView: WKWebView, context: Context) {
        context.coordinator.pendingBundle = bundle
        context.coordinator.pendingFocusRange = focusRange
        context.coordinator.pendingSelectedTradeId = selectedTradeId
        context.coordinator.pendingTheme = colorScheme == .dark ? "dark" : "light"
        context.coordinator.pendingUpHex = priceMode.upHex
        context.coordinator.pendingDownHex = priceMode.downHex
        context.coordinator.pendingBrush = brushRange
        context.coordinator.pendingBrushMode = brushMode
        if context.coordinator.isReady, isActive {
            context.coordinator.flushPending()
        }
    }

    final class Coordinator: NSObject, WKScriptMessageHandler {
        weak var webView: WKWebView?
        var isReady = false
        var pendingBundle: ChartBundle?
        var pendingFocusRange: [String]?
        var pendingSelectedTradeId: String?
        var pendingTheme: String = "dark"
        var pendingUpHex: String = PriceColorMode.greenHex
        var pendingDownHex: String = PriceColorMode.redHex
        var pendingBrush: [String]?
        var pendingBrushMode = false
        /// What the page shows now; the page itself reports drags, so only push changes made in Swift.
        var shownBrush: [String]?
        private var shownBrushMode = false
        private var renderedBundle: ChartBundle?
        private var lastFocusKey: String = ""
        private var lastSelectedTradeId: String? = nil
        private var lastPaletteKey: String = ""

        let onVisibleRangeChanged: (String, String) -> Void
        let onMarkerSelected: (String, String) -> Void
        let onBrush: ([String]?) -> Void

        init(
            onVisibleRangeChanged: @escaping (String, String) -> Void,
            onMarkerSelected: @escaping (String, String) -> Void,
            onBrush: @escaping ([String]?) -> Void
        ) {
            self.onVisibleRangeChanged = onVisibleRangeChanged
            self.onMarkerSelected = onMarkerSelected
            self.onBrush = onBrush
        }

        func userContentController(_ userContentController: WKUserContentController, didReceive message: WKScriptMessage) {
            switch message.name {
            case "onChartReady":
                isReady = true
                flushPending()
            case "onVisibleRangeChanged":
                if let dict = message.body as? [String: String],
                   let from = dict["from"], let to = dict["to"] {
                    onVisibleRangeChanged(from, to)
                }
            case "onMarkerSelected":
                if let dict = message.body as? [String: String],
                   let tradeId = dict["tradeId"], let time = dict["time"] {
                    onMarkerSelected(tradeId, time)
                }
            case "onBrush":
                if let dict = message.body as? [String: String], let from = dict["from"], let to = dict["to"] {
                    let r: [String]? = from.isEmpty ? nil : [from, to]
                    shownBrush = r
                    onBrush(r)
                }
            case "onLog":
                print("[chart] \(message.body)")
            default:
                break
            }
        }

        func flushPending() {
            guard let webView else { return }
            let paletteKey = "\(pendingTheme)|\(pendingUpHex)|\(pendingDownHex)"
            if paletteKey != lastPaletteKey {
                lastPaletteKey = paletteKey
                webView.evaluateJavaScript(
                    "window.qbChart && window.qbChart.setTheme('\(pendingTheme)', '\(pendingUpHex)', '\(pendingDownHex)');",
                    completionHandler: nil
                )
            }
            if pendingBundle != renderedBundle {
                if let bundle = pendingBundle {
                    let labels = bundle.trades.reduce(into: [String: String]()) { labels, trade in
                        labels[trade.id] = "\(QB.tradeDirection(trade)) · \(QB.formatTradeReason(trade.reason))"
                    }
                    let encoder = JSONEncoder()
                    if let data = try? encoder.encode(bundle), let labelData = try? encoder.encode(labels) {
                        let json = String(decoding: data, as: UTF8.self)
                        let labelJSON = String(decoding: labelData, as: UTF8.self)
                        webView.evaluateJavaScript("window.qbChart && window.qbChart.setBundle(\(json), \(labelJSON));", completionHandler: nil)
                        renderedBundle = bundle
                    }
                } else {
                    webView.evaluateJavaScript("window.qbChart && window.qbChart.setBundle({});", completionHandler: nil)
                    renderedBundle = nil
                }
                lastFocusKey = ""
            }
            if pendingSelectedTradeId != lastSelectedTradeId {
                lastSelectedTradeId = pendingSelectedTradeId
                let arg = pendingSelectedTradeId.map { "'\($0)'" } ?? "null"
                webView.evaluateJavaScript("window.qbChart && window.qbChart.setSelectedTrade(\(arg));", completionHandler: nil)
            }
            if pendingBrushMode != shownBrushMode {
                shownBrushMode = pendingBrushMode
                webView.evaluateJavaScript("window.qbChart && window.qbChart.setBrushMode(\(pendingBrushMode));", completionHandler: nil)
            }
            if pendingBrush != shownBrush {
                shownBrush = pendingBrush
                let js = pendingBrush.map { "window.qbChart && window.qbChart.setBrush('\($0[0])', '\($0[1])');" }
                    ?? "window.qbChart && window.qbChart.setBrush(null, null);"
                webView.evaluateJavaScript(js, completionHandler: nil)
            }
            if let range = pendingFocusRange, range.count == 2 {
                let fkey = "\(range[0])|\(range[1])"
                if fkey != lastFocusKey {
                    lastFocusKey = fkey
                    let js = "window.qbChart && window.qbChart.focusRange('\(range[0])', '\(range[1])');"
                    webView.evaluateJavaScript(js, completionHandler: nil)
                }
            }
        }
    }
}
