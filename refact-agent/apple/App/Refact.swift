import SwiftUI

@main
struct RefactApp: App {
    var body: some Scene {
        WindowGroup { RefactRoot() }
        #if os(macOS)
        .defaultSize(width: 1220, height: 820)
        #endif
    }
}
