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

/// Resolves the invoking user's real home directory (`~/.cladefs` lives here).
private func realUserHomeDirectory() -> URL {
    if let pw = getpwuid(getuid()), let dir = pw.pointee.pw_dir {
        let path = String(cString: dir)
        if !path.isEmpty {
            return URL(fileURLWithPath: path, isDirectory: true)
        }
    }
    return FileManager.default.homeDirectoryForCurrentUser
}

/// Returns the shared App Group container directory (`~/Library/Group Containers/<TeamID>.cladefs`)
/// where the in-process `cladefsd` binds its Unix sockets (`c.sock`, `v.sock`, `t/`) so the App
/// Sandboxed `CladeFSExtension.appex` can `connect()` natively without TCC errors.
private func daemonSocketDirectory() -> URL {
    let groupID = (Bundle.main.object(forInfoDictionaryKey: "CladeFSAppGroup") as? String)?
        .trimmingCharacters(in: .whitespacesAndNewlines)
    let resolvedGroup = (groupID?.isEmpty == false) ? groupID! : "D9G32AG3E5.cladefs"
    if let container = FileManager.default.containerURL(forSecurityApplicationGroupIdentifier: resolvedGroup) {
        return container
    }
    return realUserHomeDirectory()
        .appendingPathComponent("Library/Group Containers", isDirectory: true)
        .appendingPathComponent(resolvedGroup, isDirectory: true)
}

private func withOptionalCString<R>(_ value: String?, _ body: (UnsafePointer<CChar>?) -> R) -> R {
    guard let value, !value.isEmpty else {
        return body(nil)
    }
    return value.withCString { body($0) }
}

/// Locates `unkernel.wasm` and `cladefs-lisafsd` bundled inside the embedded FSKit extension (or
/// host app resources) so `CladeFS.app` can format & grow newly created XFS cells in-process.
private func locateBundledUnkernelArtifacts() throws -> (kernel: String, lisafsd: String, cache: String) {
    let appexURL = Bundle.main.bundleURL
        .appendingPathComponent("Contents/Extensions/CladeFSExtension.appex", isDirectory: true)
    let candidates: [Bundle] = [Bundle(url: appexURL), Bundle.main].compactMap { $0 }
    var kernelPath: String?
    var lisafsdPath: String?
    for b in candidates {
        if kernelPath == nil, let p = b.path(forResource: "unkernel", ofType: "wasm") {
            kernelPath = p
        }
        if lisafsdPath == nil, let p = b.path(forResource: "cladefs-lisafsd", ofType: nil) {
            lisafsdPath = p
        }
    }
    guard let kernel = kernelPath, let lisafsd = lisafsdPath else {
        throw NSError(
            domain: NSPOSIXErrorDomain,
            code: Int(ENOENT),
            userInfo: [NSLocalizedDescriptionKey: "Missing bundled unkernel.wasm or cladefs-lisafsd in CladeFS.app"]
        )
    }
    let cacheDir = realUserHomeDirectory()
        .appendingPathComponent("Library/Caches/com.semistrict.cladefs", isDirectory: true)
    try FileManager.default.createDirectory(at: cacheDir, withIntermediateDirectories: true)
    let cachePath = cacheDir.appendingPathComponent("unkernel.wasm.v8cache").path
    return (kernel, lisafsd, cachePath)
}

/// Manages the lifetime of the in-process `CladefsDaemon` C handle with fine-grained reference
/// counting (`NSCondition`) so long-running `start()` and `createXfsCell()` calls run unlocked
/// off the main thread while `status()` and `hasEverBooted` stay non-blocking and `stop()` waits
/// for every in-flight operation before draining and freeing the handle.
final class DaemonController: @unchecked Sendable {
    private let cond = NSCondition()
    private var handle: OpaquePointer?
    private var inFlight: Int = 0
    private var starting: Bool = false
    private var stopping: Bool = false
    private var everBooted: Bool = false

    struct Snapshot: Sendable {
        let running: Bool
        let bucketURL: String
        let partCacheBytes: UInt64
    }

    var hasEverBooted: Bool {
        cond.lock()
        defer { cond.unlock() }
        return everBooted
    }

    private func borrowHandle() -> OpaquePointer? {
        cond.lock()
        defer { cond.unlock() }
        guard !stopping, let h = handle else { return nil }
        inFlight += 1
        return h
    }

