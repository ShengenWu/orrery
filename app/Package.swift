// swift-tools-version: 6.2
import PackageDescription

let package = Package(
    name: "QuantBenchApp",
    platforms: [
        .macOS(.v26)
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
        ),
        .testTarget(
            name: "QuantBenchAppTests",
            dependencies: ["QuantBenchApp"],
            swiftSettings: [
                .swiftLanguageMode(.v5)
            ]
        )
    ]
)
