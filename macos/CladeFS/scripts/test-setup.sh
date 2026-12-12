#!/usr/bin/env bash
# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

set -euo pipefail
cd "$(dirname "$0")/.."
out=$(mktemp -d)
trap 'rm -rf "$out"' EXIT
xcodebuild -quiet -project CladeFS.xcodeproj -target CladeFS -configuration Release \
    SWIFT_ACTIVE_COMPILATION_CONDITIONS=SETUP_TESTS OBJROOT="$out/obj" \
    CONFIGURATION_BUILD_DIR="$out" build
# In-process tests reach the guest directly. Finder mounts also require the
# host to carry FSClient's entitlement in the actual app signature.
codesign -d --entitlements - --xml "$out/CladeFS.app" 2>/dev/null > "$out/entitlements.plist"
test "$(/usr/libexec/PlistBuddy -c 'Print :com.apple.developer.fskit.mount' "$out/entitlements.plist")" = true
"$out/CladeFS.app/Contents/MacOS/CladeFS" "$@"
