import SwiftUI
import Testing
@testable import QuantBenchApp

@Suite
struct AgentRingGeometryTests {
    private let hitCenter = CGPoint(x: AgentRingButton.hitTargetCenterFromWindowLeft,
                                    y: AgentRingButton.hitTargetCenterFromWindowBottom)
    private let ringCenter = CGPoint(x: AgentRingButton.centerFromWindowLeft,
                                     y: AgentRingButton.centerFromWindowBottom)
    private let hitRadius = AgentRingButton.hitTargetSize / 2
    private let ringRadius = AgentRingButton.visibleDiameter / 2
    private let tolerance: CGFloat = 1e-9
    // SwiftUI flattens this Path for contains(_:), so probe a subpoint inside its curved boundary.
    private let flatnessAllowance: CGFloat = 0.4

    private var localFrame: CGRect {
        CGRect(origin: .zero, size: CGSize(width: hitRadius * 2, height: hitRadius * 2))
    }

    @Test func unionCoversRingCenterAndEntireVisibleCircumference() {
        let path = AgentRingHitShape().path(in: localFrame)
        let outline = path.cgPath
        #expect(outline.contains(local(ringCenter), using: .winding))
        #expect(path.contains(local(ringCenter), eoFill: false))
        for degree in 0..<360 {
            let angle = CGFloat(degree) * .pi / 180
            let edge = ringPoint(angle: angle, radius: ringRadius)
            #expect(containsAnalytically(edge), "Ring boundary at \(degree)°")
            let inside = ringPoint(angle: angle, radius: ringRadius - tolerance)
            #expect(outline.contains(local(edge), using: .winding) || outline.contains(local(inside), using: .winding),
                    "Core Graphics winding fill at \(degree)°")
            let flattenedInside = ringPoint(angle: angle, radius: ringRadius - flatnessAllowance)
            #expect(path.contains(local(flattenedInside), eoFill: false), "SwiftUI hit at \(degree)°")
        }
    }

    @Test func unionKeepsWindowEdgesClearAndDoesNotExtendPastHitCircle() {
        let path = AgentRingHitShape().path(in: localFrame)
        let outline = path.cgPath
        let leading = AgentRingButton.hitTargetLeading
        let bottom = AgentRingButton.hitTargetBottom
        #expect(hitCenter.x - hitRadius == leading)
        #expect(hitCenter.y - hitRadius == bottom)
        #expect(leading == hitRadius)
        #expect(bottom == hitRadius)
        #expect(ringCenter.x - ringRadius > leading)
        #expect(ringCenter.y - ringRadius > bottom)
        #expect(path.boundingRect.minX == 0)
        #expect(path.boundingRect.maxY == localFrame.height)

        let step = hitRadius / 8
        for x in stride(from: -step, through: hitCenter.x + hitRadius + step, by: step) {
            for y in stride(from: -step, through: hitCenter.y + hitRadius + step, by: step) {
                let point = CGPoint(x: x, y: y)
                let actual = outline.contains(local(point), using: .winding)
                let swiftUIHit = path.contains(local(point), eoFill: false)
                let analytic = containsAnalytically(point)
                if actual || analytic || swiftUIHit {
                    #expect(x >= leading - tolerance)
                    #expect(y >= bottom - tolerance)
                }
                // Path.contains may include or exclude a point lying exactly on the fill boundary.
                let hitDistance = distance(point, hitCenter)
                let ringDistance = distance(point, ringCenter)
                if abs(hitDistance - hitRadius) > tolerance, abs(ringDistance - ringRadius) > tolerance {
                    #expect(actual == analytic, "Union at \(point)")
                }
                if abs(hitDistance - hitRadius) > flatnessAllowance, abs(ringDistance - ringRadius) > flatnessAllowance {
                    #expect(swiftUIHit == analytic, "SwiftUI hit at \(point)")
                }
            }
        }

        let beyondRight = CGPoint(x: AgentRingButton.hitTargetTrailing + 0.1, y: hitCenter.y)
        let beyondTop = CGPoint(x: hitCenter.x, y: hitCenter.y + hitRadius + 0.1)
        for point in [beyondRight, beyondTop] {
            #expect(!containsAnalytically(point))
            #expect(!outline.contains(local(point), using: .winding))
            #expect(!path.contains(local(point), eoFill: false))
        }
    }

    @Test func closestPointToCornerLiesOnTheVisibleRingAt45Degrees() {
        let diagonal = ringRadius / sqrt(2.0)
        let closest = CGPoint(x: ringCenter.x - diagonal, y: ringCenter.y - diagonal)
        let closestDistance = distance(closest, .zero)
        #expect(abs(closest.x - closest.y) <= tolerance)
        #expect(abs(closestDistance - (distance(ringCenter, .zero) - ringRadius)) <= tolerance)
        #expect(closestDistance < distance(hitCenter, .zero) - hitRadius)
        #expect(distance(closest, hitCenter) > hitRadius)
        #expect(containsAnalytically(closest))

        let path = AgentRingHitShape().path(in: localFrame)
        let outline = path.cgPath
        let inside = CGPoint(x: closest.x + tolerance, y: closest.y + tolerance)
        let flattenedInside = CGPoint(x: closest.x + flatnessAllowance, y: closest.y + flatnessAllowance)
        let outside = CGPoint(x: closest.x - 0.1, y: closest.y - 0.1)
        #expect(outline.contains(local(closest), using: .winding) || outline.contains(local(inside), using: .winding))
        #expect(!outline.contains(local(outside), using: .winding))
        #expect(path.contains(local(flattenedInside), eoFill: false))
        #expect(!path.contains(local(outside), eoFill: false))
    }

    @MainActor
    @Test func launchFallbackAndToastUseTheSameWindowGeometry() {
        let height = AgentRingButton.hitTargetSize * 20
        let frame = CGRect(x: AgentRingButton.hitTargetLeading,
                           y: height - AgentRingButton.hitTargetBottom - localFrame.height,
                           width: localFrame.width, height: localFrame.height)
        let fallback = AgentRingButton.landingCenter(windowHeight: height)
        #expect(fallback == AgentRingButton.visibleCenter(in: frame))
        #expect(fallback.x == ringCenter.x)
        #expect(height - fallback.y == ringCenter.y)
        #expect(AgentToastBubble.centerFromBottom == ringCenter.y)
        #expect(AgentToastBubble.leading - AgentRingButton.hitTargetTrailing == 8)
        #expect(AgentRingButton.cardLeading > AgentRingButton.hitTargetTrailing)
    }

    private func local(_ point: CGPoint) -> CGPoint {
        CGPoint(x: point.x - AgentRingButton.hitTargetLeading,
                y: localFrame.height - (point.y - AgentRingButton.hitTargetBottom))
    }

    private func ringPoint(angle: CGFloat, radius: CGFloat) -> CGPoint {
        CGPoint(x: ringCenter.x + radius * cos(angle), y: ringCenter.y + radius * sin(angle))
    }

    private func containsAnalytically(_ point: CGPoint) -> Bool {
        distance(point, hitCenter) <= hitRadius + tolerance || distance(point, ringCenter) <= ringRadius + tolerance
    }

    private func distance(_ first: CGPoint, _ second: CGPoint) -> CGFloat {
        hypot(first.x - second.x, first.y - second.y)
    }
}
