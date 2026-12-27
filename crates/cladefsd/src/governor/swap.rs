// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! cladefs: the swap a governed host may have: zram, which is memory, and no other (board 19697).
//! What the governor has the kernel swap out, the daemon's cache and VMs' RAM, is tenants' data
//! decrypted: on a disk it would outlive them, the host's boot, and their keys, whose destruction is
//! to leave their data unreadable wherever it is (doc-16).

/// The swap devices of `/proc/swaps`: a header, then one a line, its name first, blanks in it
/// escaped.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn devices_of(proc_swaps: &str) -> impl Iterator<Item = &str> {
    proc_swaps.lines().skip(1).filter_map(|line| line.split_whitespace().next())
}

/// The number of the zram device at `path`, `/dev/zram<N>`, if it is one.
#[deny(clippy::arithmetic_side_effects, clippy::indexing_slicing)]
pub fn zram_of(path: &str) -> Option<u32> {
    let name = path.strip_prefix("/dev/zram")?;
    // Another device, whose name only starts like zram's.
    let number: u32 = name.parse().ok()?;
    // As the kernel writes it: `/dev/zram01`, or `+1`, is none of zram's.
    (number.to_string() == name).then_some(number)
}

/// The host's swap devices, every one zram that writes to no disk: or which aren't, and what to do.
#[cfg(all(target_os = "linux", not(madsim)))]
pub(super) fn on_zram_alone() -> Result<String, String> {
    // The real kernel's procfs, outside the simulation, as the cfg above says.
    let swaps = std::fs::read_to_string("/proc/swaps")
        .map_err(|err| format!("reading /proc/swaps: {err}"))?;
    let mut refused = Vec::new();
    for device in devices_of(&swaps) {
        let Some(number) = zram_of(device) else {
            refused.push(format!("{device} is no zram"));
            continue;
        };
        let block = format!("/sys/block/zram{number}");
        let backing = format!("{block}/backing_dev");
        // The real kernel's sysfs, outside the simulation, as the cfg above says.
        match std::fs::read_to_string(&backing) {
            Ok(disk) if disk.trim() == "none" => {}
            Ok(disk) => refused.push(format!("{device} writes back to {}", disk.trim())),
            // A kernel whose zram can't write back (no CONFIG_ZRAM_WRITEBACK): the device is there
            // without that file. Without the device either, nothing says what is swapped to.
            Err(err)
                if err.kind() == std::io::ErrorKind::NotFound
                    && std::path::Path::new(&block).is_dir() => {}
            Err(err) => {
                return Err(format!(
                    "can't tell what {device} writes to: reading {backing}: {err}"
                ));
            }
        }
    }
    if !refused.is_empty() {
        return Err(format!(
            "{}: the daemon's cache and VMs' RAM, tenants' data decrypted, would be written to a \
             disk; swap it off (swapoff, and its line in /etc/fstab or its systemd .swap unit), \
             and have `cladefsd --setup-host` provision zram",
            refused.join(", ")
        ));
    }
    let devices: Vec<&str> = devices_of(&swaps).collect();
    Ok(if devices.is_empty() { "no swap".into() } else { devices.join(", ") })
}

#[cfg(test)]
mod tests {
    use super::{devices_of, zram_of};

    #[test]
    fn only_zram_passes_for_zram() {
        let swaps = "Filename\t\t\t\tType\t\tSize\t\tUsed\t\tPriority\n\
                     /dev/zram0                              partition\t29045\t\t0\t\t100\n\
                     /dev/nvme0n1p3                          partition\t8388604\t\t16\t\t-2\n\
                     /mnt/swap\\040file\\040(deleted)          file\t\t1024\t\t0\t\t-3\n";
        let devices: Vec<&str> = devices_of(swaps).collect();
        assert_eq!(devices, ["/dev/zram0", "/dev/nvme0n1p3", "/mnt/swap\\040file\\040(deleted)"]);
        assert_eq!(devices.into_iter().map(zram_of).collect::<Vec<_>>(), [Some(0), None, None]);
        assert_eq!(devices_of("").count(), 0);
        assert_eq!(devices_of("Filename Type Size Used Priority\n").count(), 0);
        for other in [
            "/dev/zram",
            "/dev/zram+1",
            "/dev/zram01",
            "/dev/zram0p1",
            "/dev/zram4294967296",
            "zram0",
        ] {
            assert_eq!(zram_of(other), None, "{other}");
        }
    }
}
