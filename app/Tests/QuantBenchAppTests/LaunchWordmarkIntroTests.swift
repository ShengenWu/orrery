import Testing
@testable import QuantBenchApp

@MainActor
@Test func reducedMotionShowsStaticWordmarkThenFadesWithoutLanding() {
    let first = LaunchWordmarkIntro.frame(at: 0, readyAt: nil, reduceMotion: true)
    #expect(first.written == 1)
    #expect(first.share == 1)
    #expect(first.cometAngle == 40)
    #expect(first.opacity == 1)
    #expect(!first.isFlying)
    #expect(LaunchWordmarkIntro.frame(at: 0.4, readyAt: 0, reduceMotion: true) == first)

    let fading = LaunchWordmarkIntro.frame(at: 0.5, readyAt: nil, reduceMotion: true)
    #expect(fading.share == 1)
    #expect(fading.cometAngle == first.cometAngle)
    #expect(fading.opacity > 0 && fading.opacity < 1)
    #expect(!fading.isFlying)

    let gone = LaunchWordmarkIntro.frame(at: 0.6, readyAt: 0, reduceMotion: true)
    #expect(gone.opacity == 0)
    #expect(!gone.isFlying)
    #expect(!LaunchWordmarkIntro.frame(at: 6, readyAt: nil, reduceMotion: true).isFlying)
}