    private func releaseHandle() {
        cond.lock()
        inFlight -= 1
        if inFlight == 0 {
            cond.broadcast()
        }
        cond.unlock()
    }

    func start(configDir: String, socketDir: String, logPath: String) -> Result<Snapshot, NSError> {
        cond.lock()
        if let existing = handle, !stopping {
            inFlight += 1
            cond.unlock()
            defer { releaseHandle() }
            return .success(readStatus(existing))
        }
        if starting || stopping {
            cond.unlock()
            return .failure(NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(EBUSY),
                userInfo: [NSLocalizedDescriptionKey: "CladeFS service is transitioning state"]
            ))
        }
        starting = true
        cond.unlock()

        var errBuf = [CChar](repeating: 0, count: 1024)
        let started = configDir.withCString { cfgPtr in
            socketDir.withCString { sockPtr in
                logPath.withCString { logPtr in
                    cladefs_daemon_start(cfgPtr, sockPtr, logPtr, &errBuf, errBuf.count)
                }
            }
        }

        guard let started else {
            cond.lock()
            starting = false
            cond.broadcast()
            cond.unlock()
            let msg = String(cString: errBuf)
            return .failure(NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(EIO),
                userInfo: [NSLocalizedDescriptionKey: msg.isEmpty ? "Failed to start cladefsd" : msg]
            ))
        }

        cond.lock()
        if stopping {
            // App quit while daemon was booting: drain immediately without publishing the handle.
            starting = false
            cond.broadcast()
            cond.unlock()
            var stopErr = [CChar](repeating: 0, count: 512)
            _ = cladefs_daemon_stop(started, 5, &stopErr, stopErr.count)
            return .failure(NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(ECANCELED),
                userInfo: [NSLocalizedDescriptionKey: "CladeFS service stopped during startup"]
            ))
        }
        handle = started
        everBooted = true
        starting = false
        inFlight += 1
        cond.broadcast()
        cond.unlock()

        defer { releaseHandle() }
        return .success(readStatus(started))
    }

    func status() -> Snapshot? {
        guard let h = borrowHandle() else { return nil }
        defer { releaseHandle() }
        return readStatus(h)
    }

    func createXfsCell(
        capacityBytes: UInt64,
        kernelPath: String,
        lisafsdPath: String,
        wasmCachePath: String
    ) -> Result<String, NSError> {
        guard let h = borrowHandle() else {
            return .failure(NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(ENOTCONN),
                userInfo: [NSLocalizedDescriptionKey: "CladeFS service is not running"]
            ))
        }
        defer { releaseHandle() }

        var cellBuf = [CChar](repeating: 0, count: 128)
        var errBuf = [CChar](repeating: 0, count: 1024)
        let rc: Int32 = kernelPath.withCString { kPtr in
            lisafsdPath.withCString { lPtr in
                wasmCachePath.withCString { cPtr in
                    cladefs_daemon_create_xfs_cell(
                        h,
                        0,
                        capacityBytes,
                        kPtr,
                        lPtr,
                        cPtr,
                        &cellBuf,
                        cellBuf.count,
                        &errBuf,
                        errBuf.count
                    )
                }
            }
        }
        if rc != 0 {
            let msg = String(cString: errBuf)
            return .failure(NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(rc),
                userInfo: [NSLocalizedDescriptionKey: msg.isEmpty ? "Failed to create XFS cell" : msg]
            ))
        }
        return .success(String(cString: cellBuf))
    }

    @discardableResult
    func stop(timeoutSecs: UInt64 = 10) -> Result<Void, NSError> {
        cond.lock()
        stopping = true
        while inFlight > 0 || starting {
            cond.wait()
        }
        let h = handle
        handle = nil
        cond.unlock()

        guard let h else { return .success(()) }
        var errBuf = [CChar](repeating: 0, count: 512)
        let rc = cladefs_daemon_stop(h, timeoutSecs, &errBuf, errBuf.count)
        if rc != 0 {
            let msg = String(cString: errBuf)
            return .failure(NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(rc),
                userInfo: [NSLocalizedDescriptionKey: msg.isEmpty ? "CladeFS daemon did not drain cleanly" : msg]
            ))
        }
        return .success(())
    }

    private func readStatus(_ h: OpaquePointer) -> Snapshot {
        var st = CladefsDaemonStatus(serving: false, part_cache_bytes: 0)
        var bucketBuf = [CChar](repeating: 0, count: 512)
        _ = cladefs_daemon_status(h, &st, &bucketBuf, bucketBuf.count)
        return Snapshot(
            running: st.serving,
            bucketURL: String(cString: bucketBuf),
            partCacheBytes: st.part_cache_bytes
        )
    }
}

