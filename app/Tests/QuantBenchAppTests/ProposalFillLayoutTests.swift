import AppKit
import SwiftUI
import Testing
@testable import QuantBenchApp

@MainActor
struct ProposalFillLayoutTests {
    @Test func fillsProposalWithoutMeasuringOversizedChild() {
        let proposal = CGSize(width: 800, height: 600)
        let counts = Measurements()
        let host = NSHostingController(rootView: MeasurementPass(counts: counts) {
            ProposalFillLayout {
                OversizedChild(counts: counts) { Color.clear }
            }
        })

        #expect(host.sizeThatFits(in: proposal) == proposal)
        #expect(counts.parent > 0)
        #expect(counts.child == 0)
    }

    @Test func measurementProbeCountsWhenParentQueriesChild() {
        let counts = Measurements()
        let host = NSHostingController(rootView: MeasurementPass(counts: counts) {
            OversizedChild(counts: counts) { Color.clear }
        })

        #expect(host.sizeThatFits(in: CGSize(width: 800, height: 600)).width == 5000)
        #expect(counts.parent > 0)
        #expect(counts.child > 0)
    }

    @Test func zeroAndUnspecifiedProposalsUseMinimums() {
        let layout = ProposalFillLayout(minWidth: 1180, minHeight: 740)
        let minimum = CGSize(width: 1180, height: 740)
        for proposal in [ProposedViewSize.zero, .unspecified, .init(width: -1, height: 100)] {
            #expect(layout.size(for: proposal) == minimum)
        }
    }

    @Test func nonFiniteProposalsFallBackPerAxis() {
        let layout = ProposalFillLayout(minWidth: 1180, minHeight: 740)
        #expect(layout.size(for: .init(width: .infinity, height: .nan)) == CGSize(width: 1180, height: 740))
        #expect(layout.size(for: .init(width: 1200, height: -.infinity)) == CGSize(width: 1200, height: 740))
    }
}

private final class Measurements {
    var parent = 0
    var child = 0
    var isMeasuring = false
}

/// Limits the counter to a request made inside the parent's sizing pass.
private struct MeasurementPass: Layout {
    let counts: Measurements

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        counts.parent += 1
        counts.isMeasuring = true
        defer { counts.isMeasuring = false }
        return subviews[0].sizeThatFits(proposal)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {}
}

private struct OversizedChild: Layout {
    let counts: Measurements

    func sizeThatFits(proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) -> CGSize {
        if counts.isMeasuring { counts.child += 1 }
        return CGSize(width: 5000, height: proposal.height ?? 30)
    }

    func placeSubviews(in bounds: CGRect, proposal: ProposedViewSize, subviews: Subviews, cache: inout ()) {}
}
