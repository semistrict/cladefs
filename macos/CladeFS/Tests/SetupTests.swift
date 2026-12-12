// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#if SETUP_TESTS
import AppKit
import Foundation

/// Run inside the real bundle with isolated CLI doubles. The formatter below only receives file URLs.
@main
struct SetupTests {
    @MainActor
    static func main() throws {
        _ = NSApplication.shared
        let menu = NSMenu()
        CladeFSAppDelegate().menuNeedsUpdate(menu)
        let items = menu.items.map(\.title)
        precondition(items.prefix(2) == ["New Disk Image…", "Mount Linux Disk Image…"])
        for term in ["CladeFS", "Cell", "Service"] {
            precondition(!items.contains { $0.contains(term) })
        }

        let fm = FileManager.default
        let root = fm.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try fm.createDirectory(at: root, withIntermediateDirectories: false)
        defer { try! fm.removeItem(at: root) }
        if CommandLine.arguments.contains("--images") {
            try checkImages(in: root)
        }
        for provider in StorageProvider.allCases {
            try check(provider, root: root.appendingPathComponent(provider.tool))
        }
        print("Local menu, provider setup, retries and key-pinned formatting verified")
    }

    static func checkImages(in root: URL) throws {
        let fm = FileManager.default
        let resources = Bundle.main.bundleURL.appendingPathComponent("Contents/Extensions/CladeFSExtension.appex/Contents/Resources")
        let kernel = resources.appendingPathComponent("unkernel.wasm").path
        let guest = resources.appendingPathComponent("cladefs-lisafsd").path
        let cache = root.appendingPathComponent("kernel.cache").path
        for format in DiskImageFormat.allCases {
            let image = root.appendingPathComponent("test \(format.rawValue).img")
            try format.create(at: image, sizeMiB: format.minimumMiB)
            let bytes = try fm.attributesOfItem(atPath: image.path)[.size] as! NSNumber
            precondition(bytes.uint64Value == format.minimumMiB << 20)
            if format == .btrfs {
                let handle = try FileHandle(forReadingFrom: image)
                try handle.seek(toOffset: 65536 + 64)
                let magic = try handle.read(upToCount: 8)
                try handle.close()
                precondition(magic == Data("_BHRfS_M".utf8))
                continue
            }
            var error = [CChar](repeating: 0, count: 1024)
            let volume = kernel.withCString { k in
                guest.withCString { g in
                    cache.withCString { c in
                        var cfg = CladefsMountConfig(kernel_path: k, lisafsd_path: g, wasm_cache_path: c,
                                                     memory_mib: 256, read_only: false)
                        return cladefs_fskit_mount_target(image.path, &cfg, &error, error.count)
                    }
                }
            }
            guard let volume else { throw SetupError("\(format): \(String(cString: error))") }
            var info = CladefsStatFs()
            let status = cladefs_fskit_statfs(volume, &info)
            let closed = cladefs_fskit_unmount(volume)
            precondition(status == 0 && info.free_blocks > 0 && closed == 0)
            print("Mounted \(format.rawValue)")
        }
        let existing = root.appendingPathComponent("existing.img")
        let original = Data("keep this".utf8)
        try original.write(to: existing)
        do {
            try DiskImageFormat.ext4.create(at: existing, sizeMiB: 512)
            preconditionFailure("replaced an existing file")
        } catch is SetupError {
            let contents = try Data(contentsOf: existing)
            precondition(contents == original)
        }
    }

