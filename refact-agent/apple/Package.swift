// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "RefactApple",
    platforms: [.macOS(.v15), .iOS(.v18), .watchOS(.v11)],
    products: [.library(name: "RefactKit", targets: ["RefactKit"])],
    targets: [
        .target(name: "RefactKit"),
        .testTarget(name: "RefactKitTests", dependencies: ["RefactKit"])
    ],
    swiftLanguageModes: [.v5]
)
