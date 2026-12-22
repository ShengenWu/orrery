import SwiftUI

/// Keeps a viewport's requested size independent of its content's ideal size.
struct ProposalFillLayout: Layout {
    var minWidth: CGFloat = 0
    var minHeight: CGFloat = 0

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        size(for: proposal)
    }

    func size(for proposal: ProposedViewSize) -> CGSize {
        CGSize(width: Self.dimension(proposal.width, minimum: minWidth),
               height: Self.dimension(proposal.height, minimum: minHeight))
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {
        let proposal = ProposedViewSize(bounds.size)
        for subview in subviews {
            subview.place(at: bounds.origin, anchor: .topLeading, proposal: proposal)
        }
    }

    private static func dimension(_ proposed: CGFloat?, minimum: CGFloat) -> CGFloat {
        let minimum = minimum.isFinite ? max(0, minimum) : 0
        guard let proposed, proposed.isFinite else { return minimum }
        return max(proposed, minimum)
    }
}