    static func check(_ provider: StorageProvider, root: URL) throws {
        let fm = FileManager.default
        try fm.createDirectory(at: root, withIntermediateDirectories: true)
        let config = root.appendingPathComponent("cladefsd.toml")
        try Data().write(to: config)
        let local = try BucketSetup.hasBucket(in: root)
        precondition(!local)
        let script = root.appendingPathComponent("cli")
        let fixture = #"""
        #!/bin/sh
        set -eu
        echo "$*" >> "$ROOT/calls"
        case "$*" in
          "config get-value project") echo demo ;;
          "storage buckets create gs://cladefs-"*" --project=demo --location=US --uniform-bucket-level-access --public-access-prevention --quiet") ;;
          "configure export-credentials --format process") echo '{"AccessKeyId":"test-id","SecretAccessKey":"test-key"}' ;;
          "configure get region") echo eu-west-1 ;;
          "s3api create-bucket --bucket cladefs-"*" --region eu-west-1 --create-bucket-configuration LocationConstraint=eu-west-1") ;;
          "accounts list --per-page 2") echo '[{"name":"example","id":"11111111111111111111111111111111"}]' ;;
          "accounts tokens permission-groups list --name Workers R2 Storage Bucket Item Write") echo '[{"name":"Workers R2 Storage Bucket Item Write","id":"write"}]' ;;
          "r2 buckets create --name cladefs-"*) ;;
          "accounts tokens create --name cladefs-"*)
            test "$CLOUDFLARE_ACCOUNT_ID" = 11111111111111111111111111111111
            case "$*" in *"com.cloudflare.edge.r2.bucket.${CLOUDFLARE_ACCOUNT_ID}_default_$5"*) ;; *) exit 2 ;; esac
            echo '{"id":"test-id","value":"test-value"}' ;;
          "format "*)
            if ! test -f "$ROOT/retry"; then touch "$ROOT/retry"; exit 1; fi ;;
          *) exit 3 ;;
        esac
        """#
        try Data(fixture.utf8).write(to: script)
        try fm.setAttributes([.posixPermissions: 0o700], ofItemAtPath: script.path)
        var setup = BucketSetup(directory: root, sockets: root.appendingPathComponent("sockets"))
        setup.command = { name in
            precondition(name == provider.tool || name == "cladefs-setup")
            return SetupCommand(executable: script, environment: ["ROOT": root.path,
                "GOOGLE_APPLICATION_CREDENTIALS": script.path, "PATH": "/usr/bin:/bin"])
        }
        do {
            _ = try setup.prepare(provider)
            preconditionFailure("published configuration after a failed format")
        } catch let error as SetupError {
            precondition(error.message.contains("format"), error.message)
        }
        let unchanged = try Data(contentsOf: config)
        precondition(unchanged.isEmpty)
        let pending = try setup.unfinished()!
        let stage = try setup.prepare(provider)
        let calls = try String(contentsOf: root.appendingPathComponent("calls"), encoding: .utf8)
        let creations = calls.split(separator: "\n").filter {
            $0.contains("create-bucket --bucket") || $0.contains("buckets create")
        }
        precondition(creations.count == 1 && creations[0].contains(pending.name))
        let env = try String(contentsOf: stage.appendingPathComponent("secrets/cladefsd.env"), encoding: .utf8)
        switch provider {
        case .aws: precondition(env.contains("AWS_REGION=eu-west-1") && env.contains("AWS_SECRET_ACCESS_KEY=test-key"))
        case .google: precondition(env.contains("GOOGLE_APPLICATION_CREDENTIALS=\(script.path)"))
        case .cloudflare: precondition(env.contains("r2.cloudflarestorage.com") && !env.contains("test-value"))
        }
        let staged = stage.appendingPathComponent("cladefsd.toml")
        let toml = try String(contentsOf: staged, encoding: .utf8)
        precondition(toml.contains(pending.url))
        let bucket = root.appendingPathComponent("bucket", isDirectory: true)
        try fm.createDirectory(at: bucket, withIntermediateDirectories: false)
        let offline = toml.replacingOccurrences(of: pending.url, with: bucket.absoluteString)
        try Data(offline.utf8).write(to: staged)
        let configured = try BucketSetup.hasBucket(in: stage)
        precondition(configured)
        try Data(offline.utf8).write(to: config)
        do {
            _ = try setup.prepare(provider)
            preconditionFailure("replaced an existing store")
        } catch let error as SetupError {
            precondition(error.message.contains("already configured"))
        }
        let helper = try SetupCommand("cladefs-setup", environment: [:])
        for _ in 0..<2 { try helper.run(["format", stage.path], "Local format failed") }
        for file in ["identity", "formats", "buckets"] {
            precondition(fm.fileExists(atPath: bucket.appendingPathComponent(file).path))
        }
    }
}
#endif
