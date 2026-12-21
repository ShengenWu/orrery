import Foundation
import Testing
@testable import QuantBenchApp

struct AppRestartTests {
    @Test(arguments: [(pid_t(23456) as pid_t?, "23456"), (nil, "")])
    func schedulesHelperBeforeTerminating(enginePID: pid_t?, expected: String) throws {
        let bundle = "/Applications/Research & 'Test' $HOME/Orrery.app"
        var events: [String] = []
        try AppRestart.request(appPID: 12345, managedEnginePID: enginePID, bundlePath: bundle, launch: { helper in
            events.append("launch")
            #expect(helper.executableURL?.path == "/bin/sh")
            let script = #"""
            i=0
            while { /bin/kill -0 "$1" || { [ -n "$2" ] && /bin/kill -0 "$2"; }; } 2>/dev/null && [ $i -lt 150 ]; do
                /bin/sleep 0.2
                i=$((i+1))
            done
            exec /usr/bin/open -n "$3"
            """#
            #expect(helper.arguments == ["-c", script, "sh", "12345", expected, bundle])
            #expect(helper.standardInput as? FileHandle === FileHandle.nullDevice)
            #expect(helper.standardOutput as? FileHandle === FileHandle.nullDevice)
            #expect(helper.standardError as? FileHandle === FileHandle.nullDevice)
        }, terminate: { events.append("terminate") })
        #expect(events == ["launch", "terminate"])
    }

    @Test func failedLaunchKeepsCurrentAppRunning() {
        struct LaunchFailure: Error {}
        #expect(throws: LaunchFailure.self) {
            try AppRestart.request(appPID: 12345, managedEnginePID: nil, bundlePath: "/Applications/Orrery.app",
                                   launch: { _ in throw LaunchFailure() },
                                   terminate: { Issue.record("Unexpected termination") })
        }
    }
}
