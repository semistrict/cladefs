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

/// Resolves the invoking user's real home directory even when the app runs inside an App Sandbox
/// container (where `NSHomeDirectory()` points into `~/Library/Containers/.../Data`).
private func realUserHomeDirectory() -> URL {
    if let pw = getpwuid(getuid()), let dir = pw.pointee.pw_dir {
        let path = String(cString: dir)
        if !path.isEmpty {
            return URL(fileURLWithPath: path, isDirectory: true)
        }
    }
    return FileManager.default.homeDirectoryForCurrentUser
}

/// Probes whether a Unix domain socket is actively accepting connections (returns `false` for
/// missing or stale socket files).
private func isUnixSocketListening(_ path: String) -> Bool {
    let fd = socket(AF_UNIX, SOCK_STREAM, 0)
    guard fd >= 0 else { return false }
    defer { close(fd) }

    var addr = sockaddr_un()
    addr.sun_family = sa_family_t(AF_UNIX)
    let pathBytes = Array(path.utf8)
    let maxLen = MemoryLayout.size(ofValue: addr.sun_path) - 1
    guard pathBytes.count <= maxLen else { return false }

    withUnsafeMutablePointer(to: &addr.sun_path) { ptr in
        ptr.withMemoryRebound(to: UInt8.self, capacity: maxLen + 1) { dst in
            for (i, b) in pathBytes.enumerated() {
                dst[i] = b
            }
            dst[pathBytes.count] = 0
        }
    }

    let addrLen = socklen_t(MemoryLayout<sockaddr_un>.size)
    let rc = withUnsafePointer(to: &addr) { ptr in
        ptr.withMemoryRebound(to: sockaddr.self, capacity: 1) { sa in
            connect(fd, sa, addrLen)
        }
    }
    return rc == 0
}

private func escapeTomlString(_ value: String) -> String {
    value
        .replacingOccurrences(of: "\\", with: "\\\\")
        .replacingOccurrences(of: "\"", with: "\\\"")
}

