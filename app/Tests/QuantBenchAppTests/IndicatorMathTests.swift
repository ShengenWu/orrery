import Foundation
import JavaScriptCore
import Testing

struct IndicatorMathTests {
    private struct GoldenCase: Decodable {
        let kind: String
        let params: [String: Double]
        let gapped: Bool
        let indices: [Int]
        let columns: [String: [Double?]]
    }

    @Test func independentGoldenValues() throws {
        let js = try engine()
        let cases = try JSONDecoder().decode([GoldenCase].self, from: Data(Self.golden.utf8))
        for item in cases {
            let params = try JSONEncoder().encode(item.params)
            let config = String(decoding: params, as: UTF8.self)
            let input = item.gapped ? "gapped" : "bars"
            let name = "\(item.kind) \(config) on \(input)"
            let result = try evaluate("IndicatorMath.calculate(\(input), '\(item.kind)', \(config))", in: js)
            #expect(Set(result.keys) == Set(item.columns.keys), Comment(rawValue: name))
            for (column, expected) in item.columns {
                let points = try #require(result[column])
                try #require(points.count == 60)
                for (index, golden) in zip(item.indices, expected) {
                    let message = Comment(rawValue: "\(name), \(column)[\(index)]")
                    if let golden {
                        let actual = try #require(points[index], message)
                        #expect(abs(actual - golden) <= 1e-9, message)
                    } else {
                        #expect(points[index] == nil, message)
                    }
                }
            }
        }
    }

