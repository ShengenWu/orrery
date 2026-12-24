import AppKit

@MainActor
func dumpAccessibilityDiagnostic(_ label: String, _ root: NSView) {
    var seen = Set<ObjectIdentifier>()
    func walk(_ node: Any, _ depth: Int) {
        guard depth < 30, let element = node as? NSObject,
              seen.insert(ObjectIdentifier(element)).inserted else { return }
        let role = element.accessibilityAttributeValue(.role) ?? "nil"
        let identifier = element.accessibilityAttributeValue(.identifier) ?? "nil"
        print("AXDIAG \(label) depth=\(depth) class=\(type(of: node)) role=\(role) id=\(identifier)")
        for child in element.accessibilityAttributeValue(.children) as? [Any] ?? [] { walk(child, depth + 1) }
    }
    func views(_ view: NSView, _ depth: Int) {
        print("VIEWDIAG \(label) depth=\(depth) class=\(type(of: view)) role=\(String(describing: view.accessibilityRole())) id=\(view.accessibilityIdentifier() ?? "nil")")
        for child in view.subviews { views(child, depth + 1) }
    }
    views(root, 0)
    walk(root, 0)
}
