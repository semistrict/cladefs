# Copyright 2026 The cladefs Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
set -euo pipefail
# cargo-deny (MIT OR Apache-2.0), the dependency audit scripts/audit.sh runs (board 8605): its
# release binary, checked by the digest its release publishes.
mkdir -p "$HOTBED_BIN"
v=0.22.3
case "$(uname -m)" in
  x86_64) arch=x86_64 sum=f035cdae94653ba549241b4ef9e442b35649e9f7f5c1ee462381571763a9ff8c ;;
  aarch64) arch=aarch64 sum=7058ed596d0c395c793f8b9da2a5f9c1701bcf80988bead0e3774b30fc15b68d ;;
esac
if ! cargo-deny --version 2>/dev/null | grep -q " $v\$"; then
  dir=$(mktemp -d)
  name=cargo-deny-$v-$arch-unknown-linux-musl
  curl -fsSL -o "$dir/$name.tar.gz" "https://github.com/EmbarkStudios/cargo-deny/releases/download/$v/$name.tar.gz"
  echo "$sum  $dir/$name.tar.gz" | sha256sum -c -
  tar -xzf "$dir/$name.tar.gz" -C "$dir"
  install -m 0755 "$dir/$name/cargo-deny" "$HOTBED_BIN/cargo-deny"
  rm -r "$dir"
fi
cargo-deny --version
