import SwiftUI

@main
struct BtrfsApp: App {
    var body: some Scene {
        Window("Btrfs", id: "setup") {
            VStack(alignment: .leading, spacing: 12) {
                Label("Btrfs", systemImage: "externaldrive").font(.title2)
                Text("Enable Btrfs in System Settings → General → Login Items & Extensions → File System Extensions.")
                Text("Mounts are read-only by default. Use -W only for an exclusive device with a backup. You can quit this app after setup.")
                    .foregroundStyle(.secondary)
            }
            .frame(width: 360, alignment: .leading)
            .padding(24)
        }
        .windowResizability(.contentSize)
    }
}