/// Generates `~/.cladefs/cladefsd.toml` (and copies `secrets/cladefsd.env` + master key if
/// present) from a source config directory (e.g. `~/.hotbed/machined/cladefs`), configured with
/// macOS-appropriate 8 GiB disk headroom and short socket paths under `~/.cladefs/`.
private func bootstrapDaemonConfig(from sourceDir: URL) throws {
    let fm = FileManager.default
    let home = realUserHomeDirectory()
    let dstDir = home.appendingPathComponent(".cladefs", isDirectory: true)
    let dstSecrets = dstDir.appendingPathComponent("secrets", isDirectory: true)
    try fm.createDirectory(at: dstDir, withIntermediateDirectories: true, attributes: [.posixPermissions: 0o700])
    try fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: dstDir.path)
    for sub in ["disk", "ephemeral", "tenants", "secrets"] {
        let subURL = dstDir.appendingPathComponent(sub, isDirectory: true)
        try fm.createDirectory(
            at: subURL,
            withIntermediateDirectories: true,
            attributes: [.posixPermissions: 0o700]
        )
        try fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: subURL.path)
    }

    var bucketURL: String?
    var kmsURL: String?
    var masterKeyFile: String?
    var token: UInt64 = 1

    let srcEnv = sourceDir.appendingPathComponent("secrets/cladefsd.env")
    if fm.fileExists(atPath: srcEnv.path) {
        let envText = try String(contentsOf: srcEnv, encoding: .utf8)
        for rawLine in envText.split(whereSeparator: \.isNewline) {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            if line.isEmpty || line.hasPrefix("#") { continue }
            if let eq = line.firstIndex(of: "=") {
                let k = line[..<eq].trimmingCharacters(in: .whitespaces)
                let v = line[line.index(after: eq)...]
                    .trimmingCharacters(in: .whitespaces)
                    .trimmingCharacters(in: CharacterSet(charactersIn: "\"'"))
                if k == "CLADEFSD_BUCKET" && !v.isEmpty {
                    bucketURL = v
                } else if k == "CLADEFSD_TOKEN", let parsed = UInt64(v), parsed > 0 {
                    token = parsed
                }
            }
        }
        let dstEnv = dstSecrets.appendingPathComponent("cladefsd.env")
        if fm.fileExists(atPath: dstEnv.path) {
            try fm.removeItem(at: dstEnv)
        }
        try envText.write(to: dstEnv, atomically: true, encoding: .utf8)
        try fm.setAttributes([.posixPermissions: 0o600], ofItemAtPath: dstEnv.path)
    }

    let srcToml = sourceDir.appendingPathComponent("cladefsd.toml")
    if fm.fileExists(atPath: srcToml.path) {
        let tomlText = try String(contentsOf: srcToml, encoding: .utf8)
        var section = ""
        for rawLine in tomlText.split(whereSeparator: \.isNewline) {
            let line = rawLine.trimmingCharacters(in: .whitespaces)
            if line.isEmpty || line.hasPrefix("#") { continue }
            if line.hasPrefix("[") && line.hasSuffix("]") {
                section = String(line.dropFirst().dropLast()).trimmingCharacters(in: .whitespaces)
                continue
            }
            if let eq = line.firstIndex(of: "=") {
                let k = line[..<eq].trimmingCharacters(in: .whitespaces)
                let v = line[line.index(after: eq)...]
                    .trimmingCharacters(in: .whitespaces)
                    .trimmingCharacters(in: CharacterSet(charactersIn: "\"'"))
                switch (section, k) {
                case ("bucket", "url") where !v.isEmpty:
                    bucketURL = v
                case ("kms", "url") where !v.isEmpty:
                    kmsURL = v
                case ("kms", "master_key_file") where !v.isEmpty:
                    masterKeyFile = v
                case ("daemon", "token"):
                    if let parsed = UInt64(v), parsed > 0 { token = parsed }
                default:
                    break
                }
            }
        }
    }

    guard let bucket = bucketURL, !bucket.isEmpty else {
        throw NSError(
            domain: NSPOSIXErrorDomain,
            code: Int(EINVAL),
            userInfo: [NSLocalizedDescriptionKey: "Selected folder has no [bucket].url in cladefsd.toml or CLADEFSD_BUCKET in secrets/cladefsd.env"]
        )
    }

    // Copy master key into ~/.cladefs/secrets/ if readable so the daemon stays self-contained.
    var resolvedMasterKey = masterKeyFile
    if let mkPath = masterKeyFile {
        let mkURL = URL(fileURLWithPath: mkPath)
        let relURL = sourceDir.appendingPathComponent("secrets").appendingPathComponent(mkURL.lastPathComponent)
        let srcKey = fm.fileExists(atPath: relURL.path) ? relURL : mkURL
        if fm.fileExists(atPath: srcKey.path), let keyData = try? Data(contentsOf: srcKey) {
            let dstKey = dstSecrets.appendingPathComponent(srcKey.lastPathComponent)
            try keyData.write(to: dstKey, options: .atomic)
            try fm.setAttributes([.posixPermissions: 0o400], ofItemAtPath: dstKey.path)
            resolvedMasterKey = dstKey.path
        }
    }

    var lines: [String] = [
        "# Managed by CladeFS.app for the bundled cladefsd LaunchAgent.",
        "",
        "[daemon]",
        "token = \(token)",
        "vm_socket = \"\(escapeTomlString(dstDir.appendingPathComponent("vm.sock").path))\"",
        "control_socket = \"\(escapeTomlString(dstDir.appendingPathComponent("cladefsd.sock").path))\"",
        "tenants_dir = \"\(escapeTomlString(dstDir.appendingPathComponent("tenants").path))\"",
        "",
        "[bucket]",
        "url = \"\(escapeTomlString(bucket))\"",
    ]
    if kmsURL != nil || resolvedMasterKey != nil {
        lines.append("")
        lines.append("[kms]")
        if let url = kmsURL {
            lines.append("url = \"\(escapeTomlString(url))\"")
        }
        if let mk = resolvedMasterKey {
            lines.append("master_key_file = \"\(escapeTomlString(mk))\"")
        }
    }
    lines.append(contentsOf: [
        "",
        "[disk]",
        "headroom = \"8GiB\"",
        "cache_cap = \"16GiB\"",
        "ephemeral_journal = \"\(escapeTomlString(dstDir.appendingPathComponent("ephemeral").path))\"",
        "",
        "[[disks]]",
        "path = \"\(escapeTomlString(dstDir.appendingPathComponent("disk").path))\"",
        "",
    ])

    let dstToml = dstDir.appendingPathComponent("cladefsd.toml")
    try lines.joined(separator: "\n").write(to: dstToml, atomically: true, encoding: .utf8)
    try fm.setAttributes([.posixPermissions: 0o600], ofItemAtPath: dstToml.path)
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
    @Published var daemonEnabled: Bool = false
    @Published var daemonRunning: Bool = false
    @Published var daemonConfigured: Bool = false
    @Published var daemonStatusNote: String?

    static let extensionBundleID = "com.semistrict.cladefs.filesystem"
    static let daemonPlistName = "com.semistrict.cladefs.daemon.plist"
    private static let autoLoginAttemptedKey = "cladefs.didAutoRegisterLoginItem.v2"
    private static let autoDaemonAttemptedKey = "cladefs.didAutoRegisterDaemonAgent.v1"

    private var daemonAgent: SMAppService {
        SMAppService.agent(plistName: Self.daemonPlistName)
    }

    private var daemonDirURL: URL {
        realUserHomeDirectory().appendingPathComponent(".cladefs", isDirectory: true)
    }

    private var daemonConfigURL: URL {
        daemonDirURL.appendingPathComponent("cladefsd.toml")
    }

    private var daemonSocketPath: String {
        daemonDirURL.appendingPathComponent("cladefsd.sock").path
    }

    private var daemonLogURL: URL {
        realUserHomeDirectory().appendingPathComponent("Library/Logs/CladeFS/cladefsd.log")
    }

    init() {
        ensureLaunchAtLoginOnFirstRun()
        ensureDaemonAgentOnFirstRun()
        Task {
            await refreshAll()
        }
    }

    private func ensureDaemonAgentOnFirstRun() {
        let fm = FileManager.default
        // Auto-bootstrap ~/.cladefs/ from Hotbed's local cladefs config if present on first run.
        if !fm.fileExists(atPath: daemonConfigURL.path) {
            let hotbedCfgDir = realUserHomeDirectory().appendingPathComponent(".hotbed/machined/cladefs", isDirectory: true)
            if fm.fileExists(atPath: hotbedCfgDir.appendingPathComponent("cladefsd.toml").path) {
                do {
                    try bootstrapDaemonConfig(from: hotbedCfgDir)
                } catch {
                    daemonStatusNote = error.localizedDescription
                }
            }
        }
        let service = daemonAgent
        if !UserDefaults.standard.bool(forKey: Self.autoDaemonAttemptedKey) {
            if service.status == .notRegistered || service.status == .notFound {
                do {
                    try service.register()
                    UserDefaults.standard.set(true, forKey: Self.autoDaemonAttemptedKey)
                } catch {
                    daemonStatusNote = error.localizedDescription
                }
            } else {
                UserDefaults.standard.set(true, forKey: Self.autoDaemonAttemptedKey)
            }
        }
        syncDaemonStatus()
    }

    func syncDaemonStatus() {
        let fm = FileManager.default
        let fallbackCfg = realUserHomeDirectory().appendingPathComponent(".config/cladefs/cladefsd.toml")
        daemonConfigured = fm.fileExists(atPath: daemonConfigURL.path) || fm.fileExists(atPath: fallbackCfg.path)
        daemonRunning = isUnixSocketListening(daemonSocketPath)
        switch daemonAgent.status {
        case .enabled:
            daemonEnabled = true
            daemonStatusNote = nil
        case .requiresApproval:
            daemonEnabled = true
            daemonStatusNote = "Approve in Login Items"
        case .notRegistered, .notFound:
            daemonEnabled = false
            daemonStatusNote = nil
        @unknown default:
            daemonEnabled = false
            daemonStatusNote = nil
        }
    }

    func setDaemonEnabled(_ enabled: Bool) {
        let service = daemonAgent
        do {
            if enabled {
                try service.register()
            } else {
                try service.unregister()
            }
            daemonStatusNote = nil
        } catch {
            daemonStatusNote = error.localizedDescription
        }
        syncDaemonStatus()
    }

    func restartDaemon() async {
        let service = daemonAgent
        do {
            if service.status == .enabled {
                try? await service.unregister()
            }
            try service.register()
            daemonStatusNote = nil
        } catch {
            daemonStatusNote = error.localizedDescription
        }
        try? await Task.sleep(for: .milliseconds(700))
        syncDaemonStatus()
    }

    func configureDaemonFromFolder() {
        NSApp.activate(ignoringOtherApps: true)
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.prompt = "Configure"
        panel.message = "Choose a cladefs config folder containing cladefsd.toml (and optional secrets/cladefsd.env)"
        if panel.runModal() == .OK, let url = panel.url {
            do {
                try bootstrapDaemonConfig(from: url)
                statusMessage = "Configured cladefsd daemon; starting LaunchAgent..."
                Task {
                    await restartDaemon()
                }
            } catch {
                daemonStatusNote = error.localizedDescription
                statusMessage = "Daemon config failed: \(error.localizedDescription)"
            }
        }
    }

    func openDaemonLog() {
        let fm = FileManager.default
        if fm.fileExists(atPath: daemonLogURL.path) {
            NSWorkspace.shared.open(daemonLogURL)
        } else {
            NSWorkspace.shared.open(daemonDirURL)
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
        syncDaemonStatus()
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

            // Bundled cladefsd LaunchAgent status
            HStack(spacing: 8) {
                Circle()
                    .fill(model.daemonRunning ? Color.green : (model.daemonConfigured ? Color.orange : Color.secondary))
                    .frame(width: 7, height: 7)
                VStack(alignment: .leading, spacing: 1) {
                    Text(model.daemonRunning
                         ? "cladefsd Running"
                         : (model.daemonConfigured ? "cladefsd Stopped" : "cladefsd Not Configured"))
                        .font(.caption.weight(.medium))
                    if let note = model.daemonStatusNote {
                        Button(note) {
                            model.openLoginItemsSettings()
                        }
                        .buttonStyle(.link)
                        .font(.caption2)
                    } else if model.daemonRunning {
                        Text("Shared RAM + NVMe cache active")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                Button(model.daemonConfigured ? "Restart" : "Configure…") {
                    if model.daemonConfigured {
                        Task { await model.restartDaemon() }
                    } else {
                        model.configureDaemonFromFolder()
                    }
                }
                .controlSize(.small)
                Button {
                    model.openDaemonLog()
                } label: {
                    Image(systemName: "doc.text")
                }
                .buttonStyle(.borderless)
                .help("Open cladefsd log")
            }
            .padding(8)
            .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 8))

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

            // Footer: Launch at Login + Daemon at Login + Quit
            VStack(alignment: .leading, spacing: 6) {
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
                HStack {
                    Toggle("Run cladefsd LaunchAgent", isOn: Binding(
                        get: { model.daemonEnabled },
                        set: { model.setDaemonEnabled($0) }
                    ))
                    .toggleStyle(.checkbox)
                    .controlSize(.small)
                    Spacer()
                    Button("Config…") {
                        model.configureDaemonFromFolder()
                    }
                    .buttonStyle(.borderless)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                }
            }
        }
        .padding(14)
        .task {
            await model.refreshAll()
        }
    }
}
