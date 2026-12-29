import SwiftUI

/// Two stacked panes separated by draggable space. `VSplitView` always draws its divider line.
struct StackedPanes<Top: View, Bottom: View>: View {
    static var gap: CGFloat { 10 }
    static var minimumTop: CGFloat { 360 }
    static var minimumBottom: CGFloat { 140 }

    @AppStorage("chartTradesHeight") private var savedHeight = 220.0
    @GestureState private var translation: CGFloat = 0
    @ViewBuilder let top: Top
    @ViewBuilder let bottom: Bottom

    static func bottomHeight(_ height: CGFloat, available: CGFloat) -> CGFloat {
        max(minimumBottom, min(height, available - gap - minimumTop))
    }

    var body: some View {
        GeometryReader { geometry in
            let saved = Self.bottomHeight(savedHeight, available: geometry.size.height)
            let height = Self.bottomHeight(saved - translation, available: geometry.size.height)
            VStack(spacing: 0) {
                top.frame(height: max(0, geometry.size.height - Self.gap - height))
                Color.clear
                    .frame(height: Self.gap)
                    .contentShape(Rectangle())
                    .pointerStyle(.rowResize)
                    .gesture(
                        DragGesture(minimumDistance: 0, coordinateSpace: .global)
                            .updating($translation) { value, translation, _ in translation = value.translation.height }
                            .onEnded { value in
                                savedHeight = Self.bottomHeight(saved - value.translation.height,
                                                                available: geometry.size.height)
                            }
                    )
                    .accessibilityHidden(true)
                bottom.frame(height: height)
            }
        }
    }
}
