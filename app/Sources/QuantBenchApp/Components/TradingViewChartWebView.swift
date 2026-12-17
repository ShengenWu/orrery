import SwiftUI
import WebKit

struct TradingViewChartWebView: NSViewRepresentable {
    @Environment(\.colorScheme) private var colorScheme
    let bundle: ChartBundle?
    let focusRange: [String]?
    let onVisibleRangeChanged: (String, String) -> Void
    let onMarkerSelected: (String, String) -> Void

    func makeCoordinator() -> Coordinator {
        Coordinator(
            onVisibleRangeChanged: onVisibleRangeChanged,
            onMarkerSelected: onMarkerSelected
        )
    }

    func makeNSView(context: Context) -> WKWebView {
        let contentController = WKUserContentController()
        contentController.add(context.coordinator, name: "onChartReady")
        contentController.add(context.coordinator, name: "onVisibleRangeChanged")
        contentController.add(context.coordinator, name: "onMarkerSelected")
        contentController.add(context.coordinator, name: "onLog")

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

    func updateNSView(_ nsView: WKWebView, context: Context) {
        context.coordinator.pendingBundle = bundle
        context.coordinator.pendingFocusRange = focusRange
        context.coordinator.pendingTheme = colorScheme == .dark ? "dark" : "light"
        if context.coordinator.isReady {
            context.coordinator.flushPending()
        }
    }

    final class Coordinator: NSObject, WKScriptMessageHandler {
        weak var webView: WKWebView?
        var isReady = false
        var pendingBundle: ChartBundle?
        var pendingFocusRange: [String]?
        var pendingTheme: String = "dark"
        private var lastRenderedKey: String = ""
        private var lastFocusKey: String = ""
        private var lastTheme: String = ""

        let onVisibleRangeChanged: (String, String) -> Void
        let onMarkerSelected: (String, String) -> Void

        init(
            onVisibleRangeChanged: @escaping (String, String) -> Void,
            onMarkerSelected: @escaping (String, String) -> Void
        ) {
            self.onVisibleRangeChanged = onVisibleRangeChanged
            self.onMarkerSelected = onMarkerSelected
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
            case "onLog":
                print("[chart] \(message.body)")
            default:
                break
            }
        }

        func flushPending() {
            guard let webView else { return }
            if pendingTheme != lastTheme {
                lastTheme = pendingTheme
                webView.evaluateJavaScript("window.qbChart && window.qbChart.setTheme('\(pendingTheme)');", completionHandler: nil)
            }
            if let bundle = pendingBundle {
                let key = "\(bundle.datasetId)|\(bundle.symbol)|\(bundle.runId ?? "")|\(bundle.trades.count)|\(bundle.annotations.count)|\(bundle.subSeries.first?.id ?? "")"
                if key != lastRenderedKey {
                    lastRenderedKey = key
                    if let data = try? JSONEncoder().encode(bundle),
                       let jsonStr = String(data: data, encoding: .utf8) {
                        webView.evaluateJavaScript("window.qbChart && window.qbChart.setBundle(\(jsonStr));", completionHandler: nil)
                    }
                }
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