    @Test func cacheUsesKindParametersAndBundleGeneration() throws {
        let js = try engine()
        let result = try #require(js.evaluateScript("""
            (() => {
              const compute = IndicatorMath.createCache();
              const first = compute(bars, 1, 'boll', { period: 6, mult: 2 });
              const second = compute(bars, 1, 'boll', { mult: 2, period: 6 });
              const third = compute(bars, 1, 'boll', { period: 10, mult: 2 });
              return first === second && first !== third &&
                      first !== compute(bars, 1, 'donchian', { period: 6 }) &&
                      first !== compute(gapped, 2, 'boll', { period: 6, mult: 2 });
            })();
            """))
        #expect(result.isBoolean && result.toBool())
    }

    @Test func zeroDenominatorsAndStrictSuperTrendFlip() throws {
        let js = try engine()
        js.evaluateScript("""
            const flat = Array(10).fill({ high: 4, low: 4, close: 4, volume: 0 });
            const rising = flat.map((bar, i) => ({ ...bar, close: i }));
            const falling = flat.map((bar, i) => ({ ...bar, close: -i }));
            const touches = [
                { high: 10, low: 8, close: 9 }, { high: 10, low: 8, close: 9 },
                { high: 12, low: 10, close: 11 }, { high: 13, low: 11, close: 12 },
            ];
            """)
        let vwap = try evaluate("IndicatorMath.calculate(flat, 'vwap', { period: 3 })", in: js)
        #expect(vwap["line"] == Array(repeating: nil, count: 10))
        for (input, last) in [("flat", 50.0), ("rising", 100.0), ("falling", 0.0)] {
            let rsi = try evaluate("IndicatorMath.calculate(\(input), 'rsi', { period: 3 })", in: js)
            #expect(rsi["line"] == Array(repeating: nil, count: 3) + Array(repeating: last, count: 7))
        }
        let kdj = try evaluate("IndicatorMath.calculate(flat, 'kdj', { period: 3, m1: 3, m2: 5 })", in: js)
        for key in ["k", "d", "j"] {
            #expect(kdj[key] == [nil, nil, 50, 50, 50, 50, 50, 50, 50, 50])
        }
        let trend = try evaluate("IndicatorMath.calculate(touches, 'supertrend', { period: 2, mult: 1 })", in: js)
        #expect(trend["direction"] == [nil, -1, -1, 1])
        #expect(trend["line"]?[2] == 11)
    }

    private func engine() throws -> JSContext {
        let app = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
            .deletingLastPathComponent().deletingLastPathComponent()
        let url = app.appendingPathComponent("Sources/QuantBenchApp/Resources/ChartWeb/indicators.js")
        let js = try #require(JSContext())
        js.evaluateScript(try String(contentsOf: url, encoding: .utf8), withSourceURL: url)
        js.evaluateScript("""
            function fixture(gapped) {
              return Array.from({ length: 60 }, (_, i) => {
                const base = i < 12 ? 100 + 3*i : i < 27 ? 136 - 4*(i-12) : i < 44 ? 76 + 5*(i-27) : 161 - 3*(i-44);
                const close = base + (i*7 % 9) - 4;
                return {
                  high: gapped && i === 23 ? null : close + 1 + i % 4,
                  low: close - 1 - i % 3,
                  close: gapped && i === 34 ? null : close,
                  volume: gapped && i === 19 ? null : i < 7 || i % 9 === 0 ? 0 : 40 + i*17 % 113,
                };
              });
            }
            const bars = fixture(false), gapped = fixture(true);
            """)
        try #require(js.exception == nil)
        return js
    }

    private func evaluate(_ expression: String, in js: JSContext) throws -> [String: [Double?]] {
        let value = try #require(js.evaluateScript("JSON.stringify(\(expression))"))
        let json = try #require(value.toString())
        return try JSONDecoder().decode([String: [Double?]].self, from: Data(json.utf8))
    }

    // Generated outside the repository with Python Decimal (65 digits).
    // The reference uses direct windows and independent recurrence formulas.
    private static let golden = """
    [{"kind":"sma","params":{"period":20},"gapped":false,"indices":[0,5,6,7,12,18,19,20,27,32,43,49,59],"columns":{"line":[null,null,null,null,null,null,118.65,119.1,110.2,100.8,111.3,132.3,140.55]}},
    {"kind":"sma","params":{"period":60},"gapped":false,"indices":[0,5,6,7,12,20,27,32,43,49,58,59],"columns":{"line":[null,null,null,null,null,null,null,null,null,null,null,120.1]}},
    {"kind":"sma","params":{"period":61},"gapped":false,"indices":[0,5,6,7,12,20,27,32,43,49,59],"columns":{"line":[null,null,null,null,null,null,null,null,null,null,null]}},
    {"kind":"ema","params":{"period":8},"gapped":false,"indices":[0,5,6,7,12,20,27,32,43,49,59],"columns":{"line":[null,null,null,110.75,125.3441929583905,114.90049973633816,88.52720940787263,92.63104893424301,139.59802767767084,147.9302996160445,126.19091929816362]}},
    {"kind":"boll","params":{"period":10,"mult":2.5},"gapped":false,"indices":[0,5,6,7,8,9,12,20,27,32,43,49,59],"columns":{"middle":[null,null,null,null,null,113.1,122.4,121.4,93.6,87.9,133.5,151.2,129.9],"upper":[null,null,null,null,null,134.67689736732322,144.9333086784875,148.19085664923762,124.1204849240637,109.90710112668181,171.9260653723485,166.96388277043445,153.47037335300396],"lower":[null,null,null,null,null,91.52310263267677,99.8666913215125,94.60914335076237,63.07951507593629,65.89289887331819,95.07393462765151,135.43611722956555,106.32962664699602]}},
    {"kind":"donchian","params":{"period":8},"gapped":false,"indices":[0,5,6,7,12,20,27,32,43,49,59],"columns":{"upper":[null,null,null,125.0,138.0,135.0,106.0,106.0,160.0,161.0,138.0],"lower":[null,null,null,95.0,116.0,102.0,71.0,71.0,116.0,141.0,114.0],"middle":[null,null,null,110.0,127.0,118.5,88.5,88.5,138.0,151.0,126.0]}},
    {"kind":"vwap","params":{"period":5},"gapped":false,"indices":[0,5,6,7,12,20,27,32,43,49,59],"columns":{"line":[null,null,null,121.66666666666667,132.2872427983539,113.28337874659401,85.98014184397164,93.47687074829932,146.14950980392157,151.93510324483776,121.97460317460317]}},
    {"kind":"supertrend","params":{"period":6,"mult":1.5},"gapped":false,"indices":[0,4,5,6,7,9,10,12,14,15,20,27,28,29,32,43,47,48,49,59],"columns":{"line":[null,null,128.5,128.5,128.5,128.5,123.56147119341564,126.13991055098309,126.13991055098309,137.0162554681811,115.01457025952493,84.83435428642755,84.83435428642755,74.67058730109197,91.4042750585023,145.49793757033942,148.14926942727976,158.3546740088335,153.37889500736125,126.99661845438207],"direction":[null,null,-1.0,-1.0,-1.0,-1.0,1.0,1.0,1.0,-1.0,-1.0,-1.0,-1.0,1.0,1.0,1.0,1.0,-1.0,-1.0,-1.0]}},
    {"kind":"volume","params":{"fast":5,"slow":20},"gapped":false,"indices":[0,3,4,5,6,7,12,18,19,20,27,32,43,49,59],"columns":{"volume":[0.0,0.0,0.0,0.0,0.0,46.0,131.0,0.0,137.0,41.0,0.0,132.0,93.0,82.0,139.0],"fast":[null,null,0.0,0.0,0.0,9.2,81.0,62.0,79.0,73.4,94.0,98.0,81.6,67.8,105.0],"slow":[null,null,null,null,null,null,null,null,52.3,54.35,82.2,86.45,88.65,84.95,87.1]}},
    {"kind":"macd","params":{"fast":5,"slow":12,"signal":4},"gapped":false,"indices":[0,5,6,7,10,11,12,13,14,20,27,32,43,49,59],"columns":{"dif":[null,null,null,null,null,10.867901234567901,10.565780310224755,8.776595157506838,7.855690960716894,-4.16934590344327,-11.745516095732254,0.19743022502340357,14.653696589747069,4.7465383546085995,-6.730882873959629],"dea":[null,null,null,null,null,null,null,null,9.516491915754097,-1.7481878985213228,-10.0742891617134,-3.3991708686410487,13.489585126215205,7.924630875910729,-5.963207559404085],"histogram":[null,null,null,null,null,null,null,null,-1.6608009550372032,-2.4211580049219474,-1.6712269340188535,3.5966010936644524,1.1641114635318626,-3.17809252130213,-0.767675314555544]}},
    {"kind":"macd","params":{"fast":12,"slow":26,"signal":9},"gapped":false,"indices":[0,5,6,7,12,20,24,25,27,32,33,43,49,59],"columns":{"dif":[null,null,null,null,null,null,null,-11.082492342225525,-13.371995838695007,-9.019700157806017,-7.218144837563769,10.846426040547914,11.524795359739583,-0.7693204383913558],"dea":[null,null,null,null,null,null,null,null,null,null,-11.278331439270453,4.004765615345061,10.250795212933337,3.5605743156341494],"histogram":[null,null,null,null,null,null,null,null,null,null,4.060186601706683,6.8416604252028534,1.2740001468062472,-4.3298947540255055]}},
    {"kind":"rsi","params":{"period":9},"gapped":false,"indices":[0,5,6,7,8,9,12,20,27,32,43,49,59],"columns":{"line":[null,null,null,null,null,100.0,100.0,38.368951827074625,18.707666171026666,60.22023737297776,87.50020348106753,55.49189450974982,35.968049825108004]}},
    {"kind":"atr","params":{"period":6},"gapped":false,"indices":[0,4,5,6,7,12,20,27,32,43,49,59],"columns":{"line":[null,null,6.666666666666667,6.222222222222222,6.185185185185185,5.906726299344612,7.34304683968329,7.556236190951707,8.397149960998467,7.668041619773724,6.919263338240835,7.164788030212265]}},
    {"kind":"kdj","params":{"period":9,"m1":3,"m2":5},"gapped":false,"indices":[0,5,6,7,8,12,20,27,32,43,49,59],"columns":{"k":[null,null,null,null,63.333333333333336,84.33449963019855,16.105179486408083,5.669709174444467,67.40518621494843,93.34375209114057,51.24766198680172,11.901484970805475],"d":[null,null,null,null,52.666666666666664,68.90862417932526,38.963296946948425,14.313654194117824,36.056533393826264,87.29919689245527,78.25601804636885,21.00208012540834],"j":[null,null,null,null,84.66666666666667,115.18625053194515,-29.6110554346726,-11.618180864902246,130.10249185719277,105.43286248851118,-2.769050132332542,-6.299705338400257]}},
    {"kind":"ema","params":{"period":8},"gapped":true,"indices":[0,5,6,7,12,18,19,20,22,23,24,27,32,33,34,35,41,42,43,49,59],"columns":{"line":[null,null,null,110.75,125.3441929583905,119.65184650292635,117.72921394672049,114.90049973633816,107.28548749482185,104.77760138486144,101.49368996600334,88.52720940787263,92.63104893424301,96.04637139330012,null,null,null,133.5,138.5,147.68722115907505,126.17122675633645]}},
    {"kind":"vwap","params":{"period":5},"gapped":true,"indices":[0,5,6,7,12,18,19,20,22,23,24,27,28,32,33,34,35,38,39,43,49,59],"columns":{"line":[null,null,null,121.66666666666667,132.2872427983539,121.3741935483871,null,null,null,null,null,null,83.49019607843137,93.47687074829932,98.41855072463768,null,null,null,129.69822940723634,146.14950980392157,151.93510324483776,121.97460317460317]}},
    {"kind":"supertrend","params":{"period":6,"mult":1.5},"gapped":true,"indices":[0,4,5,6,7,9,10,12,14,15,18,19,20,22,23,24,27,28,29,31,32,33,34,35,39,40,41,43,47,48,49,59],"columns":{"line":[null,null,128.5,128.5,128.5,128.5,123.56147119341564,126.13991055098309,126.13991055098309,137.0162554681811,119.52098117371591,119.52098117371591,115.01457025952493,104.60734045800342,null,null,null,null,97.5,97.5,91.88425925925925,97.15354938271605,null,null,null,148.0,137.25,145.49305555555554,148.1464441872428,158.35663598108138,153.3805299842345,126.99693532385359],"direction":[null,null,-1.0,-1.0,-1.0,-1.0,1.0,1.0,1.0,-1.0,-1.0,-1.0,-1.0,-1.0,null,null,null,null,-1.0,-1.0,1.0,1.0,null,null,null,-1.0,1.0,1.0,1.0,-1.0,-1.0,-1.0]}},
    {"kind":"volume","params":{"fast":5,"slow":20},"gapped":true,"indices":[0,3,4,5,6,7,12,18,19,20,22,23,24,27,32,33,34,35,38,39,43,49,59],"columns":{"volume":[0.0,0.0,0.0,0.0,0.0,46.0,131.0,0.0,null,41.0,75.0,92.0,109.0,0.0,132.0,149.0,53.0,70.0,121.0,138.0,93.0,82.0,139.0],"fast":[null,null,0.0,0.0,0.0,9.2,81.0,62.0,null,null,null,null,75.0,94.0,98.0,115.0,109.4,103.8,69.6,86.6,81.6,67.8,105.0],"slow":[null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,null,88.45,88.65,84.95,87.1]}},
    {"kind":"rsi","params":{"period":9},"gapped":true,"indices":[0,5,6,7,8,9,12,18,19,20,22,23,24,27,32,33,34,35,43,44,49,59],"columns":{"line":[null,null,null,null,null,100.0,100.0,40.47008491752318,45.137219888141665,38.368951827074625,28.244215570605366,33.47207472308563,28.757890913024493,18.707666171026666,60.22023737297776,62.637781536283036,null,null,null,100.0,62.714657803376724,38.39496401777774]}},
    {"kind":"atr","params":{"period":6},"gapped":true,"indices":[0,4,5,6,7,12,18,19,20,22,23,24,27,28,29,32,33,34,35,39,40,43,49,59],"columns":{"line":[null,null,6.666666666666667,6.222222222222222,6.185185185185185,5.906726299344612,7.013987449143938,7.011656207619948,7.34304683968329,7.404893638668952,null,null,null,null,7.333333333333333,8.07716049382716,7.564300411522634,null,null,null,7.0,7.671296296296297,6.9203533228229945,7.1649640688075475]}},
    {"kind":"kdj","params":{"period":9,"m1":3,"m2":5},"gapped":true,"indices":[0,5,6,7,8,12,18,19,20,22,23,24,27,31,32,33,34,35,43,49,59],"columns":{"k":[null,null,null,null,63.333333333333336,84.33449963019855,23.16739388236885,19.74600452372977,16.105179486408083,9.27360966526682,null,null,null,null,65.71428571428571,75.43345543345544,null,63.829787234042556,92.51010398957992,51.17447477349598,11.900215792556478],"d":[null,null,null,null,52.666666666666664,68.90862417932526,50.91078175917195,44.67782631208351,38.963296946948425,28.65326193512803,null,null,null,null,53.142857142857146,57.6009768009768,null,52.765957446808514,83.59846317038729,77.14054427090127,20.87571780183703],"j":[null,null,null,null,84.66666666666667,115.18625053194515,-32.31938187123734,-30.117639052977704,-29.6110554346726,-29.4856948744556,null,null,null,null,90.85714285714286,111.0984126984127,null,85.95744680851064,110.33338562796517,-0.7576642213146159,-6.050788226004627]}}]
    """
}
