import Foundation
import Testing
@testable import QuantBenchApp

struct IndicatorConfigTests {
    @Test func roundTripsInstancesWithSameKindAndSeparateVolumeVisibility() throws {
        var config = IndicatorConfig.defaults
        let third = config.add(.sma)
        config.update(third) { instance in
            var params = instance.params
            params[.period] = 200
            #expect(instance.updateParameters(params) == nil)
            instance.visible = false
        }
        config.volume.fastVisible = false
        config.add(.macd)
        #expect(config.overlays.map { $0.params[.period] } == [20, 60, 200])
        #expect(Set(config.instances.map(\.id)).count == config.instances.count)
        let encoded = try #require(config.encoded())
        #expect(IndicatorConfig.load(encoded) == config)
    }

    @Test func fallbackAndRestoreShareDefaults() throws {
        var config = IndicatorConfig.defaults
        config.remove(try #require(config.volume.movingAverages?.id))
        config.add(.rsi)
        let encoded = try #require(config.encoded())
        var changedVersion = try #require(JSONSerialization.jsonObject(with: Data(encoded.utf8)) as? [String: Any])
        changedVersion["version"] = 2
        #expect(try load(changedVersion) == .defaults)
        #expect(IndicatorConfig.load("{bad JSON") == .defaults)
        #expect(IndicatorConfig.load("{}") == .defaults)
        config.restoreDefaults()
        #expect(config == .defaults)
        #expect(config.overlays.map { $0.params[.period] } == [20, 60])
        #expect(config.volume.movingAverages?.params[.fast] == 5)
        #expect(config.volume.movingAverages?.params[.slow] == 20)
        #expect(config.subPane == nil)
    }

    @Test func clampingAndDuplicateIdentityRepairOnDecode() throws {
        var config = IndicatorConfig.defaults
        config.add(.boll)
        config.add(.supertrend)
        config.add(.kdj)
        let firstID = config.overlays[0].id.uuidString
        let encoded = try #require(config.encoded())
        var json = try #require(JSONSerialization.jsonObject(with: Data(encoded.utf8)) as? [String: Any])
        var overlays = try #require(json["overlays"] as? [[String: Any]])
        overlays[0]["params"] = ["period": 999, "unused": 2]
        overlays[1]["id"] = firstID
        overlays[1]["params"] = ["period": 1]
        overlays[1]["colorIndex"] = -1
        overlays[2]["params"] = ["period": 5.2, "mult": 8]
        overlays[3]["params"] = ["period": 201, "mult": 0]
        json["overlays"] = overlays
        var sub = try #require(json["subPane"] as? [String: Any])
        sub["params"] = ["period": 205, "m1": 0, "m2": 999]
        json["subPane"] = sub

        let loaded = try load(json)
        #expect(loaded.overlays[0].id == config.overlays[0].id)
        #expect(loaded.overlays[1].id != config.overlays[0].id)
        #expect(loaded.overlays[1].colorIndex == 0)
        #expect(loaded.overlays.map { $0.params[.period] } == [500, 2, 5, 200])
        #expect(loaded.overlays[0].params == .init(["period": 500]))
        #expect(loaded.overlays[2].params[.mult] == 5)
        #expect(loaded.overlays[3].params[.mult] == 0.5)
        #expect(loaded.subPane?.params == .init(["period": 200, "m1": 1, "m2": 50]))

        sub["kind"] = "macd"
        sub["params"] = ["fast": 999, "slow": 1, "signal": 0]
        json["subPane"] = sub
        let macd = try load(json)
        #expect(macd.subPane?.params == .init(["fast": 499, "slow": 500, "signal": 2]))
    }

    @Test func macdRequiresStrictOrderAndRejectsInvalidEdits() {
        var macd = IndicatorInstance(kind: .macd)
        let original = macd.params
        for fast in [26.0, 42.0] {
            var edited = original
            edited[.fast] = fast
            #expect(macd.updateParameters(edited) == .macdOrder)
            #expect(macd.params == original)
        }
        var edited = original
        edited[.fast] = 2.5
        #expect(macd.updateParameters(edited) == .range(IndicatorKind.macd.fields[0]))
        edited[.fast] = 2
        #expect(macd.updateParameters(edited) == nil)
        #expect(macd.params == edited)
    }

    @Test func secondaryPaneIsSingleChoiceAndVolumeCanBeReadded() throws {
        var config = IndicatorConfig.defaults
        let rsi = config.add(.rsi)
        #expect(config.add(.rsi) == rsi)
        let kdj = config.add(.kdj)
        #expect(config.subPane?.id == kdj)
        #expect(!config.instances.contains { $0.id == rsi })

        let volume = try #require(config.volume.movingAverages?.id)
        config.remove(volume)
        #expect(config.volume.movingAverages == nil)
        #expect(config.add(.volume) != volume)
        #expect(config.volume.fastVisible && config.volume.slowVisible)
    }

    private func load(_ object: [String: Any]) throws -> IndicatorConfig {
        let data = try JSONSerialization.data(withJSONObject: object)
        return IndicatorConfig.load(String(decoding: data, as: UTF8.self))
    }
}
