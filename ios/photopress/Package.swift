// swift-tools-version: 5.9
import PackageDescription

let package = Package(
    name: "photopress",
    platforms: [
        .iOS("13.0")
    ],
    products: [
        .library(name: "photopress", targets: ["photopress"])
    ],
    dependencies: [
        .package(name: "FlutterFramework", path: "../FlutterFramework")
    ],
    targets: [
        // photopress:binary-begin
        .binaryTarget(name: "PhotoPressRust", path: "Frameworks/PhotoPressRust.xcframework"),
        // photopress:binary-end
        .target(
            name: "photopress",
            dependencies: [
                .product(name: "FlutterFramework", package: "FlutterFramework"),
                "PhotoPressRust",
            ]
        ),
    ]
)
