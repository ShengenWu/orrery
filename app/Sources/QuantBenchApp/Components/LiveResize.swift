import AppKit
import SwiftUI

extension EnvironmentValues {
    @Entry var isLiveResizing = false
}

/// Follows this window's AppKit resize notifications.
struct LiveResize: ViewModifier {
    @State private var windowResizing = false

    func body(content: Content) -> some View {
        content
            .environment(\.isLiveResizing, windowResizing)
            .background {
                WindowResizeObserver { windowResizing = $0 }
                    .frame(width: 0, height: 0)
                    .allowsHitTesting(false)
            }
    }
}

private struct WindowResizeObserver: NSViewRepresentable {
    let onResizeChange: (Bool) -> Void

    func makeNSView(context: Context) -> ObserverView {
        ObserverView()
    }

    func updateNSView(_ nsView: ObserverView, context: Context) {
        nsView.onResizeChange = onResizeChange
    }

    final class ObserverView: NSView {
        var onResizeChange: ((Bool) -> Void)?

        override func viewDidMoveToWindow() {
            super.viewDidMoveToWindow()
            let center = NotificationCenter.default
            center.removeObserver(self)
            if let window {
                center.addObserver(self, selector: #selector(startResize),
                                   name: NSWindow.willStartLiveResizeNotification, object: window)
                center.addObserver(self, selector: #selector(endResize),
                                   name: NSWindow.didEndLiveResizeNotification, object: window)
            }
            // Defer the initial state until SwiftUI finishes mounting the AppKit view.
            Task { @MainActor [weak self] in
                guard let self else { return }
                onResizeChange?(window?.inLiveResize == true)
            }
        }

        @objc private func startResize() { onResizeChange?(true) }
        @objc private func endResize() { onResizeChange?(false) }
    }
}
