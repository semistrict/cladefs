// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

import AppKit
import Darwin
import FSKit
import ServiceManagement
import SwiftUI

/// Renders the Cell Mitosis monochrome mark as a crisp template `NSImage` for the macOS menu bar.
private func makeMenuBarIcon() -> NSImage {
    let size = NSSize(width: 18, height: 18)
    let img = NSImage(size: size, flipped: false) { rect in
        let scale = rect.width / 256.0
        guard let ctx = NSGraphicsContext.current?.cgContext else { return false }
        ctx.saveGState()
        // Flip to SVG top-down coordinates.
        ctx.translateBy(x: 0, y: rect.height)
        ctx.scaleBy(x: scale, y: -scale)

        func hexPath(_ pts: [(CGFloat, CGFloat)]) -> CGMutablePath {
            let p = CGMutablePath()
            p.move(to: CGPoint(x: pts[0].0, y: pts[0].1))
            for pt in pts.dropFirst() {
                p.addLine(to: CGPoint(x: pt.0, y: pt.1))
            }
            p.closeSubpath()
            return p
        }

        let leftHex = hexPath([
            (96, 46), (161.8, 84), (161.8, 160), (96, 198), (30.2, 160), (30.2, 84),
        ])
        let rightHex = hexPath([
            (160, 58), (225.8, 96), (225.8, 172), (160, 210), (94.2, 172), (94.2, 96),
        ])

        NSColor.black.setStroke()
        NSColor.black.setFill()
        ctx.setLineWidth(20)
        ctx.setLineJoin(.round)

        ctx.addPath(leftHex)
        ctx.strokePath()

        ctx.addPath(rightHex)
        ctx.strokePath()

        ctx.fillEllipse(in: CGRect(x: 128 - 17, y: 128 - 17, width: 34, height: 34))
        ctx.restoreGState()
        return true
    }
    img.isTemplate = true
    return img
}

struct ActiveMount: Identifiable, Equatable {
    let id: String
    let mountPoint: String
    let source: String
    let readOnly: Bool

    var displayName: String {
        let name = URL(fileURLWithPath: mountPoint).lastPathComponent
        return name.isEmpty ? mountPoint : name
    }
}

private func listActiveCladefsMounts() -> [ActiveMount] {
    var mntBuf: UnsafeMutablePointer<statfs>?
    let count = getmntinfo_r_np(&mntBuf, MNT_NOWAIT)
    guard count > 0, let base = mntBuf else { return [] }
    defer { free(base) }

    var out: [ActiveMount] = []
    for i in 0..<Int(count) {
        var entry = base[i]
        let fsType = withUnsafeBytes(of: &entry.f_fstypename) { raw in
            String(cString: raw.bindMemory(to: CChar.self).baseAddress!)
        }
        let mntOn = withUnsafeBytes(of: &entry.f_mntonname) { raw in
            String(cString: raw.bindMemory(to: CChar.self).baseAddress!)
        }
        let mntFrom = withUnsafeBytes(of: &entry.f_mntfromname) { raw in
            String(cString: raw.bindMemory(to: CChar.self).baseAddress!)
        }
        if fsType == "cladefs" {
            out.append(ActiveMount(
                id: mntOn,
                mountPoint: mntOn,
                source: mntFrom,
                readOnly: (entry.f_flags & UInt32(MNT_RDONLY)) != 0
            ))
        }
    }
    return out.sorted { $0.mountPoint < $1.mountPoint }
}

@main
struct CladeFSApp: App {
    @StateObject private var model = CladeFSModel()

    var body: some Scene {
        MenuBarExtra {
            MenuBarContentView(model: model)
                .frame(width: 340)
        } label: {
            Image(nsImage: makeMenuBarIcon())
                .accessibilityLabel("CladeFS")
        }
        .menuBarExtraStyle(.window)
    }
}

@MainActor
final class CladeFSModel: ObservableObject {
    @Published var extensionEnabled: Bool = false
    @Published var extensionFound: Bool = false
    @Published var statusMessage: String = "Checking FSKit extension..."
    @Published var targetText: String = ""
    @Published var readOnly: Bool = false
    @Published var activeMounts: [ActiveMount] = []
    @Published var launchAtLogin: Bool = false
    @Published var loginItemStatusNote: String?

    static let extensionBundleID = "com.semistrict.cladefs.filesystem"
    private static let autoLoginAttemptedKey = "cladefs.didAutoRegisterLoginItem.v2"

    init() {
        ensureLaunchAtLoginOnFirstRun()
        Task {
            await refreshAll()
        }
    }

    private func ensureLaunchAtLoginOnFirstRun() {
        let service = SMAppService.mainApp
        if !UserDefaults.standard.bool(forKey: Self.autoLoginAttemptedKey) {
            if service.status == .notRegistered || service.status == .notFound {
                do {
                    try service.register()
                    UserDefaults.standard.set(true, forKey: Self.autoLoginAttemptedKey)
                } catch {
                    loginItemStatusNote = error.localizedDescription
                }
            } else {
                UserDefaults.standard.set(true, forKey: Self.autoLoginAttemptedKey)
            }
        }
        syncLoginItemStatus()
    }

