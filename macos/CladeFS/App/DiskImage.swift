// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

import AppKit
import SwiftUI

enum DiskImageFormat: String, CaseIterable {
    case ext4
    case xfs = "XFS"
    case btrfs = "Btrfs"
    case fat32 = "FAT32"
    case exfat = "exFAT"

    var minimumMiB: UInt64 {
        switch self {
        case .ext4, .fat32, .exfat: 64
        case .xfs: 300
        case .btrfs: 128
        }
    }

    var canMount: Bool {
        if #available(macOS 27, *) { return self != .btrfs }
        return false
    }

    var requirements: String {
        switch self {
        case .ext4: "Uses mke2fs from Homebrew e2fsprogs."
        case .fat32: "Uses the macOS FAT32 formatter."
        case .xfs, .exfat: "Formatting requires Docker and an internet connection."
        case .btrfs: "Formatting requires Docker and an internet connection. Mount this image on Linux. The bundled kernel lacks Btrfs support."
        }
    }

    func create(at destination: URL, sizeMiB: UInt64) throws {
        guard (minimumMiB...1_048_576).contains(sizeMiB) else {
            throw SetupError("Choose a size between \(minimumMiB) MiB and 1 TiB.")
        }
        let fm = FileManager.default
        guard !fm.fileExists(atPath: destination.path) else {
            throw SetupError("An item with this name already exists. Choose a new name.")
        }
        // Format only a fresh sparse file. Publishing with RENAME_EXCL protects a file that
        // appeared while the formatter was running, even after the Save sheet closed.
        let work = destination.deletingLastPathComponent().appendingPathComponent(".mkfs-\(UUID())")
        try fm.createDirectory(at: work, withIntermediateDirectories: false, attributes: [.posixPermissions: 0o700])
        defer {
            do { try fm.removeItem(at: work) }
            catch { NSLog("Couldn’t remove temporary image directory: %@", error.localizedDescription) }
        }
        let image = work.appendingPathComponent("disk.img")
        try Data().write(to: image, options: .withoutOverwriting)
        try fm.setAttributes([.posixPermissions: 0o600], ofItemAtPath: image.path)
        let file = try FileHandle(forWritingTo: image)
        try file.truncate(atOffset: sizeMiB << 20)
        try file.close()

        switch self {
        case .ext4:
            let tool = "/opt/homebrew/opt/e2fsprogs/sbin/mke2fs"
            guard fm.isExecutableFile(atPath: tool) else {
                throw SetupError("Install the formatter with brew install e2fsprogs, then try again.")
            }
            try run(tool, ["-q", "-t", "ext4", "-F", "-b", "4096", "-m", "0",
                           "-E", "assume_storage_prezeroed=1,root_owner=\(getuid()):\(getgid())", image.path])
        case .fat32:
            try run("/sbin/newfs_msdos", ["-F", "32", "-S", "512", "-s", String(sizeMiB * 2048),
                                          "-o", "0", "-u", "63", "-h", "255", image.path])
        case .btrfs:
            try formatInLinux(work, package: "btrfs-progs", arguments: ["mkfs.btrfs", "-q", "-K"])
        case .xfs:
            try formatInLinux(work, package: "xfsprogs", arguments: ["mkfs.xfs", "-q", "-K", "-m", "metadir=0"])
        case .exfat:
            try formatInLinux(work, package: "exfatprogs", arguments: ["mkfs.exfat"])
        }
        guard renamex_np(image.path, destination.path, UInt32(RENAME_EXCL)) == 0 else {
            throw NSError(domain: NSPOSIXErrorDomain, code: Int(errno), userInfo: [NSFilePathErrorKey: destination.path])
        }
    }

    private func run(_ path: String, _ args: [String]) throws {
        var env = ProcessInfo.processInfo.environment
        env["PATH"] = URL(fileURLWithPath: path).deletingLastPathComponent().path + ":/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin"
        let tool = SetupCommand(executable: URL(fileURLWithPath: path), environment: env)
        try tool.run(args, "Couldn’t format the \(rawValue) image. \(requirements)")
    }