final class CladeFSAppDelegate: NSObject, NSApplicationDelegate {
    func applicationDidFinishLaunching(_ notification: Notification) {
        Task { @MainActor in
            CladeFSModel.shared.startServiceOnLaunch()
        }
    }

    func applicationWillTerminate(_ notification: Notification) {
        // Drain open cells and flush WAL cleanly before exiting (Docker Desktop / OrbStack model).
        CladeFSModel.shared.stopServiceSync()
    }
}

@main
struct CladeFSApp: App {
    @NSApplicationDelegateAdaptor(CladeFSAppDelegate.self) private var appDelegate
    @StateObject private var model = CladeFSModel.shared

    var body: some Scene {
        MenuBarExtra {
            MenuBarContentView(model: model)
                .frame(width: 350)
        } label: {
            Image(nsImage: makeMenuBarIcon())
                .accessibilityLabel("CladeFS")
        }
        .menuBarExtraStyle(.window)
    }
}

enum ServiceState: Equatable {
    case notConfigured
    case starting
    case running(bucketURL: String, partCacheBytes: UInt64)
    case failed(String)
}

@MainActor
final class CladeFSModel: ObservableObject {
    static let shared = CladeFSModel()

    @Published var extensionEnabled: Bool = false
    @Published var extensionFound: Bool = false
    @Published var statusMessage: String = "Checking FSKit extension..."
    @Published var targetText: String = ""
    @Published var readOnly: Bool = false
    @Published var activeMounts: [ActiveMount] = []
    @Published var launchAtLogin: Bool = false
    @Published var loginItemStatusNote: String?
    @Published var serviceState: ServiceState = .notConfigured

    static let extensionBundleID = "com.semistrict.cladefs.filesystem"
    private static let autoLoginAttemptedKey = "cladefs.didAutoRegisterLoginItem.v2"

    private let daemonController = DaemonController()
    private var configWindow: NSWindow?
    private var newCellWindow: NSWindow?

    var configDirURL: URL {
        realUserHomeDirectory().appendingPathComponent(".cladefs", isDirectory: true)
    }

    var configFileURL: URL {
        configDirURL.appendingPathComponent("cladefsd.toml")
    }

    var socketDirURL: URL {
        daemonSocketDirectory()
    }

    var daemonLogURL: URL {
        realUserHomeDirectory().appendingPathComponent("Library/Logs/CladeFS/cladefsd.log")
    }

    private init() {
        ensureLaunchAtLoginOnFirstRun()
        Task {
            await refreshAll()
        }
    }

    func startServiceOnLaunch() {
        guard FileManager.default.fileExists(atPath: configFileURL.path) else {
            serviceState = .notConfigured
            return
        }
        if case .running = serviceState { return }
        if case .starting = serviceState { return }

        serviceState = .starting
        let cfgDir = configDirURL.path
        let sockDir = socketDirURL.path
        let logPath = daemonLogURL.path
        let controller = daemonController

        DispatchQueue.global(qos: .userInitiated).async {
            let result = controller.start(configDir: cfgDir, socketDir: sockDir, logPath: logPath)
            Task { @MainActor in
                switch result {
                case .success(let snap):
                    self.serviceState = .running(
                        bucketURL: snap.bucketURL,
                        partCacheBytes: snap.partCacheBytes
                    )
                case .failure(let err):
                    self.serviceState = .failed(err.localizedDescription)
                }
            }
        }
    }

    nonisolated func stopServiceSync() {
        if case .failure(let err) = daemonController.stop(timeoutSecs: 10) {
            fputs("CladeFS: daemon drain warning on exit: \(err.localizedDescription)\n", stderr)
        }
    }

