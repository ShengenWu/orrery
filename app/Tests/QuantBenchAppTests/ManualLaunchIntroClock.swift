import AppKit
import SwiftUI
@testable import QuantBenchApp

/// Drives an offscreen intro through explicit SwiftUI layout passes at a fixed frame time.
@MainActor
@Observable
final class ManualLaunchIntroClock {
    // A virtual delivery delay for the spring's completion callback.
    static let landingCompletionDelay = 1_000

    private let origin = Date(timeIntervalSinceReferenceDate: 0)
    private(set) var milliseconds = 0
    private var landing: (deadline: Int, complete: () -> Void)?

    private var date: Date { origin.addingTimeInterval(Double(milliseconds) / 1000) }

    func wrap(_ root: some View) -> some View {
        Host(clock: self, root: root)
    }

    func advance(to milliseconds: Int, in view: NSView) {
        precondition(milliseconds >= self.milliseconds)
        self.milliseconds = milliseconds
        render(in: view)
        if let landing, milliseconds >= landing.deadline {
            self.landing = nil
            landing.complete()
            render(in: view)
        }
    }

    func render(in view: NSView) {
        view.needsLayout = true
        view.layoutSubtreeIfNeeded()
    }

    func cancelScheduledLanding() {
        landing = nil
    }

    private struct Host<Root: View>: View {
        let clock: ManualLaunchIntroClock
        let root: Root

        var body: some View {
            let frameDate = clock.date
            root.environment(\.launchIntroTiming, LaunchIntroTiming(
                now: { clock.date },
                schedule: .animation(paused: true),
                frameDate: { _ in frameDate },
                animate: { _, changes, complete in
                    changes()
                    clock.landing = (clock.milliseconds + ManualLaunchIntroClock.landingCompletionDelay, complete)
                }
            ))
            .transaction { transaction in
                transaction.animation = nil
                transaction.disablesAnimations = true
            }
        }
    }
}