    func syncLoginItemStatus() {
        let status = SMAppService.mainApp.status
        switch status {
        case .enabled:
            launchAtLogin = true
            loginItemStatusNote = nil
        case .requiresApproval:
            launchAtLogin = true
            loginItemStatusNote = "Approve in Login Items"
        case .notRegistered, .notFound:
            launchAtLogin = false
            loginItemStatusNote = nil
        @unknown default:
            launchAtLogin = false
            loginItemStatusNote = nil
        }
    }

    func setLaunchAtLogin(_ enabled: Bool) {
        let service = SMAppService.mainApp
        do {
            if enabled {
                try service.register()
            } else {
                try service.unregister()
            }
            loginItemStatusNote = nil
        } catch {
            loginItemStatusNote = error.localizedDescription
        }
        syncLoginItemStatus()
    }

    func refreshAll() async {
        syncLoginItemStatus()
        activeMounts = listActiveCladefsMounts()
        do {
            let exts = try await FSClient.shared.installedExtensions
            if let mine = exts.first(where: { $0.bundleIdentifier == Self.extensionBundleID }) {
                extensionFound = true
                extensionEnabled = mine.isEnabled
                statusMessage = mine.isEnabled
                    ? "FSKit extension is enabled and ready."
                    : "Extension disabled — enable it in System Settings."
            } else {
                extensionFound = false
                extensionEnabled = false
                statusMessage = "Extension not registered yet. Move CladeFS.app to /Applications."
            }
        } catch {
            statusMessage = "FSKit status error: \(error.localizedDescription)"
        }
    }

    func openExtensionSettings() {
        if #available(macOS 27.0, *) {
            _ = FSClient.shared.openFileSystemExtensionsSettings()
        } else if let url = URL(string: "x-apple.systempreferences:com.apple.LoginItems-Settings.extension") {
            NSWorkspace.shared.open(url)
        }
    }

    func openLoginItemsSettings() {
        SMAppService.openSystemSettingsLoginItems()
    }

    func pickImageOrCellDir() {
        NSApp.activate(ignoringOtherApps: true)
        let panel = NSOpenPanel()
        panel.canChooseFiles = true
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.prompt = "Select"
        panel.message = "Choose a Linux disk image (.img/.ext4/.xfs/.erofs) or a cladefs cell directory"
        if panel.runModal() == .OK, let url = panel.url {
            targetText = url.path
        }
    }

    func mountCurrentTarget() async {
        let trimmed = targetText.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }

        let resource: FSResource
        if trimmed.contains("://"), let url = URL(string: trimmed) {
            if url.isFileURL {
                resource = FSPathURLResource(url: url, writable: !readOnly)
            } else {
                resource = FSGenericURLResource(url: url)
            }
        } else {
            let url = URL(fileURLWithPath: trimmed)
            resource = FSPathURLResource(url: url, writable: !readOnly)
        }

        var opts: [String] = []
        if readOnly {
            opts.append("--rdonly")
        }

        statusMessage = "Mounting via in-process V8 unkernel..."
        if #available(macOS 27.0, *) {
            do {
                let mountURL: URL = try await withCheckedThrowingContinuation { cont in
                    FSClient.shared.mountSingleVolume(
                        resource: resource,
                        bundleID: Self.extensionBundleID,
                        options: opts
                    ) { url, err in
                        if let err {
                            cont.resume(throwing: err)
                        } else if let url {
                            cont.resume(returning: url)
                        } else {
                            cont.resume(throwing: NSError(domain: NSPOSIXErrorDomain, code: Int(EIO)))
                        }
                    }
                }
                statusMessage = "Mounted at \(mountURL.path)"
                activeMounts = listActiveCladefsMounts()
                openInFinder(mountURL.path)
            } catch {
                statusMessage = "Mount failed: \(error.localizedDescription)"
            }
        } else {
            statusMessage = "Use CLI: mount -F -t cladefs /dev/diskN /tmp/mnt"
        }
    }

    // macOS treats FSKit mounts as removable/network volumes; LaunchServices refuses
    // `NSWorkspace.open` until the sandboxed app reads the mount directory first so
    // TCC can prompt the user for volume access.
    func openInFinder(_ path: String) {
        let url = URL(fileURLWithPath: path)
        DispatchQueue.global(qos: .userInitiated).async {
            let allowed = (try? FileManager.default.contentsOfDirectory(atPath: path)) != nil
            Task { @MainActor in
                if allowed {
                    NSWorkspace.shared.open(url)
                } else {
                    self.statusMessage = "Allow CladeFS in Privacy & Security → Files & Folders, then click Open again."
                }
            }
        }
    }

    func unmount(_ mount: ActiveMount) async {
        let url = URL(fileURLWithPath: mount.mountPoint)
        do {
            try NSWorkspace.shared.unmountAndEjectDevice(at: url)
            statusMessage = "Unmounted \(mount.displayName)."
        } catch {
            statusMessage = "Unmount failed: \(error.localizedDescription)"
        }
        activeMounts = listActiveCladefsMounts()
    }
}