    private func formatInLinux(_ directory: URL, package: String, arguments: [String]) throws {
        let paths = ["/opt/homebrew/bin/docker", "/usr/local/bin/docker",
                     "/Applications/Docker.app/Contents/Resources/bin/docker",
                     "/Applications/OrbStack.app/Contents/MacOS/xbin/docker"]
        guard let docker = paths.first(where: FileManager.default.isExecutableFile) else {
            throw SetupError("Start Docker Desktop or OrbStack to create a \(rawValue) image.")
        }
        // Only the temporary directory is shared. Paths and tool arguments stay out of shell code.
        let source = directory.path.replacingOccurrences(of: "\"", with: "\"\"")
        let alpine = "alpine@sha256:49340b346798875b5592e5d420241f2f9cfba5f47e62ebb1446a1b34734e898f"
        try run(docker, ["run", "--rm", "--platform", "linux/arm64", "--mount",
                         "type=bind,\"source=\(source)\",target=/work", alpine,
                         "sh", "-ec", #"apk add --no-cache "$1" >/dev/null; shift; exec "$@" /work/disk.img"#,
                         "format", package] + arguments)
    }
}

struct NewDiskImageView: View {
    let model: CladeFSModel
    let actions: WindowActions
    @State private var format: DiskImageFormat = .ext4
    @State private var amount = "4"
    @State private var unit: UInt64 = 1024
    @State private var mount = true
    @State private var busy = false
    @State private var errorMessage: String?
    @State private var saved: URL?

    private var sizeMiB: UInt64? {
        guard let size = UInt64(amount), size <= 1_048_576 / unit,
              size * unit >= format.minimumMiB else { return nil }
        return size * unit
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Form {
                Picker("Format", selection: $format) {
                    ForEach(DiskImageFormat.allCases, id: \.self) { Text($0.rawValue).tag($0) }
                }
                HStack {
                    TextField("Size", text: $amount)
                    Picker("Unit", selection: $unit) {
                        Text("MiB").tag(UInt64(1))
                        Text("GiB").tag(UInt64(1024))
                    }.labelsHidden().fixedSize()
                }
                if format.canMount {
                    Toggle("Mount in Finder after creating", isOn: $mount)
                }
            }
            .formStyle(.grouped)
            .frame(height: format.canMount ? 166 : 124)
            .disabled(busy || saved != nil)
            Text(sizeMiB == nil ? "Enter a whole number between \(format.minimumMiB) MiB and 1 TiB." : format.requirements)
                .foregroundStyle(.secondary)
            if let errorMessage { Text(errorMessage).foregroundStyle(.red).textSelection(.enabled) }
            HStack {
                if busy { ProgressView("Creating image…") }
                Spacer()
                if let saved {
                    Button("Show in Finder") { NSWorkspace.shared.activateFileViewerSelecting([saved]) }
                    Button("Done", action: actions.close).keyboardShortcut(.defaultAction)
                } else {
                    Button("Cancel", action: actions.close).keyboardShortcut(.cancelAction).disabled(busy)
                    Button("Create…", action: chooseDestination)
                        .buttonStyle(.borderedProminent)
                        .keyboardShortcut(.defaultAction)
                        .disabled(busy || sizeMiB == nil)
                }
            }
        }
        .padding(20)
        .frame(width: 440)
        .fixedSize(horizontal: false, vertical: true)
    }

    private func chooseDestination() {
        guard let window = actions.window, let sizeMiB else { return }
        let panel = NSSavePanel()
        panel.nameFieldStringValue = "Untitled.img"
        panel.canCreateDirectories = true
        panel.prompt = "Create"
        panel.beginSheetModal(for: window) { response in
            guard response == .OK, let url = panel.url else { return }
            busy = true
            errorMessage = nil
            let selected = format
            window.standardWindowButton(.closeButton)?.isEnabled = false
            Task {
                defer {
                    window.standardWindowButton(.closeButton)?.isEnabled = true
                    busy = false
                }
                do {
                    try await Task.detached(priority: .userInitiated) {
                        try selected.create(at: url, sizeMiB: sizeMiB)
                    }.value
                    saved = url
                    if mount && selected.canMount {
                        try await model.mountTarget(url.absoluteString, readOnly: false)
                    } else {
                        NSWorkspace.shared.activateFileViewerSelecting([url])
                    }
                    actions.close()
                } catch {
                    errorMessage = saved == nil ? error.localizedDescription :
                        "Saved \(url.lastPathComponent), but mounting failed. \(error.localizedDescription)"
                }
            }
        }
    }
}
