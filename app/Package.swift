// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "QuantBenchApp",
    platforms: [
        .macOS(.v15)
    ],
    products: [
        .executable(name: "QuantBenchApp", targets: ["QuantBenchApp"])
    ],
    targets: [
        .executableTarget(
            name: "QuantBenchApp",
            resources: [
                .copy("Resources")
            ],
            swiftSettings: [
                .swiftLanguageMode(.v5)
            ]
        )
    ]
)