struct MenuBarContentView: View {
    @ObservedObject var model: CladeFSModel

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            // Header
            HStack(spacing: 10) {
                Image(nsImage: NSApp.applicationIconImage)
                    .resizable()
                    .interpolation(.high)
                    .frame(width: 32, height: 32)
                VStack(alignment: .leading, spacing: 1) {
                    Text("CladeFS")
                        .font(.headline)
                    HStack(spacing: 5) {
                        Circle()
                            .fill(model.extensionEnabled ? Color.green : Color.orange)
                            .frame(width: 7, height: 7)
                        Text(model.extensionEnabled ? "FSKit Ready" : "Extension Disabled")
                            .font(.caption)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                Button {
                    Task { await model.refreshAll() }
                } label: {
                    Image(systemName: "arrow.clockwise")
                }
                .buttonStyle(.borderless)
                .help("Refresh status and mounts")
            }

            if !model.extensionEnabled {
                HStack {
                    Text(model.statusMessage)
                        .font(.caption)
                        .foregroundStyle(.secondary)
                    Spacer()
                    Button("Enable…") {
                        model.openExtensionSettings()
                    }
                    .controlSize(.small)
                }
                .padding(8)
                .background(.quaternary.opacity(0.6), in: RoundedRectangle(cornerRadius: 8))
            }

            Divider()

            // Active Mounts
            VStack(alignment: .leading, spacing: 6) {
                Text("ACTIVE MOUNTS")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.secondary)
                if model.activeMounts.isEmpty {
                    Text("No active cladefs mounts")
                        .font(.caption)
                        .foregroundStyle(.tertiary)
                        .padding(.vertical, 2)
                } else {
                    ForEach(model.activeMounts) { mnt in
                        HStack(spacing: 8) {
                            Image(systemName: "externaldrive.fill")
                                .foregroundStyle(.orange)
                            VStack(alignment: .leading, spacing: 1) {
                                Text(mnt.displayName)
                                    .font(.callout.weight(.medium))
                                    .lineLimit(1)
                                Text(mnt.mountPoint)
                                    .font(.caption2.monospaced())
                                    .foregroundStyle(.secondary)
                                    .lineLimit(1)
                            }
                            Spacer()
                            Button {
                                model.openInFinder(mnt.mountPoint)
                            } label: {
                                Image(systemName: "folder")
                            }
                            .buttonStyle(.borderless)
                            .help("Reveal in Finder")

                            Button {
                                Task { await model.unmount(mnt) }
                            } label: {
                                Image(systemName: "eject.fill")
                            }
                            .buttonStyle(.borderless)
                            .help("Unmount")
                        }
                        .padding(.vertical, 3)
                    }
                }
            }

            Divider()

            // Quick Mount
            VStack(alignment: .leading, spacing: 8) {
                Text("MOUNT IMAGE OR CELL")
                    .font(.caption2.weight(.semibold))
                    .foregroundStyle(.secondary)
                HStack(spacing: 6) {
                    TextField("/path/to/disk.ext4 or cladefs://…", text: $model.targetText)
                        .textFieldStyle(.roundedBorder)
                        .controlSize(.small)
                    Button("Browse…") {
                        model.pickImageOrCellDir()
                    }
                    .controlSize(.small)
                }
                HStack {
                    Toggle("Read-only", isOn: $model.readOnly)
                        .toggleStyle(.checkbox)
                        .controlSize(.small)
                    Spacer()
                    Button("Mount") {
                        Task { await model.mountCurrentTarget() }
                    }
                    .buttonStyle(.borderedProminent)
                    .controlSize(.small)
                    .disabled(model.targetText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
                }
                if model.extensionEnabled && !model.statusMessage.isEmpty && model.statusMessage != "FSKit extension is enabled and ready." {
                    Text(model.statusMessage)
                        .font(.caption2)
                        .foregroundStyle(.secondary)
                        .lineLimit(2)
                }
            }

            Divider()

            // Footer: Launch at Login + Quit
            HStack {
                Toggle("Launch at Login", isOn: Binding(
                    get: { model.launchAtLogin },
                    set: { model.setLaunchAtLogin($0) }
                ))
                .toggleStyle(.checkbox)
                .controlSize(.small)

                if let note = model.loginItemStatusNote {
                    Button(note) {
                        model.openLoginItemsSettings()
                    }
                    .buttonStyle(.link)
                    .font(.caption2)
                }

                Spacer()

                Button("Quit") {
                    NSApp.terminate(nil)
                }
                .keyboardShortcut("q")
                .buttonStyle(.borderless)
                .foregroundStyle(.secondary)
            }
        }
        .padding(14)
        .task {
            await model.refreshAll()
        }
    }
}
