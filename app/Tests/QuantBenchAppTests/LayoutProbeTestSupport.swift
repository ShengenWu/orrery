import AppKit
import SwiftUI
@testable import QuantBenchApp

@MainActor
func accessibilityNode(_ identifier: String, in root: NSView) -> (any NSAccessibilityProtocol)? {
    var seen = Set<ObjectIdentifier>()
    func visit(_ node: AnyObject) -> (any NSAccessibilityProtocol)? {
        guard seen.insert(ObjectIdentifier(node)).inserted else { return nil }
        if let element = node as? any NSAccessibilityProtocol {
            if element.accessibilityIdentifier() == identifier { return element }
            for child in element.accessibilityChildren() ?? [] {
                if let found = visit(child as AnyObject) { return found }
            }
        }
        if let view = node as? NSView {
            for child in view.subviews { if let found = visit(child) { return found } }
        }
        return nil
    }
    return visit(root)
}

struct LayoutProbeObserver: ViewModifier {
    let report: ([String: LayoutProbe], [String: CGRect]) -> Void
    func body(content: Content) -> some View {
        content.overlayPreferenceValue(LayoutProbeKey.self) { probes in
            GeometryReader { _ in
                Color.clear.onGeometryChange(for: [String: CGRect].self) { geometry in
                    probes.mapValues { geometry[$0.anchor] }
                } action: { frames in report(probes, frames) }
            }.allowsHitTesting(false)
        }
    }
}
