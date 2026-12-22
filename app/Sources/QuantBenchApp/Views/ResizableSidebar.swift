import SwiftUI

enum ResizableSidebarPage: String, CaseIterable {
    case factors, strategies, data

    static let widthRange = 220.0...420.0
    static let dividerWidth: CGFloat = 8

    var widthKey: String { "sidebarWidth.\(rawValue)" }
    var defaultWidth: Double { self == .strategies ? 300 : 280 }

    func clampedWidth(_ width: Double) -> Double {
        if width.isNaN { return defaultWidth }
        return min(max(width, Self.widthRange.lowerBound), Self.widthRange.upperBound)
    }
}

struct ResizableSidebar<Sidebar: View, Detail: View>: View {
    private let page: ResizableSidebarPage
    private let sidebar: Sidebar
    private let detail: Detail
    @AppStorage private var savedWidth: Double
    @GestureState private var dragTranslation: CGFloat?
    @State private var dividerHovered = false

    init(_ page: ResizableSidebarPage, @ViewBuilder sidebar: () -> Sidebar, @ViewBuilder detail: () -> Detail) {
        self.page = page
        self.sidebar = sidebar()
        self.detail = detail()
        _savedWidth = AppStorage(wrappedValue: page.defaultWidth, page.widthKey)
    }

    private var width: CGFloat {
        CGFloat(page.clampedWidth(page.clampedWidth(savedWidth) + Double(dragTranslation ?? 0)))
    }

    var body: some View {
        HStack(spacing: 0) {
            sidebar.frame(width: width)
                .clipped()
                .layoutPriority(1)
            Rectangle()
                .fill(dividerHovered || dragTranslation != nil ? Color.accentColor : Color(nsColor: .separatorColor))
                .frame(width: 1)
                .frame(width: ResizableSidebarPage.dividerWidth)
                .contentShape(Rectangle())
                .pointerStyle(.columnResize)
                .onHover { dividerHovered = $0 }
                .gesture(
                    DragGesture(minimumDistance: 0, coordinateSpace: .global)
                        .updating($dragTranslation) { value, translation, _ in
                            translation = value.translation.width
                        }
                        .onEnded { value in
                            savedWidth = page.clampedWidth(page.clampedWidth(savedWidth) + Double(value.translation.width))
                        }
                )
                .accessibilityLabel("侧边栏宽度")
                .accessibilityValue("\(Int(width))")
                .accessibilityAdjustableAction { direction in
                    switch direction {
                    case .increment: savedWidth = page.clampedWidth(Double(width) + 10)
                    case .decrement: savedWidth = page.clampedWidth(Double(width) - 10)
                    @unknown default: break
                    }
                }
            ProposalFillLayout {
                detail
                    .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.detailContent] = $1 }
            }
            .clipShape(HorizontalClip())
            .transformAnchorPreference(key: PageBoundsKey.self, value: .bounds) { $0[.detailViewport] = $1 }
        }
        .preference(key: SidebarResizingKey.self, value: dragTranslation != nil)
    }
}
