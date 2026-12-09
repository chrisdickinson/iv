// swift-tools-version: 6.0
import PackageDescription

let package = Package(
    name: "iv-voice",
    platforms: [.macOS("26.0")],
    targets: [
        .executableTarget(
            name: "iv-voice",
            linkerSettings: [
                // A command-line tool has no bundle; macOS reads the usage
                // strings it shows when asking for the microphone from here.
                .unsafeFlags([
                    "-Xlinker", "-sectcreate", "-Xlinker", "__TEXT",
                    "-Xlinker", "__info_plist", "-Xlinker", Context.packageDirectory + "/Info.plist",
                ]),
            ]
        ),
    ]
)