    func syncServiceStatus() {
        if let snap = daemonController.status() {
            if snap.running {
                serviceState = .running(
                    bucketURL: snap.bucketURL,
                    partCacheBytes: snap.partCacheBytes
                )
            } else {
                serviceState = .failed("CladeFS service stopped serving.")
            }
            return
        }
        if case .starting = serviceState { return }
        if case .failed = serviceState { return }
        serviceState = FileManager.default.fileExists(atPath: configFileURL.path)
            ? .failed("CladeFS service is not running.")
            : .notConfigured
    }

    /// Saves `~/.cladefs/cladefsd.toml` + `0600` `~/.cladefs/secrets/cladefsd.env` in-process,
    /// then either boots immediately (if not yet booted) or cleanly drains & relaunches
    /// `CladeFS.app` so the single-daemon memory governor starts fresh with the new config.
    func saveConfigAndApply(
        bucketURL: String,
        endpointURL: String,
        region: String,
        accessKeyID: String,
        secretAccessKey: String,
        kmsURL: String,
        masterKeyFile: String
    ) throws {
        let cfgDir = configDirURL.path
        let sockDir = socketDirURL.path
        var errBuf = [CChar](repeating: 0, count: 1024)
        let rc: Int32 = cfgDir.withCString { cfgPtr in
            sockDir.withCString { sockPtr in
                bucketURL.withCString { bucketPtr in
                    withOptionalCString(endpointURL) { endpointPtr in
                        withOptionalCString(region) { regionPtr in
                            withOptionalCString(accessKeyID) { akPtr in
                                withOptionalCString(secretAccessKey) { skPtr in
                                    withOptionalCString(kmsURL) { kmsPtr in
                                        withOptionalCString(masterKeyFile) { mkPtr in
                                            var params = CladefsDaemonSaveConfig(
                                                bucket_url: bucketPtr,
                                                endpoint_url: endpointPtr,
                                                region: regionPtr,
                                                access_key_id: akPtr,
                                                secret_access_key: skPtr,
                                                kms_url: kmsPtr,
                                                master_key_file: mkPtr
                                            )
                                            return cladefs_daemon_save_config(
                                                cfgPtr,
                                                sockPtr,
                                                &params,
                                                &errBuf,
                                                errBuf.count
                                            )
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        guard rc == 0 else {
            let msg = String(cString: errBuf)
            throw NSError(
                domain: NSPOSIXErrorDomain,
                code: Int(rc),
                userInfo: [NSLocalizedDescriptionKey: msg.isEmpty ? "Failed to save configuration" : msg]
            )
        }
        applyConfigChange()
    }

    func importConfigFolder() {
        NSApp.activate(ignoringOtherApps: true)
        let panel = NSOpenPanel()
        panel.canChooseFiles = false
        panel.canChooseDirectories = true
        panel.allowsMultipleSelection = false
        panel.prompt = "Import"
        panel.message = "Choose an existing cladefs config folder containing cladefsd.toml (and optional secrets/)"
        if panel.runModal() == .OK, let url = panel.url {
            let srcPath = url.path
            let dstPath = configDirURL.path
            let sockPath = socketDirURL.path
            var errBuf = [CChar](repeating: 0, count: 1024)
            let rc: Int32 = srcPath.withCString { srcPtr in
                dstPath.withCString { dstPtr in
                    sockPath.withCString { sockPtr in
                        cladefs_daemon_import_config(srcPtr, dstPtr, sockPtr, &errBuf, errBuf.count)
                    }
                }
            }
            if rc == 0 {
                statusMessage = "Imported configuration into ~/.cladefs."
                applyConfigChange()
            } else {
                let msg = String(cString: errBuf)
                serviceState = .failed(msg.isEmpty ? "Config import failed" : msg)
                statusMessage = "Import failed: \(msg)"
            }
        }
    }

    private func applyConfigChange() {
        if daemonController.hasEverBooted {
            restartApp()
        } else {
            startServiceOnLaunch()
        }
    }

    /// Cleanly drains the in-process daemon, waits for this process to exit, and relaunches
    /// `CladeFS.app` so `cladefsd`'s single process-wide memory governor starts fresh without ever
    /// overlapping locks, disks, or sockets with the exiting process.
    func restartApp() {
        let bundlePath = Bundle.main.bundleURL.path
        let pid = ProcessInfo.processInfo.processIdentifier
        let controller = daemonController
        serviceState = .starting
        DispatchQueue.global(qos: .userInitiated).async {
            if case .failure(let err) = controller.stop(timeoutSecs: 10) {
                Task { @MainActor in
                    self.serviceState = .failed("Drain failed before restart: \(err.localizedDescription)")
                }
                return
            }
            let proc = Process()
            proc.executableURL = URL(fileURLWithPath: "/bin/sh")
            proc.arguments = [
                "-c",
                "while kill -0 \"$1\" 2>/dev/null; do sleep 0.05; done; exec /usr/bin/open -n \"$2\"",
                "cladefs-relaunch",
                String(pid),
                bundlePath,
            ]
            do {
                try proc.run()
            } catch {
                Task { @MainActor in
                    self.serviceState = .failed("Failed to relaunch CladeFS.app: \(error.localizedDescription)")
                }
                return
            }
            Task { @MainActor in
                NSApp.terminate(nil)
            }
        }
    }

    func openConfigureWindow() {
        NSApp.activate(ignoringOtherApps: true)
        if let existing = configWindow {
            existing.makeKeyAndOrderFront(nil)
            return
        }
        let view = ConfigureServiceView(model: self) { [weak self] in
            self?.configWindow?.close()
            self?.configWindow = nil
        }
        let hosting = NSHostingController(rootView: view)
        let win = NSWindow(contentViewController: hosting)
        win.title = "Configure CladeFS Service"
        win.styleMask = [.titled, .closable]
        win.isReleasedWhenClosed = false
        win.center()
        win.makeKeyAndOrderFront(nil)
        configWindow = win
    }

    func openNewXfsCellWindow() {
        NSApp.activate(ignoringOtherApps: true)
        if let existing = newCellWindow {
            existing.makeKeyAndOrderFront(nil)
            return
        }
        let view = CreateXfsCellView(model: self) { [weak self] in
            self?.newCellWindow?.close()
            self?.newCellWindow = nil
        }
        let hosting = NSHostingController(rootView: view)
        let win = NSWindow(contentViewController: hosting)
        win.title = "New XFS Cell"
        win.styleMask = [.titled, .closable]
        win.isReleasedWhenClosed = false
        win.center()
        win.makeKeyAndOrderFront(nil)
        newCellWindow = win
    }

    func createXfsCell(capacityBytes: UInt64, mountImmediately: Bool) async throws -> String {
        let artifacts = try locateBundledUnkernelArtifacts()
        let controller = daemonController
        let cellID: String = try await withCheckedThrowingContinuation { cont in
            DispatchQueue.global(qos: .userInitiated).async {
                let res = controller.createXfsCell(
                    capacityBytes: capacityBytes,
                    kernelPath: artifacts.kernel,
                    lisafsdPath: artifacts.lisafsd,
                    wasmCachePath: artifacts.cache
                )
                cont.resume(with: res)
            }
        }
        let cellURL = "cladefs://cell/\(cellID)"
        targetText = cellURL
        readOnly = false
        statusMessage = "Created XFS cell \(cellID)."
        syncServiceStatus()
        if mountImmediately {
            await mountTarget(cellURL, readOnly: false)
        }
        return cellID
    }

    func openConfigDir() {
        let fm = FileManager.default
        if !fm.fileExists(atPath: configDirURL.path) {
            do {
                try fm.createDirectory(at: configDirURL, withIntermediateDirectories: true)
            } catch {
                statusMessage = "Failed to create ~/.cladefs: \(error.localizedDescription)"
                return
            }
        }
        NSWorkspace.shared.open(configDirURL)
    }

    func openDaemonLog() {
        if FileManager.default.fileExists(atPath: daemonLogURL.path) {
            NSWorkspace.shared.open(daemonLogURL)
        } else {
            openConfigDir()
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
        switch SMAppService.mainApp.status {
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
        syncServiceStatus()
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
        await mountTarget(targetText, readOnly: readOnly)
    }

    func mountTarget(_ rawTarget: String, readOnly: Bool) async {
        let trimmed = rawTarget.trimmingCharacters(in: .whitespacesAndNewlines)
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

struct ConfigureServiceView: View {
    @ObservedObject var model: CladeFSModel
    let onDismiss: () -> Void

    @State private var bucketURL: String = ""
    @State private var endpointURL: String = ""
    @State private var region: String = ""
    @State private var accessKeyID: String = ""
    @State private var secretAccessKey: String = ""
    @State private var kmsURL: String = ""
    @State private var masterKeyFile: String = ""
    @State private var errorMessage: String?

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("CladeFS Service Configuration")
                .font(.headline)
            Text("Saved to ~/.cladefs/cladefsd.toml and ~/.cladefs/secrets/cladefsd.env (0600).")
                .font(.caption)
                .foregroundStyle(.secondary)

            Form {
                TextField("Bucket URL", text: $bucketURL, prompt: Text("s3://my-bucket"))
                TextField("Endpoint URL (optional)", text: $endpointURL, prompt: Text("https://… (R2 / S3-compatible)"))
                TextField("Region (optional)", text: $region, prompt: Text("auto or us-east-1"))
                TextField("Access Key ID (optional)", text: $accessKeyID, prompt: Text("Leave blank for AWS chain"))
                SecureField("Secret Access Key (optional)", text: $secretAccessKey)
                TextField("KMS URL (optional)", text: $kmsURL, prompt: Text("aws-kms://… or leave blank"))
                HStack {
                    TextField("Master Key File (optional)", text: $masterKeyFile)
                    Button("Browse…") {
                        let panel = NSOpenPanel()
                        panel.canChooseFiles = true
                        panel.canChooseDirectories = false
                        panel.allowsMultipleSelection = false
                        if panel.runModal() == .OK, let url = panel.url {
                            masterKeyFile = url.path
                        }
                    }
                }
            }
            .formStyle(.grouped)

            if let errorMessage {
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
            }

            HStack {
                Button("Import Folder…") {
                    onDismiss()
                    model.importConfigFolder()
                }
                Spacer()
                Button("Cancel") {
                    onDismiss()
                }
                .keyboardShortcut(.cancelAction)
                Button("Save & Start") {
                    do {
                        try model.saveConfigAndApply(
                            bucketURL: bucketURL,
                            endpointURL: endpointURL,
                            region: region,
                            accessKeyID: accessKeyID,
                            secretAccessKey: secretAccessKey,
                            kmsURL: kmsURL,
                            masterKeyFile: masterKeyFile
                        )
                        onDismiss()
                    } catch {
                        errorMessage = error.localizedDescription
                    }
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
                .disabled(bucketURL.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty)
            }
        }
        .padding(16)
        .frame(width: 460)
    }
}

struct CreateXfsCellView: View {
    @ObservedObject var model: CladeFSModel
    let onDismiss: () -> Void

    private static let presetSizesGiB: [Int] = [1, 4, 10, 32]
    @State private var selectedPresetGiB: Int = 4
    @State private var customSizeText: String = ""
    @State private var mountImmediately: Bool = true
    @State private var isCreating: Bool = false
    @State private var errorMessage: String?

    private var resolvedBytes: UInt64? {
        let custom = customSizeText.trimmingCharacters(in: .whitespacesAndNewlines)
        if !custom.isEmpty {
            guard let gib = Double(custom), gib.isFinite, gib >= 0.3, gib <= 64 else {
                return nil
            }
            let mib = UInt64((gib * 1024.0).rounded())
            return min(max(mib, 300), 64 * 1024) * 1024 * 1024
        }
        return UInt64(selectedPresetGiB) * 1024 * 1024 * 1024
    }

    var body: some View {
        VStack(alignment: .leading, spacing: 12) {
            Text("Create New XFS Cell")
                .font(.headline)
            Text("Allocates a persistent sparse disk cell in your CladeFS bucket and formats it with XFS v5.")
                .font(.caption)
                .foregroundStyle(.secondary)

            Form {
                Picker("Size", selection: $selectedPresetGiB) {
                    ForEach(Self.presetSizesGiB, id: \.self) { gib in
                        Text("\(gib) GiB").tag(gib)
                    }
                }
                .pickerStyle(.segmented)
                .disabled(!customSizeText.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty || isCreating)

                TextField("Custom size in GiB (optional, 0.3–64)", text: $customSizeText, prompt: Text("e.g. 16"))
                    .disabled(isCreating)

                Toggle("Mount immediately in Finder", isOn: $mountImmediately)
                    .disabled(isCreating)
            }
            .formStyle(.grouped)

            if let errorMessage {
                Text(errorMessage)
                    .font(.caption)
                    .foregroundStyle(.red)
            }

            HStack {
                if isCreating {
                    ProgressView()
                        .controlSize(.small)
                    Text("Formatting & growing XFS…")
                        .font(.caption)
                        .foregroundStyle(.secondary)
                }
                Spacer()
                Button("Cancel") {
                    onDismiss()
                }
                .keyboardShortcut(.cancelAction)
                .disabled(isCreating)

                Button(mountImmediately ? "Create & Mount" : "Create") {
                    guard let bytes = resolvedBytes else {
                        errorMessage = "Enter a valid size between 0.3 and 64 GiB."
                        return
                    }
                    errorMessage = nil
                    isCreating = true
                    Task {
                        do {
                            _ = try await model.createXfsCell(
                                capacityBytes: bytes,
                                mountImmediately: mountImmediately
                            )
                            isCreating = false
                            onDismiss()
                        } catch {
                            isCreating = false
                            errorMessage = error.localizedDescription
                        }
                    }
                }
                .buttonStyle(.borderedProminent)
                .keyboardShortcut(.defaultAction)
                .disabled(isCreating || resolvedBytes == nil)
            }
        }
        .padding(16)
        .frame(width: 420)
    }
}

struct MenuBarContentView: View {
    @ObservedObject var model: CladeFSModel

    private static let byteFormatter: ByteCountFormatter = {
        let f = ByteCountFormatter()
        f.countStyle = .file
        return f
    }()

    private var serviceDotColor: Color {
        switch model.serviceState {
        case .running: return .green
        case .starting: return .blue
        case .failed: return .orange
        case .notConfigured: return .secondary
        }
    }

    private var serviceTitle: String {
        switch model.serviceState {
        case .running: return "CladeFS Service Running"
        case .starting: return "CladeFS Service Starting…"
        case .failed: return "CladeFS Service Error"
        case .notConfigured: return "CladeFS Not Configured"
        }
    }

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
                        Text(model.extensionEnabled ? "FSKit VFS Ready" : "FSKit Extension Disabled")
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

            // In-process CladeFS service status
            HStack(spacing: 8) {
                Circle()
                    .fill(serviceDotColor)
                    .frame(width: 7, height: 7)
                VStack(alignment: .leading, spacing: 2) {
                    Text(serviceTitle)
                        .font(.caption.weight(.medium))
                    switch model.serviceState {
                    case .running(let bucket, let cacheBytes):
                        let cacheStr = Self.byteFormatter.string(fromByteCount: Int64(min(cacheBytes, UInt64(Int64.max))))
                        Text("\(bucket) • Cache \(cacheStr)")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                            .lineLimit(1)
                    case .starting:
                        Text("Booting storage & NVMe cache…")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    case .failed(let msg):
                        Text(msg)
                            .font(.caption2)
                            .foregroundStyle(.orange)
                            .lineLimit(2)
                    case .notConfigured:
                        Text("Configure a bucket in ~/.cladefs")
                            .font(.caption2)
                            .foregroundStyle(.secondary)
                    }
                }
                Spacer()
                if case .running = model.serviceState {
                    Button("Restart") {
                        model.restartApp()
                    }
                    .controlSize(.small)
                } else {
                    Button("Configure…") {
                        model.openConfigureWindow()
                    }
                    .controlSize(.small)
                }
                Button {
                    model.openDaemonLog()
                } label: {
                    Image(systemName: "doc.text")
                }
                .buttonStyle(.borderless)
                .help("Open CladeFS service log")
            }
            .padding(8)
            .background(.quaternary.opacity(0.4), in: RoundedRectangle(cornerRadius: 8))

            Divider()

            // Active Mounts
            VStack(alignment: .leading, spacing: 6) {
                HStack {
                    Text("ACTIVE MOUNTS")
                        .font(.caption2.weight(.semibold))
                        .foregroundStyle(.secondary)
                    Spacer()
                    if case .running = model.serviceState {
                        Button("New XFS Cell…") {
                            model.openNewXfsCellWindow()
                        }
                        .controlSize(.mini)
                    }
                }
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

            // Footer: Launch at Login + Config + Quit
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

                Button("Settings…") {
                    model.openConfigureWindow()
                }
                .buttonStyle(.borderless)
                .font(.caption)
                .foregroundStyle(.secondary)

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
