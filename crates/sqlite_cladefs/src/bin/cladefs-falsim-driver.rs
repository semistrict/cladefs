// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Deterministic workload and verification driver for Falsim Tier 1 cladefs simulation tests.
//!
//! Runs inside a Falsim Linux guest against unmodified `cladefsd`, `cladefsctl`, `cladefs-gc`,
//! and `rustfs`. Provides deterministic, checksum-verified extent workloads (`Ordered` / `Uploaded`
//! commits, rolling frees for GC & disk-governor pressure), SQLite-over-cladefs (`sqlite_cladefs`)
//! workloads with `PRAGMA integrity_check`, and a dependency-free S3 SigV4 bucket initializer.

#![deny(clippy::undocumented_unsafe_blocks)]

#[cfg(all(target_os = "linux", not(madsim)))]
fn main() {
    if let Err(err) = linux_main::run() {
        eprintln!("DRIVER_FATAL: {err:#}");
        std::process::exit(1);
    }
}

#[cfg(not(all(target_os = "linux", not(madsim))))]
fn main() {
    eprintln!("cladefs-falsim-driver requires Linux (non-madsim)");
    std::process::exit(2);
}

#[cfg(all(target_os = "linux", not(madsim)))]
mod linux_main {
    use anyhow::{Context as _, Result, anyhow, bail, ensure};
    use cladefs::{CellClient, CellId, ExtentId, VolatileSlice, VolatileSliceMut};
    use extent_device::DeviceHolder;
    use rusqlite::{Connection, OpenFlags, params};
    use sqlite_cladefs::{Database, Options, daemon, register};
    use std::fs::OpenOptions;
    use std::io::{BufRead as _, BufReader, Read as _, Write as _};
    use std::net::{TcpListener, TcpStream};
    use std::path::PathBuf;
    use std::process::{Command, Stdio};
    use std::sync::Arc;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    const BLOCK_SIZE: usize = 4096;
    const MAGIC: &[u8; 8] = b"CLDFSIM1";

    pub fn run() -> Result<()> {
        let mut args = std::env::args().skip(1);
        let cmd = args.next().ok_or_else(|| anyhow!(usage()))?;
        let rest: Vec<String> = args.collect();
        match cmd.as_str() {
            "s3-init" => cmd_s3_init(&rest),
            "extent-write" => cmd_extent_write(&rest),
            "extent-verify" => cmd_extent_verify(&rest),
            "extent-pressure" => cmd_extent_pressure(&rest),
            "extent-session" => cmd_extent_session(&rest),
            "sqlite-write" => cmd_sqlite_write(&rest),
            "sqlite-verify" => cmd_sqlite_verify(&rest),
            "sqlite-session" => cmd_sqlite_session(&rest),
            "block-op" => cmd_block_op(&rest),
            "stream-fuzz" => cmd_stream_fuzz(&rest),
            "import-gen" => cmd_import_gen(&rest),
            "shred-oracle" => cmd_shred_oracle(&rest),
            "emfile-flood" => cmd_emfile_flood(&rest),
            "stalled-client" => cmd_stalled_client(&rest),
            "tamper-file" => cmd_tamper_file(&rest),
            "s3-tamper" => cmd_s3_tamper(&rest),
            "chaos-agent" => cmd_chaos_agent(&rest),
            "chaos-oracle" => cmd_chaos_oracle(&rest),
            _ => bail!("unknown subcommand {cmd:?}\n{}", usage()),
        }
    }

    fn usage() -> &'static str {
        "usage:\n  \
         cladefs-falsim-driver s3-init HOST:PORT BUCKET ACCESS_KEY SECRET_KEY [REGION]\n  \
         cladefs-falsim-driver extent-write SOCK CELL --count N --blocks B --mode uploaded|ordered|mixed --seed S --tag T [--delay-ms M] [--ack-to HOST:PORT --ack-as NAME]\n  \
         cladefs-falsim-driver extent-verify SOCK CELL [--min-commits N] [--max-commits N] [--expect-tag T] [--forbid-tag T]\n  \
         cladefs-falsim-driver extent-pressure SOCK CELL --target-commits N --blocks B --free-window W --seed S --tag T [--upload-every U] [--max-enospc R] [--retry-sleep-ms M]\n  \
         cladefs-falsim-driver extent-session SOCK CELL FIFO_PATH\n  \
         cladefs-falsim-driver sqlite-write SOCK CELL --start N --count C --tag T [--sync-after] [--unmapped]\n  \
         cladefs-falsim-driver sqlite-verify SOCK CELL --min-rows N [--expect-tag T] [--unmapped]\n  \
         cladefs-falsim-driver sqlite-session SOCK CELL FIFO_PATH [--unmapped]\n  \
         cladefs-falsim-driver block-op SOCK CELL <write|stage-commit|stage-abort|discard|resize|read-hash> ...\n  \
         cladefs-falsim-driver stream-fuzz SOCK CELL --seed S [--rounds N]\n  \
         cladefs-falsim-driver import-gen OUT_PATH --kind KIND --seed S\n  \
         cladefs-falsim-driver chaos-agent LISTEN_ADDR\n  \
         cladefs-falsim-driver chaos-oracle HOST_A_ADDR HOST_B_ADDR --ops N [--suite mixed|ephemeral|memory|fencing|deep|multibucket|stream_block|import_fuzz|storage_chaos|uffd_memory]"
    }

    // -------------------------------------------------------------------------
    // Manifest stored in the cell's atomic root record.
    // Format: v1|commits=<N>|runs=<start>-<end>:<owner_cell>:<blocks>:<seed>:<tag>;...
    // -------------------------------------------------------------------------

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct ExtentRun {
        start: u64,
        end: u64,
        owner_cell: u64,
        blocks: u64,
        seed: u64,
        tag: String,
    }

    #[derive(Clone, Debug, Default)]
    struct Manifest {
        commits: u64,
        runs: Vec<ExtentRun>,
    }

    impl Manifest {
        fn parse(bytes: &[u8], default_owner_cell: u64) -> Result<Self> {
            if bytes.is_empty() {
                return Ok(Self::default());
            }
            let text = std::str::from_utf8(bytes)
                .with_context(|| format!("root is not valid UTF-8 ({} bytes)", bytes.len()))?;
            let mut parts = text.split('|');
            let ver = parts.next().ok_or_else(|| anyhow!("empty root"))?;
            ensure!(ver == "v1", "unexpected root version {ver:?} in {text:?}");
            let commits_part = parts
                .next()
                .ok_or_else(|| anyhow!("missing commits in root {text:?}"))?
                .strip_prefix("commits=")
                .ok_or_else(|| anyhow!("bad commits prefix in root {text:?}"))?;
            let commits: u64 =
                commits_part.parse().with_context(|| format!("bad commits {commits_part:?}"))?;
            let runs_part = parts
                .next()
                .ok_or_else(|| anyhow!("missing runs in root {text:?}"))?
                .strip_prefix("runs=")
                .ok_or_else(|| anyhow!("bad runs prefix in root {text:?}"))?;
            let mut runs = Vec::new();
            if !runs_part.is_empty() {
                for item in runs_part.split(';') {
                    let fields: Vec<&str> = item.split(':').collect();
                    ensure!(
                        fields.len() == 4 || fields.len() == 5,
                        "malformed run entry {item:?} in root {text:?}"
                    );
                    let (start_s, end_s) = fields[0].split_once('-').ok_or_else(|| {
                        anyhow!("malformed run range {:?} in {text:?}", fields[0])
                    })?;
                    let start: u64 = start_s.parse()?;
                    let end: u64 = end_s.parse()?;
                    ensure!(start <= end, "inverted run range {start}-{end}");
                    let (owner_cell, blocks, seed, tag) = if fields.len() == 5 {
                        (
                            fields[1].parse()?,
                            fields[2].parse()?,
                            fields[3].parse()?,
                            fields[4].to_owned(),
                        )
                    } else {
                        (
                            default_owner_cell,
                            fields[1].parse()?,
                            fields[2].parse()?,
                            fields[3].to_owned(),
                        )
                    };
                    runs.push(ExtentRun { start, end, owner_cell, blocks, seed, tag });
                }
            }
            Ok(Self { commits, runs })
        }

        fn encode(&self) -> String {
            let runs_str: Vec<String> = self
                .runs
                .iter()
                .map(|r| {
                    format!(
                        "{}-{}:{}:{}:{}:{}",
                        r.start, r.end, r.owner_cell, r.blocks, r.seed, r.tag
                    )
                })
                .collect();
            format!("v1|commits={}|runs={}", self.commits, runs_str.join(";"))
        }

        fn append_extent(&mut self, owner_cell: u64, seq: u64, blocks: u64, seed: u64, tag: &str) {
            self.commits += 1;
            if let Some(last) = self.runs.last_mut()
                && last.owner_cell == owner_cell
                && last.end + 1 == seq
                && last.blocks == blocks
                && last.seed == seed
                && last.tag == tag
            {
                last.end = seq;
                return;
            }
            self.runs.push(ExtentRun {
                start: seq,
                end: seq,
                owner_cell,
                blocks,
                seed,
                tag: tag.to_owned(),
            });
        }

        fn live_count(&self) -> u64 {
            self.runs.iter().map(|r| r.end - r.start + 1).sum()
        }

        /// Removes and returns the oldest live `(owner_cell, seq)` from the manifest.
        fn pop_oldest(&mut self) -> Option<(u64, u64)> {
            let first = self.runs.first_mut()?;
            let out = (first.owner_cell, first.start);
            if first.start == first.end {
                self.runs.remove(0);
            } else {
                first.start += 1;
            }
            Some(out)
        }

        fn next_own_seq(&self, owner_cell: u64, floor: u64) -> u64 {
            let max_own = self
                .runs
                .iter()
                .filter(|r| r.owner_cell == owner_cell)
                .map(|r| r.end + 1)
                .max()
                .unwrap_or(1);
            floor.max(max_own).max(1)
        }
    }

    // -------------------------------------------------------------------------
    // Deterministic checksummed extent payload generation & verification
    // -------------------------------------------------------------------------

    fn build_extent_payload(seed: u64, cell_id: u64, seq: u64, blocks: u64) -> Vec<u8> {
        let total = usize::try_from(blocks).expect("blocks fits usize") * BLOCK_SIZE;
        let mut buf = vec![0u8; total];
        for b in 0..blocks {
            let off = usize::try_from(b).expect("b fits usize") * BLOCK_SIZE;
            let block = &mut buf[off..off + BLOCK_SIZE];
            block[0..8].copy_from_slice(MAGIC);
            block[8..16].copy_from_slice(&seed.to_le_bytes());
            block[16..24].copy_from_slice(&cell_id.to_le_bytes());
            block[24..32].copy_from_slice(&seq.to_le_bytes());
            block[32..40].copy_from_slice(&b.to_le_bytes());
            let mut st = seed
                ^ cell_id.rotate_left(17)
                ^ seq.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                ^ b.wrapping_mul(0xbf58_476d_1ce4_e5b9);
            for chunk in block[40..4064].chunks_exact_mut(8) {
                st = splitmix64(st);
                chunk.copy_from_slice(&st.to_le_bytes());
            }
            let digest = sha256(&block[0..4064]);
            block[4064..4096].copy_from_slice(&digest);
        }
        buf
    }

    fn verify_extent_payload(
        buf: &[u8],
        seed: u64,
        cell_id: u64,
        seq: u64,
        blocks: u64,
    ) -> Result<()> {
        let expected = build_extent_payload(seed, cell_id, seq, blocks);
        ensure!(
            buf.len() == expected.len(),
            "extent ({cell_id}, {seq}) length mismatch: got {} expected {}",
            buf.len(),
            expected.len()
        );
        for b in 0..blocks {
            let off = usize::try_from(b)? * BLOCK_SIZE;
            let got = &buf[off..off + BLOCK_SIZE];
            let exp = &expected[off..off + BLOCK_SIZE];
            if got != exp {
                let got_digest = sha256(&got[0..4064]);
                let stored_digest = &got[4064..4096];
                bail!(
                    "CORRUPT extent ({cell_id}, {seq}) block {b}: magic={:?} digest_match={} \
                     got_hdr={:02x?} exp_hdr={:02x?}",
                    &got[0..8],
                    got_digest.as_slice() == stored_digest,
                    &got[0..40],
                    &exp[0..40]
                );
            }
        }
        Ok(())
    }

    fn splitmix64(mut x: u64) -> u64 {
        x = x.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = x;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    // -------------------------------------------------------------------------
    // Argument parsing helper
    // -------------------------------------------------------------------------

    fn parse_cell_id(s: &str) -> Result<CellId> {
        s.parse().map_err(|e: String| anyhow!("parsing CELL {s:?}: {e}"))
    }

    fn flag_val<'a>(args: &'a [String], name: &str) -> Result<Option<&'a str>> {
        let mut i = 0;
        while i < args.len() {
            if args[i] == name {
                let v = args.get(i + 1).ok_or_else(|| anyhow!("missing value for {name}"))?;
                return Ok(Some(v.as_str()));
            }
            i += 1;
        }
        Ok(None)
    }

    fn req_flag<'a>(args: &'a [String], name: &str) -> Result<&'a str> {
        flag_val(args, name)?.ok_or_else(|| anyhow!("missing required flag {name}"))
    }

    fn has_flag(args: &[String], name: &str) -> bool {
        args.iter().any(|a| a == name)
    }

    // -------------------------------------------------------------------------
    // Subcommand: extent-write
    // -------------------------------------------------------------------------

    fn cmd_extent_write(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 2, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id: CellId = parse_cell_id(&args[1])?;
        let flags = &args[2..];
        let count: u64 = req_flag(flags, "--count")?.parse()?;
        let blocks: u64 = req_flag(flags, "--blocks")?.parse()?;
        let mode = req_flag(flags, "--mode")?;
        let seed: u64 = req_flag(flags, "--seed")?.parse()?;
        let tag = req_flag(flags, "--tag")?;
        let delay_ms: u64 = flag_val(flags, "--delay-ms")?.unwrap_or("0").parse()?;
        let upload_every: u64 = flag_val(flags, "--upload-every")?.unwrap_or("4").parse()?;
        // The agent that runs this answers only once it ends, and a host that crashes takes what it
        // printed with it: who must know of each commit acknowledged hears of it here at once.
        let mut acks = match flag_val(flags, "--ack-to")? {
            Some(addr) => {
                let acks = std::net::TcpStream::connect_timeout(
                    &addr.parse().with_context(|| format!("--ack-to {addr:?}"))?,
                    Duration::from_secs(3),
                )
                .with_context(|| format!("connecting to {addr} to tell of commits"))?;
                acks.set_nodelay(true)?;
                acks.set_read_timeout(Some(Duration::from_secs(5)))?;
                Some((acks, req_flag(flags, "--ack-as")?))
            }
            None => None,
        };

        let cell = CellClient::connect_cell(&sock, cell_id)
            .with_context(|| format!("connecting to cell {cell_id} on {}", sock.display()))?;
        let info = cell.info().context("reading cell info")?;
        let mut manifest =
            Manifest::parse(&cell.root().context("reading cell root")?, cell.cell())?;
        let next_seq =
            manifest.next_own_seq(cell.cell(), info.next_sequence.max(info.sequence_floor));

        let mut stdout = std::io::stdout().lock();
        for i in 0..count {
            let seq = next_seq + i;
            let payload = build_extent_payload(seed, cell.cell(), seq, blocks);
            if let Err(err) = cell.write(
                ExtentId { cell: cell.cell(), sequence: seq },
                0,
                &[VolatileSlice::from(payload.as_slice())],
            ) {
                writeln!(stdout, "WRITE_ERR phase=write seq={seq} err={err:?}")?;
                stdout.flush()?;
                bail!("write failed at seq {seq}: {err:?}");
            }

            let mut next_manifest = manifest.clone();
            next_manifest.append_extent(cell.cell(), seq, blocks, seed, tag);
            let encoded = next_manifest.encode();

            let commit_level = match mode {
                "uploaded" => "uploaded",
                "ordered" => "ordered",
                "mixed" => {
                    if (i + 1) % upload_every == 0 {
                        "uploaded"
                    } else {
                        "ordered"
                    }
                }
                other => bail!("invalid --mode {other:?}"),
            };

            let commit_res = if commit_level == "uploaded" {
                cell.commit(Some(encoded.as_bytes()))
            } else {
                cell.commit_ordered(Some(encoded.as_bytes()))
            };

            if let Err(err) = commit_res {
                writeln!(
                    stdout,
                    "WRITE_ERR phase=commit mode={commit_level} seq={seq} err={err:?}"
                )?;
                stdout.flush()?;
                bail!("commit ({commit_level}) failed at seq {seq}: {err:?}");
            }
            manifest = next_manifest;
            writeln!(
                stdout,
                "COMMIT_ACK commits={} seq={seq} mode={commit_level} tag={tag}",
                manifest.commits
            )?;
            stdout.flush()?;
            // Heard before the next is written: what is only sent, a crash may take along.
            if let Some((acks, name)) = &mut acks {
                writeln!(acks, "{name} {}", manifest.commits).context("telling of a commit")?;
                acks.read_exact(&mut [0]).context("waiting for a commit to be heard of")?;
            }

            if delay_ms > 0 {
                std::thread::sleep(Duration::from_millis(delay_ms));
            }
        }

        writeln!(
            stdout,
            "EXTENT_WRITE_OK cell={cell_id} commits={} live={}",
            manifest.commits,
            manifest.live_count()
        )?;
        stdout.flush()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Subcommand: extent-verify
    // -------------------------------------------------------------------------

    fn cmd_extent_verify(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 2, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id: CellId = parse_cell_id(&args[1])?;
        let flags = &args[2..];
        let min_commits: u64 = flag_val(flags, "--min-commits")?.unwrap_or("0").parse()?;
        let max_commits: Option<u64> =
            flag_val(flags, "--max-commits")?.map(str::parse).transpose()?;
        let expect_tag = flag_val(flags, "--expect-tag")?;
        let forbid_tag = flag_val(flags, "--forbid-tag")?;

        let cell = CellClient::connect_cell(&sock, cell_id)
            .with_context(|| format!("connecting to cell {cell_id} on {}", sock.display()))?;
        let root_bytes = cell.root().context("reading cell root")?;
        let manifest = Manifest::parse(&root_bytes, cell.cell())?;

        ensure!(
            manifest.commits >= min_commits,
            "recovered commits {} < min_commits {min_commits} (root={})",
            manifest.commits,
            manifest.encode()
        );
        if let Some(max_c) = max_commits {
            ensure!(
                manifest.commits <= max_c,
                "recovered commits {} > max_commits {max_c}",
                manifest.commits
            );
        }
        if let Some(req_tag) = expect_tag {
            ensure!(
                manifest.runs.iter().any(|r| r.tag == req_tag),
                "expected tag {req_tag:?} not found in recovered runs: {:?}",
                manifest.runs
            );
        }
        if let Some(bad_tag) = forbid_tag {
            ensure!(
                !manifest.runs.iter().any(|r| r.tag == bad_tag),
                "forbidden tag {bad_tag:?} appeared in recovered runs: {:?}",
                manifest.runs
            );
        }

        let mut verified = 0u64;
        for run in &manifest.runs {
            let len = usize::try_from(run.blocks)? * BLOCK_SIZE;
            let mut buf = vec![0u8; len];
            for seq in run.start..=run.end {
                buf.fill(0);
                cell.read(
                    ExtentId { cell: run.owner_cell, sequence: seq },
                    0,
                    &mut [VolatileSliceMut::from(buf.as_mut_slice())],
                )
                .map_err(|err| {
                    anyhow!(
                        "missing/unreadable live extent ({}, {seq}) in tag {:?}: {err:?}",
                        run.owner_cell,
                        run.tag
                    )
                })?;
                verify_extent_payload(&buf, run.seed, run.owner_cell, seq, run.blocks)?;
                verified += 1;
            }
        }

        println!(
            "VERIFY_OK cell={cell_id} commits={} verified_extents={verified} runs={} root={}",
            manifest.commits,
            manifest.runs.len(),
            manifest.encode()
        );
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Subcommand: extent-pressure (rolling writes + frees + ENOSPC handling)
    // -------------------------------------------------------------------------

    fn cmd_extent_pressure(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 2, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id: CellId = parse_cell_id(&args[1])?;
        let flags = &args[2..];
        let target_commits: u64 = req_flag(flags, "--target-commits")?.parse()?;
        let blocks: u64 = req_flag(flags, "--blocks")?.parse()?;
        let free_window: u64 = req_flag(flags, "--free-window")?.parse()?;
        let seed: u64 = req_flag(flags, "--seed")?.parse()?;
        let tag = req_flag(flags, "--tag")?;
        let upload_every: u64 = flag_val(flags, "--upload-every")?.unwrap_or("8").parse()?;
        let max_enospc: u64 = flag_val(flags, "--max-enospc")?.unwrap_or("200").parse()?;
        let retry_sleep_ms: u64 = flag_val(flags, "--retry-sleep-ms")?.unwrap_or("50").parse()?;

        let cell = CellClient::connect_cell(&sock, cell_id)
            .with_context(|| format!("connecting to cell {cell_id} on {}", sock.display()))?;
        let info = cell.info().context("reading cell info")?;
        let mut manifest =
            Manifest::parse(&cell.root().context("reading cell root")?, cell.cell())?;
        let mut next_seq =
            manifest.next_own_seq(cell.cell(), info.next_sequence.max(info.sequence_floor));

        let mut enospc_hits = 0u64;
        let mut done = 0u64;
        let mut stdout = std::io::stdout().lock();

        while done < target_commits {
            let seq = next_seq;
            let payload = build_extent_payload(seed, cell.cell(), seq, blocks);
            match cell.write(
                ExtentId { cell: cell.cell(), sequence: seq },
                0,
                &[VolatileSlice::from(payload.as_slice())],
            ) {
                Ok(()) => {}
                Err(err) if err == cladefs::Errno::ENOSPC => {
                    enospc_hits += 1;
                    writeln!(
                        stdout,
                        "PRESSURE_ENOSPC hit={enospc_hits} done={done} seq={seq} live={}",
                        manifest.live_count()
                    )?;
                    stdout.flush()?;
                    if enospc_hits > max_enospc {
                        bail!("exceeded --max-enospc ({max_enospc}) at done={done}");
                    }
                    // Free oldest excess extents (if any) and push an Uploaded commit so the
                    // uploader drains WAL segments and releases host disk space.
                    let mut next_manifest = manifest.clone();
                    let mut freed = Vec::new();
                    while next_manifest.live_count() > free_window {
                        if let Some((owner, old_seq)) = next_manifest.pop_oldest() {
                            freed.push(ExtentId { cell: owner, sequence: old_seq });
                        }
                    }
                    if !freed.is_empty() {
                        cell.free_many(&freed)
                            .map_err(|e| anyhow!("free_many during ENOSPC recovery: {e:?}"))?;
                    }
                    let encoded = next_manifest.encode();
                    cell.commit(Some(encoded.as_bytes()))
                        .map_err(|e| anyhow!("uploaded commit during ENOSPC recovery: {e:?}"))?;
                    manifest = next_manifest;
                    std::thread::sleep(Duration::from_millis(retry_sleep_ms));
                    // Advance seq in case the failed open extent reserved seq or left partial state.
                    next_seq += 1;
                    continue;
                }
                Err(err) => {
                    writeln!(stdout, "PRESSURE_ERR phase=write seq={seq} err={err:?}")?;
                    stdout.flush()?;
                    bail!("unexpected write error at seq {seq}: {err:?}");
                }
            }

            let mut next_manifest = manifest.clone();
            next_manifest.append_extent(cell.cell(), seq, blocks, seed, tag);
            let mut freed = Vec::new();
            while next_manifest.live_count() > free_window {
                if let Some((owner, old_seq)) = next_manifest.pop_oldest() {
                    freed.push(ExtentId { cell: owner, sequence: old_seq });
                }
            }
            if !freed.is_empty() {
                cell.free_many(&freed)
                    .map_err(|e| anyhow!("free_many failed at seq {seq}: {e:?}"))?;
            }
            let encoded = next_manifest.encode();
            let do_upload = (done + 1) % upload_every == 0 || done + 1 == target_commits;
            let commit_res = if do_upload {
                cell.commit(Some(encoded.as_bytes()))
            } else {
                cell.commit_ordered(Some(encoded.as_bytes()))
            };
            if let Err(err) = commit_res {
                writeln!(stdout, "PRESSURE_ERR phase=commit seq={seq} err={err:?}")?;
                stdout.flush()?;
                bail!("commit failed at seq {seq}: {err:?}");
            }
            manifest = next_manifest;
            done += 1;
            next_seq += 1;
            if done % 4 == 0 || done == target_commits {
                writeln!(
                    stdout,
                    "PRESSURE_PROGRESS done={done}/{target_commits} commits={} live={} enospc={enospc_hits}",
                    manifest.commits,
                    manifest.live_count()
                )?;
                stdout.flush()?;
            }
        }

        writeln!(
            stdout,
            "PRESSURE_DONE cell={cell_id} commits={} live={} enospc_hits={enospc_hits}",
            manifest.commits,
            manifest.live_count()
        )?;
        stdout.flush()?;
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Subcommand: extent-session (keeps CellClient open across partitions/crashes)
    // -------------------------------------------------------------------------

    fn cmd_extent_session(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 3, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id: CellId = parse_cell_id(&args[1])?;
        let fifo_path = PathBuf::from(&args[2]);

        let cell = CellClient::connect_cell(&sock, cell_id)
            .with_context(|| format!("connecting to cell {cell_id} on {}", sock.display()))?;
        let info = cell.info().context("reading cell info")?;
        let mut manifest =
            Manifest::parse(&cell.root().context("reading cell root")?, cell.cell())?;
        let mut next_seq =
            manifest.next_own_seq(cell.cell(), info.next_sequence.max(info.sequence_floor));

        // Open FIFO read+write so multiple sequential `echo > fifo` writers never trigger EOF.
        let fifo = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo_path)
            .with_context(|| format!("opening FIFO {}", fifo_path.display()))?;
        let mut reader = BufReader::new(fifo);
        let mut stdout = std::io::stdout().lock();

        writeln!(stdout, "EXTENT_SESSION_READY cell={cell_id} commits={}", manifest.commits)?;
        stdout.flush()?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            match parts.as_slice() {
                ["write", id, count_s, blocks_s, mode, seed_s, tag] => {
                    let count: u64 = count_s.parse()?;
                    let blocks: u64 = blocks_s.parse()?;
                    let seed: u64 = seed_s.parse()?;
                    let mut failed = false;
                    for i in 0..count {
                        let seq = next_seq;
                        let payload = build_extent_payload(seed, cell.cell(), seq, blocks);
                        if let Err(err) = cell.write(
                            ExtentId { cell: cell.cell(), sequence: seq },
                            0,
                            &[VolatileSlice::from(payload.as_slice())],
                        ) {
                            writeln!(
                                stdout,
                                "SESSION_ERR id={id} phase=write seq={seq} err={err:?}"
                            )?;
                            stdout.flush()?;
                            failed = true;
                            break;
                        }
                        let mut next_manifest = manifest.clone();
                        next_manifest.append_extent(cell.cell(), seq, blocks, seed, tag);
                        let encoded = next_manifest.encode();
                        let commit_level = match *mode {
                            "uploaded" => "uploaded",
                            "ordered" => "ordered",
                            "mixed" => {
                                if (i + 1) % 4 == 0 {
                                    "uploaded"
                                } else {
                                    "ordered"
                                }
                            }
                            other => bail!("invalid mode {other:?}"),
                        };
                        let res = if commit_level == "uploaded" {
                            cell.commit(Some(encoded.as_bytes()))
                        } else {
                            cell.commit_ordered(Some(encoded.as_bytes()))
                        };
                        if let Err(err) = res {
                            writeln!(
                                stdout,
                                "SESSION_ERR id={id} phase=commit mode={commit_level} seq={seq} err={err:?}"
                            )?;
                            stdout.flush()?;
                            failed = true;
                            break;
                        }
                        manifest = next_manifest;
                        next_seq += 1;
                        writeln!(
                            stdout,
                            "COMMIT_ACK id={id} commits={} seq={seq} mode={commit_level} tag={tag}",
                            manifest.commits
                        )?;
                        stdout.flush()?;
                    }
                    let rc = i32::from(failed);
                    writeln!(
                        stdout,
                        "SESSION_DONE id={id} rc={rc} commits={} live={}",
                        manifest.commits,
                        manifest.live_count()
                    )?;
                    stdout.flush()?;
                }
                ["sync", id] => match cell.commit(None) {
                    Ok(()) => {
                        writeln!(stdout, "SESSION_DONE id={id} rc=0 commits={}", manifest.commits)?;
                        stdout.flush()?;
                    }
                    Err(err) => {
                        writeln!(stdout, "SESSION_ERR id={id} phase=sync err={err:?}")?;
                        writeln!(stdout, "SESSION_DONE id={id} rc=1 commits={}", manifest.commits)?;
                        stdout.flush()?;
                    }
                },
                ["close", id] => {
                    drop(cell);
                    writeln!(stdout, "SESSION_DONE id={id} rc=0 closed=1")?;
                    stdout.flush()?;
                    return Ok(());
                }
                _ => {
                    writeln!(stdout, "SESSION_ERR unknown={trimmed:?}")?;
                    stdout.flush()?;
                }
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Subcommands: sqlite-write, sqlite-verify, sqlite-session
    // -------------------------------------------------------------------------

    fn open_sqlite_db(
        sock: &PathBuf,
        cell_id: CellId,
        unmapped: bool,
    ) -> Result<(Arc<CellClient>, Arc<Database>)> {
        let cell = Arc::new(
            CellClient::connect_cell(sock, cell_id)
                .with_context(|| format!("connecting to sqlite cell {cell_id}"))?,
        );
        let db = if unmapped {
            let dev = cladefs::DaemonDevice::new(cell.clone())
                .map_err(|e| anyhow!("DaemonDevice::new: {e:?}"))?;
            Database::open(DeviceHolder::new(dev), Options::default())?
        } else {
            daemon::over(cell.clone(), 16 * 1024 * 1024, Options::default())?
        };
        Ok((cell, db))
    }

    fn row_payload(k: i64, tag: &str) -> (Vec<u8>, i64) {
        let mut data = Vec::with_capacity(512);
        let mut st = (k as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x517c_c1b7_2722_0a95;
        for b in tag.as_bytes() {
            st = splitmix64(st ^ u64::from(*b));
        }
        for _ in 0..64 {
            st = splitmix64(st);
            data.extend_from_slice(&st.to_le_bytes());
        }
        let digest = sha256(&data);
        let cksum = i64::from_le_bytes(digest[0..8].try_into().expect("8 bytes"));
        (data, cksum)
    }

    fn cmd_sqlite_write(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 2, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id: CellId = parse_cell_id(&args[1])?;
        let flags = &args[2..];
        let start: i64 = req_flag(flags, "--start")?.parse()?;
        let count: i64 = req_flag(flags, "--count")?.parse()?;
        let tag = req_flag(flags, "--tag")?;
        let sync_after = has_flag(flags, "--sync-after");
        let unmapped = has_flag(flags, "--unmapped");

        let (cell, db) = open_sqlite_db(&sock, cell_id, unmapped)?;
        let vfs_name = format!("cladefs-falsim-w-{}-{}", cell_id.tenant, cell_id.id);
        let _reg = register(&vfs_name, db.clone())?;
        let conn = Connection::open_with_flags_and_vfs(
            "sim.db",
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            vfs_name.as_str(),
        )?;
        conn.execute_batch(
            "PRAGMA journal_mode = DELETE;\n\
             PRAGMA synchronous = FULL;\n\
             CREATE TABLE IF NOT EXISTS kv (\n\
                 k INTEGER PRIMARY KEY,\n\
                 tag TEXT NOT NULL,\n\
                 val BLOB NOT NULL,\n\
                 cksum INTEGER NOT NULL\n\
             );",
        )?;

        let mut stdout = std::io::stdout().lock();
        for k in start..(start + count) {
            let (val, cksum) = row_payload(k, tag);
            conn.execute(
                "INSERT OR REPLACE INTO kv (k, tag, val, cksum) VALUES (?1, ?2, ?3, ?4)",
                params![k, tag, val, cksum],
            )?;
            writeln!(stdout, "SQLITE_COMMIT row={k} tag={tag}")?;
            stdout.flush()?;
        }

        let check: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "SQLite integrity_check failed after write: {check}");

        if sync_after {
            cell.commit(None).map_err(|e| anyhow!("sqlite uploaded sync failed: {e:?}"))?;
        }
        drop(conn);
        drop(_reg);
        db.close()?;
        writeln!(
            stdout,
            "SQLITE_WRITE_OK cell={cell_id} start={start} count={count} tag={tag} synced={sync_after}"
        )?;
        stdout.flush()?;
        Ok(())
    }

    fn cmd_sqlite_verify(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 2, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id: CellId = parse_cell_id(&args[1])?;
        let flags = &args[2..];
        let min_rows: i64 = req_flag(flags, "--min-rows")?.parse()?;
        let expect_tag = flag_val(flags, "--expect-tag")?;
        let unmapped = has_flag(flags, "--unmapped");

        let (_cell, db) = open_sqlite_db(&sock, cell_id, unmapped)?;
        let vfs_name = format!("cladefs-falsim-v-{}-{}", cell_id.tenant, cell_id.id);
        let _reg = register(&vfs_name, db.clone())?;
        let conn = Connection::open_with_flags_and_vfs(
            "sim.db",
            OpenFlags::SQLITE_OPEN_READ_ONLY,
            vfs_name.as_str(),
        )?;

        let check: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0))?;
        ensure!(check == "ok", "SQLite integrity_check failed: {check}");

        let mut stmt = conn.prepare("SELECT k, tag, val, cksum FROM kv ORDER BY k ASC")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Vec<u8>>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;

        let mut count = 0i64;
        let mut prev_k: Option<i64> = None;
        let mut saw_expected_tag = expect_tag.is_none();
        for row in rows {
            let (k, tag, val, cksum) = row?;
            if let Some(pk) = prev_k {
                ensure!(k > pk, "out-of-order SQLite row key: prev {pk}, got {k}");
            }
            prev_k = Some(k);
            let (exp_val, exp_cksum) = row_payload(k, &tag);
            ensure!(
                val == exp_val && cksum == exp_cksum,
                "CORRUPT SQLite row k={k} tag={tag:?}: cksum got {cksum} expected {exp_cksum}"
            );
            if expect_tag == Some(tag.as_str()) {
                saw_expected_tag = true;
            }
            count += 1;
        }
        ensure!(count >= min_rows, "recovered SQLite rows {count} < min_rows {min_rows}");
        ensure!(saw_expected_tag, "expected SQLite tag {expect_tag:?} not found");

        drop(stmt);
        drop(conn);
        drop(_reg);
        db.close()?;
        println!("SQLITE_VERIFY_OK cell={cell_id} rows={count} integrity=ok");
        Ok(())
    }

    fn cmd_sqlite_session(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 3, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id: CellId = parse_cell_id(&args[1])?;
        let fifo_path = PathBuf::from(&args[2]);
        let unmapped = has_flag(&args[3..], "--unmapped");

        let (cell, db) = open_sqlite_db(&sock, cell_id, unmapped)?;
        let vfs_name = format!("cladefs-falsim-s-{}-{}", cell_id.tenant, cell_id.id);
        let _reg = register(&vfs_name, db.clone())?;
        let conn = Connection::open_with_flags_and_vfs(
            "sim.db",
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE,
            vfs_name.as_str(),
        )?;
        conn.execute_batch(
            "PRAGMA journal_mode = DELETE;\n\
             PRAGMA synchronous = FULL;\n\
             CREATE TABLE IF NOT EXISTS kv (\n\
                 k INTEGER PRIMARY KEY,\n\
                 tag TEXT NOT NULL,\n\
                 val BLOB NOT NULL,\n\
                 cksum INTEGER NOT NULL\n\
             );",
        )?;

        let fifo = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&fifo_path)
            .with_context(|| format!("opening FIFO {}", fifo_path.display()))?;
        let mut reader = BufReader::new(fifo);
        let mut stdout = std::io::stdout().lock();
        writeln!(stdout, "SQLITE_SESSION_READY cell={cell_id}")?;
        stdout.flush()?;

        let mut line = String::new();
        loop {
            line.clear();
            let n = reader.read_line(&mut line)?;
            if n == 0 {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let parts: Vec<&str> = trimmed.split_whitespace().collect();
            match parts.as_slice() {
                ["write", id, start_s, count_s, tag, sync_s] => {
                    let start: i64 = start_s.parse()?;
                    let count: i64 = count_s.parse()?;
                    let sync_after = *sync_s == "1" || *sync_s == "true";
                    let mut failed = false;
                    for k in start..(start + count) {
                        let (val, cksum) = row_payload(k, tag);
                        if let Err(err) = conn.execute(
                            "INSERT OR REPLACE INTO kv (k, tag, val, cksum) VALUES (?1, ?2, ?3, ?4)",
                            params![k, *tag, val, cksum],
                        ) {
                            writeln!(stdout, "SQLITE_SESSION_ERR id={id} row={k} err={err}")?;
                            stdout.flush()?;
                            failed = true;
                            break;
                        }
                        writeln!(stdout, "SQLITE_COMMIT id={id} row={k} tag={tag}")?;
                        stdout.flush()?;
                    }
                    if !failed && sync_after {
                        if let Err(err) = cell.commit(None) {
                            writeln!(stdout, "SQLITE_SESSION_ERR id={id} sync_err={err:?}")?;
                            stdout.flush()?;
                            failed = true;
                        }
                    }
                    let rc = i32::from(failed);
                    writeln!(stdout, "SQLITE_SESSION_DONE id={id} rc={rc}")?;
                    stdout.flush()?;
                }
                ["close", id] => {
                    drop(conn);
                    drop(_reg);
                    db.close()?;
                    writeln!(stdout, "SQLITE_SESSION_DONE id={id} rc=0 closed=1")?;
                    stdout.flush()?;
                    return Ok(());
                }
                _ => {
                    writeln!(stdout, "SQLITE_SESSION_ERR unknown={trimmed:?}")?;
                    stdout.flush()?;
                }
            }
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Subcommand: s3-init (RustFS readiness poll + SigV4 PUT /<bucket>)
    // -------------------------------------------------------------------------

    fn cmd_s3_init(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 4, "{}", usage());
        let host_port = &args[0];
        let bucket = &args[1];
        let access_key = &args[2];
        let secret_key = &args[3];
        let region = args.get(4).map_or("us-east-1", String::as_str);

        // 1. Poll /health/ready up to 60s.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut ready = false;
        while Instant::now() < deadline {
            if let Ok(resp) = http_exchange(
                host_port,
                &format!(
                    "GET /health/ready HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n"
                ),
            ) && resp.status == 200
            {
                ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        ensure!(ready, "RustFS at {host_port} never answered 200 on /health/ready");

        // 2. Create bucket with AWS SigV4 signed PUT /<bucket>.
        let (date_stamp, amz_date) = utc_sigv4_timestamps()?;
        let empty_hash = hex_lower(&sha256(b""));
        let canonical_uri = format!("/{bucket}");
        let canonical_headers =
            format!("host:{host_port}\nx-amz-content-sha256:{empty_hash}\nx-amz-date:{amz_date}\n");
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";
        let canonical_request =
            format!("PUT\n{canonical_uri}\n\n{canonical_headers}\n{signed_headers}\n{empty_hash}");
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex_lower(&sha256(canonical_request.as_bytes()))
        );

        let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));

        let req = format!(
            "PUT {canonical_uri} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             x-amz-content-sha256: {empty_hash}\r\n\
             x-amz-date: {amz_date}\r\n\
             Authorization: AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}\r\n\
             Content-Length: 0\r\n\
             Connection: close\r\n\r\n"
        );
        let resp = http_exchange(host_port, &req)?;
        ensure!(
            resp.status == 200 || resp.status == 204 || resp.status == 409,
            "PUT /{bucket} failed with HTTP {}: {}",
            resp.status,
            resp.body
        );
        println!("S3_INIT_OK endpoint={host_port} bucket={bucket} status={}", resp.status);
        Ok(())
    }

    struct HttpResponse {
        status: u16,
        body: String,
    }

    fn http_exchange(host_port: &str, request: &str) -> Result<HttpResponse> {
        let mut stream =
            TcpStream::connect(host_port).with_context(|| format!("connecting to {host_port}"))?;
        stream.set_read_timeout(Some(Duration::from_secs(10)))?;
        stream.set_write_timeout(Some(Duration::from_secs(10)))?;
        stream.write_all(request.as_bytes())?;
        stream.flush()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;
        let text = String::from_utf8_lossy(&raw);
        let first_line = text.lines().next().ok_or_else(|| anyhow!("empty HTTP response"))?;
        let status: u16 = first_line
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| anyhow!("malformed HTTP status line: {first_line:?}"))?
            .parse()?;
        let body = text.split_once("\r\n\r\n").map_or("", |(_, b)| b).to_owned();
        Ok(HttpResponse { status, body })
    }

    fn utc_sigv4_timestamps() -> Result<(String, String)> {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .context("system clock before UNIX_EPOCH")?
            .as_secs();
        let days = (secs / 86_400) as i64;
        let sod = secs % 86_400;
        let hh = sod / 3600;
        let mm = (sod % 3600) / 60;
        let ss = sod % 60;
        // Howard Hinnant's civil-from-days algorithm.
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = (z - era * 146_097) as u64;
        let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
        let y = (yoe as i64) + era * 400;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = doy - (153 * mp + 2) / 5 + 1;
        let m = if mp < 10 { mp + 3 } else { mp - 9 };
        let year = y + i64::from(m <= 2);
        let date_stamp = format!("{year:04}{m:02}{d:02}");
        let amz_date = format!("{date_stamp}T{hh:02}{mm:02}{ss:02}Z");
        Ok((date_stamp, amz_date))
    }

    // -------------------------------------------------------------------------
    // Minimal pure-Rust FIPS 180-4 SHA-256 and RFC 2104 HMAC-SHA256
    // -------------------------------------------------------------------------

    const SHA256_K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    fn sha256(msg: &[u8]) -> [u8; 32] {
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let bit_len = (msg.len() as u64).wrapping_mul(8);
        let mut padded = Vec::with_capacity(((msg.len() + 9 + 63) / 64) * 64);
        padded.extend_from_slice(msg);
        padded.push(0x80);
        while padded.len() % 64 != 56 {
            padded.push(0);
        }
        padded.extend_from_slice(&bit_len.to_be_bytes());

        for chunk in padded.chunks_exact(64) {
            let mut w = [0u32; 64];
            for (i, word) in chunk.chunks_exact(4).enumerate() {
                w[i] = u32::from_be_bytes(word.try_into().expect("4 bytes"));
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16].wrapping_add(s0).wrapping_add(w[i - 7]).wrapping_add(s1);
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let t1 = hh
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(SHA256_K[i])
                    .wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let t2 = s0.wrapping_add(maj);
                hh = g;
                g = f;
                f = e;
                e = d.wrapping_add(t1);
                d = c;
                c = b;
                b = a;
                a = t1.wrapping_add(t2);
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
            h[5] = h[5].wrapping_add(f);
            h[6] = h[6].wrapping_add(g);
            h[7] = h[7].wrapping_add(hh);
        }

        let mut out = [0u8; 32];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
        let mut block = [0u8; 64];
        if key.len() > 64 {
            let hashed = sha256(key);
            block[..32].copy_from_slice(&hashed);
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = Vec::with_capacity(64 + data.len());
        let mut opad = Vec::with_capacity(64 + 32);
        for b in block {
            ipad.push(b ^ 0x36);
            opad.push(b ^ 0x5c);
        }
        ipad.extend_from_slice(data);
        let inner = sha256(&ipad);
        opad.extend_from_slice(&inner);
        sha256(&opad)
    }

    fn hex_lower(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut s = String::with_capacity(bytes.len() * 2);
        for &b in bytes {
            s.push(HEX[(b >> 4) as usize] as char);
            s.push(HEX[(b & 0xf) as usize] as char);
        }
        s
    }

    // -------------------------------------------------------------------------
    // Direct BlockDevice subcommand: block-op (board 15646)
    // -------------------------------------------------------------------------

    fn fnv1a64(bytes: &[u8]) -> u64 {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        for &b in bytes {
            h ^= u64::from(b);
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
        h
    }

    fn fill_block_pattern(offset: usize, len: usize, seed: u64) -> Vec<u8> {
        let mut out = vec![0u8; len];
        let mut st = seed ^ (offset as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        for (i, b) in out.iter_mut().enumerate() {
            if i % 8 == 0 {
                st = splitmix64(st.wrapping_add(i as u64));
            }
            *b = ((st >> ((i % 8) * 8)) & 0xff) as u8;
        }
        out
    }

    fn open_block_device(
        sock: &PathBuf,
        cell_id: CellId,
        read_only: bool,
    ) -> Result<Arc<block_device::BlockDevice>> {
        let cell = Arc::new(
            CellClient::connect_cell(sock, cell_id)
                .map_err(|e| anyhow!("connect_cell({cell_id}): {e:#}"))?,
        );
        let dev = DeviceHolder::new(
            cladefs::DaemonDevice::new(cell).map_err(|e| anyhow!("DaemonDevice: {e:#}"))?,
        );
        let opts = block_device::Options { max_extent_blocks: 16 };
        if read_only {
            block_device::BlockDevice::open_read_only(dev, opts)
        } else {
            block_device::BlockDevice::open(dev, opts)
        }
    }

    fn cmd_block_op(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 3, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id = parse_cell_id(&args[1])?;
        let op = args[2].as_str();
        match op {
            "write" => {
                ensure!(args.len() >= 6, "block-op SOCK CELL write OFFSET LEN SEED");
                let offset: u64 = args[3].parse()?;
                let len: usize = args[4].parse()?;
                let seed: u64 = args[5].parse()?;
                let data = fill_block_pattern(offset as usize, len, seed);
                let bd = open_block_device(&sock, cell_id, false)?;
                bd.write(offset, &data)?;
                bd.flush()?;
                if let Err(err) = bd.check() {
                    bail!("BLOCK_CHECK_FAILED after write: {err:#}");
                }
                let sz = bd.size()?;
                bd.close()?;
                println!("BLOCK_OP_OK op=write size={sz}");
            }
            "stage-commit" => {
                ensure!(
                    args.len() >= 9,
                    "block-op SOCK CELL stage-commit OFF1 LEN1 SEED1 OFF2 LEN2 SEED2"
                );
                let off1: u64 = args[3].parse()?;
                let len1: usize = args[4].parse()?;
                let seed1: u64 = args[5].parse()?;
                let off2: u64 = args[6].parse()?;
                let len2: usize = args[7].parse()?;
                let seed2: u64 = args[8].parse()?;
                let d1 = fill_block_pattern(off1 as usize, len1, seed1);
                let d2 = fill_block_pattern(off2 as usize, len2, seed2);
                let bd = open_block_device(&sock, cell_id, false)?;
                bd.write(off1, &d1)?;
                bd.stage()?;
                bd.write(off2, &d2)?;
                bd.flush()?;
                if let Err(err) = bd.check() {
                    bail!("BLOCK_CHECK_FAILED after stage-commit: {err:#}");
                }
                let sz = bd.size()?;
                bd.close()?;
                println!("BLOCK_OP_OK op=stage-commit size={sz}");
            }
            "stage-abort" => {
                ensure!(args.len() >= 6, "block-op SOCK CELL stage-abort OFFSET LEN SEED");
                let offset: u64 = args[3].parse()?;
                let len: usize = args[4].parse()?;
                let seed: u64 = args[5].parse()?;
                let data = fill_block_pattern(offset as usize, len, seed);
                let bd = open_block_device(&sock, cell_id, false)?;
                bd.write(offset, &data)?;
                bd.stage()?;
                bd.abort_staged()?;
                if let Err(err) = bd.check() {
                    bail!("BLOCK_CHECK_FAILED after stage-abort: {err:#}");
                }
                let sz = bd.size()?;
                bd.close()?;
                println!("BLOCK_OP_OK op=stage-abort size={sz}");
            }
            "discard" => {
                ensure!(args.len() >= 5, "block-op SOCK CELL discard OFFSET LEN");
                let offset: u64 = args[3].parse()?;
                let len: u64 = args[4].parse()?;
                let bd = open_block_device(&sock, cell_id, false)?;
                bd.discard(offset, len)?;
                bd.flush()?;
                if let Err(err) = bd.check() {
                    bail!("BLOCK_CHECK_FAILED after discard: {err:#}");
                }
                let sz = bd.size()?;
                bd.close()?;
                println!("BLOCK_OP_OK op=discard size={sz}");
            }
            "resize" => {
                ensure!(args.len() >= 4, "block-op SOCK CELL resize NEW_SIZE");
                let new_size: u64 = args[3].parse()?;
                let bd = open_block_device(&sock, cell_id, false)?;
                bd.resize(new_size)?;
                bd.flush()?;
                if let Err(err) = bd.check() {
                    bail!("BLOCK_CHECK_FAILED after resize: {err:#}");
                }
                let sz = bd.size()?;
                bd.close()?;
                println!("BLOCK_OP_OK op=resize size={sz}");
            }
            "read-hash" => {
                let ro_only = has_flag(&args[3..], "--ro-only");
                let bd_ro = open_block_device(&sock, cell_id, true)?;
                if let Err(err) = bd_ro.check() {
                    bail!("BLOCK_CHECK_FAILED ro: {err:#}");
                }
                let sz = bd_ro.size()?;
                let max_read = sz.min(512 * 1024) as usize;
                let mut buf = vec![0u8; max_read];
                let mut pos = 0usize;
                while pos < max_read {
                    let n = bd_ro.read(pos as u64, &mut buf[pos..])?;
                    if n == 0 {
                        break;
                    }
                    pos += n;
                }
                bd_ro.close()?;
                if !ro_only {
                    // Also open writable to exercise orphan/dying-extent crash recovery and check!
                    let bd_rw = open_block_device(&sock, cell_id, false)?;
                    if let Err(err) = bd_rw.check() {
                        bail!("BLOCK_CHECK_FAILED rw: {err:#}");
                    }
                    let sz_rw = bd_rw.size()?;
                    ensure!(sz_rw == sz, "BLOCK_DATA_CORRUPT ro_size={sz} != rw_size={sz_rw}");
                    let mut buf2 = vec![0u8; max_read];
                    let mut pos2 = 0usize;
                    while pos2 < max_read {
                        let n = bd_rw.read(pos2 as u64, &mut buf2[pos2..])?;
                        if n == 0 {
                            break;
                        }
                        pos2 += n;
                    }
                    ensure!(
                        buf[..pos] == buf2[..pos2],
                        "BLOCK_DATA_CORRUPT ro_read != rw_read (len {pos} vs {pos2})"
                    );
                    bd_rw.close()?;
                }
                let mut hashes = Vec::new();
                for chunk in buf[..pos].chunks(BLOCK_SIZE) {
                    hashes.push(format!("{:016x}", fnv1a64(chunk)));
                }
                println!("BLOCK_STATE size={sz} read={pos} blocks={}", hashes.join(","));
            }
            other => bail!("unknown block-op {other:?}"),
        }
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Direct doc-4 GUEST_STREAM fuzzer: stream-fuzz (board 15646)
    // -------------------------------------------------------------------------

    fn doc4_req(type_: u32, flags: u32, unique: u64, args: &[u8], data: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(16 + args.len() + data.len());
        out.extend_from_slice(&type_.to_le_bytes());
        out.extend_from_slice(&flags.to_le_bytes());
        out.extend_from_slice(&unique.to_le_bytes());
        out.extend_from_slice(args);
        out.extend_from_slice(data);
        out
    }

    fn doc4_io_args(cell: u64, seq: u64, offset: u64, len: u32, root_len: u32) -> [u8; 32] {
        let mut b = [0u8; 32];
        b[0..8].copy_from_slice(&cell.to_le_bytes());
        b[8..16].copy_from_slice(&seq.to_le_bytes());
        b[16..24].copy_from_slice(&offset.to_le_bytes());
        b[24..28].copy_from_slice(&len.to_le_bytes());
        b[28..32].copy_from_slice(&root_len.to_le_bytes());
        b
    }

    fn doc4_send(
        s: &mut std::os::unix::net::UnixStream,
        tag: u64,
        readable: &[u8],
        writable: u32,
    ) -> std::io::Result<()> {
        let mut hdr = [0u8; 16];
        hdr[0..8].copy_from_slice(&tag.to_le_bytes());
        hdr[8..12].copy_from_slice(&(readable.len() as u32).to_le_bytes());
        hdr[12..16].copy_from_slice(&writable.to_le_bytes());
        s.write_all(&hdr)?;
        s.write_all(readable)?;
        Ok(())
    }

    fn doc4_recv(s: &mut std::os::unix::net::UnixStream) -> std::io::Result<(u64, Vec<u8>, u32)> {
        let mut hdr = [0u8; 16];
        s.read_exact(&mut hdr)?;
        let tag = u64::from_le_bytes(hdr[0..8].try_into().expect("8 bytes"));
        let written_len = u32::from_le_bytes(hdr[8..12].try_into().expect("4 bytes")) as usize;
        let mut body = vec![0u8; written_len];
        s.read_exact(&mut body)?;
        if body.len() < 8 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("short stream reply written_len={written_len}"),
            ));
        }
        let status =
            u32::from_le_bytes(body[body.len() - 8..body.len() - 4].try_into().expect("4 bytes"));
        body.truncate(body.len() - 8);
        Ok((tag, body, status))
    }

    fn cmd_stream_fuzz(args: &[String]) -> Result<()> {
        use cladefs::extent_requests::protocol as doc4;
        use std::os::fd::AsFd as _;
        use std::os::unix::net::{UnixListener, UnixStream};

        ensure!(args.len() >= 2, "{}", usage());
        let sock = PathBuf::from(&args[0]);
        let cell_id = parse_cell_id(&args[1])?;
        let flags = &args[2..];
        let seed: u64 = flag_val(flags, "--seed")?.unwrap_or("1").parse()?;
        let rounds: u64 = flag_val(flags, "--rounds")?.unwrap_or("4").parse()?;

        let cell = CellClient::connect_cell(&sock, cell_id)
            .map_err(|e| anyhow!("connect_cell({cell_id}): {e:#}"))?;
        let raw_cell = cell.cell();

        let listener_path =
            PathBuf::from(format!("/tmp/gstream-{}-{seed}.sock", std::process::id()));
        // A stale socket of an earlier run, if any: bind fails loudly if it stays.
        let _ = std::fs::remove_file(&listener_path);
        let listener = UnixListener::bind(&listener_path)
            .with_context(|| format!("binding {}", listener_path.display()))?;

        let mut token = [0u8; doc4::STREAM_TOKEN_LEN];
        for (i, b) in token.iter_mut().enumerate() {
            *b = ((seed.wrapping_add(i as u64 * 17)) & 0xff) as u8;
        }
        let ordered_only = seed % 2 == 1;
        cell.guest_stream(ordered_only, false, token, None, false, false, listener.as_fd())
            .map_err(|e| anyhow!("guest_stream: {e}"))?;

        // Duplicate guest_stream MUST fail with EEXIST.
        let dup = cell.guest_stream(false, false, token, None, false, false, listener.as_fd());
        ensure!(
            dup == Err(cladefs::Errno::EEXIST),
            "STREAM_CORRUPT duplicate guest_stream returned {dup:?}, expected EEXIST"
        );
        drop(listener);

        // 1. Wrong-token connection must be rejected cleanly.
        if let Ok(mut bad) = UnixStream::connect(&listener_path) {
            // Not zero: can't fail.
            let _ = bad.set_read_timeout(Some(Duration::from_millis(500)));
            let mut wrong = token;
            wrong[0] ^= 0xff;
            // Hostile: the daemon may hang up first, as it should; the valid stream after is the
            // check.
            let _ = bad.write_all(&wrong);
            let mut probe = [0u8; 1];
            // Hostile: refused either way; the valid stream after is the check.
            let _ = bad.read(&mut probe);
        }

        // 2. Valid stream: INFO + pipelined WRITE/READ/COMMIT/ROOT/FREE/RESERVE/FREEZE/STATS.
        let mut s = UnixStream::connect(&listener_path)?;
        s.set_read_timeout(Some(Duration::from_secs(3)))?;
        s.set_write_timeout(Some(Duration::from_secs(3)))?;
        s.write_all(&token)?;

        let check_ok = |st: u32, op: &str| -> Result<()> {
            if st == 0 {
                return Ok(());
            }
            let is_transient = matches!(
                st as i32,
                x if x == cladefs::Errno::EIO.raw()
                    || x == cladefs::Errno::EAGAIN.raw()
                    || x == cladefs::Errno::ENOSPC.raw()
                    || x == cladefs::Errno::ESTALE.raw()
                    || x == cladefs::Errno::ETIMEDOUT.raw()
            );
            if is_transient {
                // Failing already: a socket path left in /tmp harms no later run.
                let _ = std::fs::remove_file(&listener_path);
                anyhow::bail!("transient {op} status={st}");
            }
            anyhow::bail!("STREAM_CORRUPT {op} status={st}");
        };

        let info_req = doc4_req(doc4::VIRTIO_EXTENT_T_INFO, 0, 1, &[], &[]);
        doc4_send(&mut s, 1, &info_req, 48 + 8)?;
        let (tag, body, status) = doc4_recv(&mut s)?;
        ensure!(tag == 1, "STREAM_CORRUPT INFO tag={tag} status={status}");
        check_ok(status, "INFO")?;
        ensure!(body.len() == 48, "STREAM_CORRUPT INFO len={}", body.len());
        let floor = u64::from_le_bytes(body[32..40].try_into().expect("8 bytes"));
        let next_seq = u64::from_le_bytes(body[24..32].try_into().expect("8 bytes"));
        let mut seq = next_seq.max(floor).max(1);

        // Pipelined burst of writes + reads + root commit + free.
        let mut payloads: Vec<(u64, Vec<u8>)> = Vec::new();
        for r in 0..rounds {
            let data = fill_block_pattern((r as usize) * BLOCK_SIZE, BLOCK_SIZE * 2, seed + r);
            let io = doc4_io_args(raw_cell, seq, 0, data.len() as u32, 0);
            let wreq = doc4_req(doc4::VIRTIO_EXTENT_T_WRITE, 0, 100 + r, &io, &data);
            doc4_send(&mut s, 100 + r, &wreq, 8)?;
            payloads.push((seq, data));
            seq += 1;
        }
        let mut seen_tags = std::collections::BTreeSet::new();
        for _ in 0..rounds {
            let (t, _, st) = doc4_recv(&mut s)?;
            check_ok(st, &format!("pipelined WRITE tag={t}"))?;
            ensure!(seen_tags.insert(t), "STREAM_CORRUPT duplicate reply tag={t}");
        }

        // Slow-reader backpressure: pipeline many reads (including 64 KiB reads) before reading
        // replies to force Writer partial-write handoff & Credit accounting!
        let mut read_tags = std::collections::HashMap::new();
        for (i, (eseq, expected)) in payloads.iter().enumerate() {
            for copy in 0..4u64 {
                let t = 500 + (i as u64) * 10 + copy;
                let io = doc4_io_args(raw_cell, *eseq, 0, expected.len() as u32, 0);
                let rreq = doc4_req(doc4::VIRTIO_EXTENT_T_READ, 0, t, &io, &[]);
                doc4_send(&mut s, t, &rreq, expected.len() as u32 + 8)?;
                read_tags.insert(t, expected.as_slice());
            }
        }
        while !read_tags.is_empty() {
            let (t, body, st) = doc4_recv(&mut s)?;
            check_ok(st, &format!("pipelined READ tag={t}"))?;
            let exp = read_tags
                .remove(&t)
                .ok_or_else(|| anyhow!("STREAM_CORRUPT unexpected READ tag={t}"))?;
            ensure!(body.as_slice() == exp, "STREAM_CORRUPT READ data mismatch on tag={t}");
        }

        // Commit root + read root + FREEZE/thaw + RESERVE + STATS (valid & invalid UTF-8).
        let root_msg = format!("gstream-root-{seed}");
        let mut cargs = [0u8; 8];
        cargs[0..4].copy_from_slice(&(root_msg.len() as u32).to_le_bytes());
        let creq = doc4_req(
            doc4::VIRTIO_EXTENT_T_COMMIT,
            doc4::VIRTIO_EXTENT_COMMIT_UPLOADED | doc4::VIRTIO_EXTENT_COMMIT_ROOT,
            700,
            &cargs,
            root_msg.as_bytes(),
        );
        doc4_send(&mut s, 700, &creq, 8)?;
        let (t, _, st) = doc4_recv(&mut s)?;
        ensure!(t == 700, "STREAM_CORRUPT COMMIT tag={t} status={st}");
        check_ok(st, "COMMIT")?;

        // Read ROOT back and verify exact bytes.
        let rreq = doc4_req(doc4::VIRTIO_EXTENT_T_ROOT, 0, 701, &[], &[]);
        doc4_send(&mut s, 701, &rreq, 4096 + 8 + 8)?;
        let (t, body, st) = doc4_recv(&mut s)?;
        ensure!(t == 701, "STREAM_CORRUPT ROOT tag={t} status={st}");
        check_ok(st, "ROOT")?;
        ensure!(body.len() >= 8, "STREAM_CORRUPT ROOT short body len={}", body.len());
        let rlen =
            u32::from_le_bytes(body[body.len() - 8..body.len() - 4].try_into().expect("4 bytes"))
                as usize;
        ensure!(
            rlen <= body.len() - 8 && &body[..rlen] == root_msg.as_bytes(),
            "STREAM_CORRUPT ROOT mismatch rlen={rlen}"
        );

        // FREEZE + thaw + RESERVE + STATS (valid & invalid).
        let frz = doc4_req(
            doc4::VIRTIO_EXTENT_T_FREEZE,
            doc4::VIRTIO_EXTENT_FREEZE_FROZEN,
            702,
            &[],
            &[],
        );
        doc4_send(&mut s, 702, &frz, 8)?;
        check_ok(doc4_recv(&mut s)?.2, "FREEZE")?;
        let thaw = doc4_req(doc4::VIRTIO_EXTENT_T_FREEZE, 0, 703, &[], &[]);
        doc4_send(&mut s, 703, &thaw, 8)?;
        check_ok(doc4_recv(&mut s)?.2, "THAW")?;
        let resv = doc4_req(doc4::VIRTIO_EXTENT_T_RESERVE, 0, 704, &65536u64.to_le_bytes(), &[]);
        doc4_send(&mut s, 704, &resv, 8)?;
        // Its answer drained: granted or refused (a full disk refuses), either is right here.
        let _ = doc4_recv(&mut s)?;
        let stats_ok =
            doc4_req(doc4::VIRTIO_EXTENT_T_STATS, 0, 705, &1u64.to_le_bytes(), b"seals 1\n");
        doc4_send(&mut s, 705, &stats_ok, 8)?;
        check_ok(doc4_recv(&mut s)?.2, "STATS valid")?;
        let stats_bad =
            doc4_req(doc4::VIRTIO_EXTENT_T_STATS, 0, 706, &1u64.to_le_bytes(), b"bad \xff\n");
        doc4_send(&mut s, 706, &stats_bad, 8)?;
        ensure!(
            doc4_recv(&mut s)?.2 == cladefs::Errno::EINVAL.raw() as u32,
            "STREAM_CORRUPT STATS invalid UTF-8 not refused with EINVAL"
        );

        // 3. Stream-superseding reconnect race while old stream pipelines writes!
        let lp_clone = listener_path.clone();
        let old_seq_base = seq;
        let writer_thread = std::thread::spawn(move || {
            let mut s_old = s;
            let data = vec![0xABu8; BLOCK_SIZE];
            for k in 0..12u64 {
                let io = doc4_io_args(raw_cell, old_seq_base + k, 0, BLOCK_SIZE as u32, 0);
                let wreq = doc4_req(doc4::VIRTIO_EXTENT_T_WRITE, 0, 800 + k, &io, &data);
                if doc4_send(&mut s_old, 800 + k, &wreq, 8).is_err() {
                    break;
                }
            }
        });
        std::thread::sleep(Duration::from_millis(2));
        let mut s2 = UnixStream::connect(&lp_clone)?;
        s2.set_read_timeout(Some(Duration::from_secs(3)))?;
        s2.set_write_timeout(Some(Duration::from_secs(3)))?;
        s2.write_all(&token)?;
        // After superseding, verify root is still intact and new INFO + write + free work!
        doc4_send(&mut s2, 900, &rreq, 4096 + 8 + 8)?;
        let (t, body, st) = doc4_recv(&mut s2)?;
        ensure!(t == 900, "STREAM_CORRUPT post-supersede ROOT tag={t} status={st}");
        check_ok(st, "post-supersede ROOT")?;
        let rlen2 =
            u32::from_le_bytes(body[body.len() - 8..body.len() - 4].try_into().expect("4 bytes"))
                as usize;
        ensure!(
            rlen2 <= body.len() - 8 && &body[..rlen2] == root_msg.as_bytes(),
            "STREAM_CORRUPT post-supersede ROOT mismatch"
        );
        writer_thread.join().map_err(|_| anyhow::anyhow!("the superseded writer panicked"))?;

        // Free one of our extents on s2 and verify ENOENT on subsequent read.
        if let Some((fseq, _)) = payloads.first() {
            let mut fid = [0u8; 16];
            fid[0..8].copy_from_slice(&raw_cell.to_le_bytes());
            fid[8..16].copy_from_slice(&fseq.to_le_bytes());
            let freq = doc4_req(doc4::VIRTIO_EXTENT_T_FREE, 0, 901, &fid, &[]);
            doc4_send(&mut s2, 901, &freq, 8)?;
            check_ok(doc4_recv(&mut s2)?.2, "FREE")?;
            let io = doc4_io_args(raw_cell, *fseq, 0, BLOCK_SIZE as u32, 0);
            let rd = doc4_req(doc4::VIRTIO_EXTENT_T_READ, 0, 902, &io, &[]);
            doc4_send(&mut s2, 902, &rd, BLOCK_SIZE as u32 + 8)?;
            let rd_st = doc4_recv(&mut s2)?.2;
            if rd_st != cladefs::Errno::ENOENT.raw() as u32 {
                check_ok(rd_st, "READ after FREE")?;
                anyhow::bail!("STREAM_CORRUPT READ after FREE returned 0 instead of ENOENT");
            }
        }

        // 4. Hostile framing on s2 (out-of-bounds readable/writable) -> daemon must close s2,
        //    and a fresh reconnect s3 MUST still succeed cleanly!
        let mut bad_hdr = [0u8; 16];
        bad_hdr[0..8].copy_from_slice(&999u64.to_le_bytes());
        bad_hdr[8..12].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
        bad_hdr[12..16].copy_from_slice(&0u32.to_le_bytes());
        // Hostile: the daemon may hang up first, as it should; the reconnect after is the check.
        let _ = s2.write_all(&bad_hdr);
        drop(s2);

        let mut s3 = UnixStream::connect(&listener_path)?;
        s3.set_read_timeout(Some(Duration::from_secs(3)))?;
        s3.set_write_timeout(Some(Duration::from_secs(3)))?;
        s3.write_all(&token)?;
        doc4_send(&mut s3, 1000, &info_req, 48 + 8)?;
        let (t, _, st) = doc4_recv(&mut s3)?;
        ensure!(t == 1000, "STREAM_CORRUPT post-hostile reconnect tag={t} status={st}");
        check_ok(st, "post-hostile reconnect INFO")?;
        drop(s3);
        drop(cell);
        // Cleanup: a socket path gone already, or left in /tmp, harms no later run.
        let _ = std::fs::remove_file(&listener_path);
        println!("STREAM_FUZZ_OK cell={cell_id} seed={seed} rounds={rounds}");
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Pure-Rust tar / raw-disk / memory-image generator: import-gen (board 15647)
    // -------------------------------------------------------------------------

    fn tar_write_octal(field: &mut [u8], val: u64) {
        let width = field.len().saturating_sub(1);
        let s = format!("{val:0width$o}");
        let bytes = s.as_bytes();
        let start = bytes.len().saturating_sub(width);
        field[..width].copy_from_slice(&bytes[start..]);
        if let Some(last) = field.last_mut() {
            *last = 0;
        }
    }

    fn tar_push_header(
        out: &mut Vec<u8>,
        name: &[u8],
        mode: u64,
        uid: u64,
        gid: u64,
        size: u64,
        mtime: u64,
        typeflag: u8,
        linkname: &[u8],
    ) {
        let mut hdr = [0u8; 512];
        let nlen = name.len().min(100);
        hdr[..nlen].copy_from_slice(&name[..nlen]);
        tar_write_octal(&mut hdr[100..108], mode);
        tar_write_octal(&mut hdr[108..116], uid);
        tar_write_octal(&mut hdr[116..124], gid);
        tar_write_octal(&mut hdr[124..136], size);
        tar_write_octal(&mut hdr[136..148], mtime);
        hdr[148..156].fill(b' ');
        hdr[156] = typeflag;
        let llen = linkname.len().min(100);
        hdr[157..157 + llen].copy_from_slice(&linkname[..llen]);
        hdr[257..263].copy_from_slice(b"ustar\0");
        hdr[263..265].copy_from_slice(b"00");
        let cksum: u64 = hdr.iter().map(|&b| u64::from(b)).sum();
        tar_write_octal(&mut hdr[148..155], cksum);
        hdr[155] = b' ';
        out.extend_from_slice(&hdr);
    }

    fn tar_push_padded(out: &mut Vec<u8>, data: &[u8]) {
        out.extend_from_slice(data);
        let rem = data.len() % 512;
        if rem != 0 {
            out.resize(out.len() + (512 - rem), 0);
        }
    }

    fn tar_push_pax(out: &mut Vec<u8>, records: &[(&str, &[u8])]) {
        let mut pax = Vec::new();
        for (k, v) in records {
            let body_len = k.len() + 1 + v.len() + 1;
            let mut total = body_len + 2;
            loop {
                let prefix = format!("{total} ");
                if prefix.len() + body_len == total {
                    pax.extend_from_slice(prefix.as_bytes());
                    pax.extend_from_slice(k.as_bytes());
                    pax.push(b'=');
                    pax.extend_from_slice(v);
                    pax.push(b'\n');
                    break;
                }
                total = prefix.len() + body_len;
            }
        }
        tar_push_header(out, b"PaxHeader", 0o644, 0, 0, pax.len() as u64, 1_700_000_000, b'x', b"");
        tar_push_padded(out, &pax);
    }

    fn tar_push_file(out: &mut Vec<u8>, name: &str, mode: u64, data: &[u8], pax: &[(&str, &[u8])]) {
        if !pax.is_empty() {
            tar_push_pax(out, pax);
        }
        tar_push_header(
            out,
            name.as_bytes(),
            mode,
            0,
            0,
            data.len() as u64,
            1_700_000_000,
            b'0',
            b"",
        );
        tar_push_padded(out, data);
    }

    fn tar_push_dir(out: &mut Vec<u8>, name: &str, mode: u64, pax: &[(&str, &[u8])]) {
        if !pax.is_empty() {
            tar_push_pax(out, pax);
        }
        tar_push_header(out, name.as_bytes(), mode, 0, 0, 0, 1_700_000_000, b'5', b"");
    }

    fn tar_push_symlink(out: &mut Vec<u8>, name: &str, target: &str, pax: &[(&str, &[u8])]) {
        if !pax.is_empty() {
            tar_push_pax(out, pax);
        }
        tar_push_header(
            out,
            name.as_bytes(),
            0o777,
            0,
            0,
            0,
            1_700_000_000,
            b'2',
            target.as_bytes(),
        );
    }

    fn tar_push_hardlink(out: &mut Vec<u8>, name: &str, target: &str) {
        tar_push_header(
            out,
            name.as_bytes(),
            0o644,
            0,
            0,
            0,
            1_700_000_000,
            b'1',
            target.as_bytes(),
        );
    }

    fn tar_finish(out: &mut Vec<u8>) {
        out.resize(out.len() + 1024, 0);
    }

    fn cmd_import_gen(args: &[String]) -> Result<()> {
        ensure!(!args.is_empty(), "{}", usage());
        let out_path = PathBuf::from(&args[0]);
        let flags = &args[1..];
        let kind = flag_val(flags, "--kind")?.unwrap_or("valid-ext4");
        let seed: u64 = flag_val(flags, "--seed")?.unwrap_or("1").parse()?;

        match kind {
            "raw-disk" => {
                let mut f = std::fs::File::create(&out_path)?;
                let mut img = vec![0u8; 64 * 1024];
                let pat = fill_block_pattern(0, 8192, seed);
                img[0..8192].copy_from_slice(&pat);
                img[40960..49152].copy_from_slice(&pat);
                f.write_all(&img)?;
                f.sync_all()?;
            }
            "mem-img" => {
                let mut f = std::fs::File::create(&out_path)?;
                let pat = fill_block_pattern(0, 256 * 1024, seed);
                f.write_all(&pat)?;
                f.sync_all()?;
            }
            _ => {
                let mut tar = Vec::new();
                let body = format!("payload-seed-{seed}\n").repeat(8);
                match kind {
                    "valid-ext4" => {
                        tar_push_dir(&mut tar, "etc/", 0o755, &[]);
                        tar_push_file(&mut tar, "etc/hello.txt", 0o644, body.as_bytes(), &[]);
                        tar_push_file(&mut tar, "etc/zero.bin", 0o600, &[], &[]);
                        tar_push_symlink(&mut tar, "etc/link", "hello.txt", &[]);
                        tar_push_hardlink(&mut tar, "etc/hard", "etc/hello.txt");
                        tar_finish(&mut tar);
                    }
                    "xattrs" => {
                        tar_push_dir(
                            &mut tar,
                            "d/",
                            0o755,
                            &[("SCHILY.xattr.user.dirtag", b"dirval"), ("atime", b"1700001234")],
                        );
                        tar_push_file(
                            &mut tar,
                            "d/f.txt",
                            0o644,
                            body.as_bytes(),
                            &[
                                ("SCHILY.xattr.user.k1", b"val-with-spaces; # -f/etc/passwd"),
                                ("SCHILY.xattr.user.semicolon;name", b"v2"),
                                ("atime", b"1700005678"),
                            ],
                        );
                        // Also test symlink with atime / xattr (dangling & live) to probe debugfs!
                        tar_push_symlink(
                            &mut tar,
                            "d/live_sym",
                            "f.txt",
                            &[("atime", b"1700009999")],
                        );
                        tar_push_symlink(
                            &mut tar,
                            "d/dangle_sym",
                            "/nonexistent/target",
                            &[("atime", b"1700009998")],
                        );
                        tar_finish(&mut tar);
                    }
                    "symlinks" => {
                        tar_push_dir(&mut tar, "s/", 0o755, &[]);
                        tar_push_file(&mut tar, "s/target.txt", 0o644, body.as_bytes(), &[]);
                        tar_push_symlink(&mut tar, "s/rel", "target.txt", &[]);
                        tar_push_symlink(&mut tar, "s/abs", "/s/target.txt", &[]);
                        tar_push_symlink(&mut tar, "s/dangle", "../missing", &[]);
                        tar_push_symlink(&mut tar, "s/loop_a", "loop_b", &[]);
                        tar_push_symlink(&mut tar, "s/loop_b", "loop_a", &[]);
                        tar_finish(&mut tar);
                    }
                    "hardlinks" => {
                        tar_push_dir(&mut tar, "h/", 0o755, &[]);
                        tar_push_file(
                            &mut tar,
                            "h/orig",
                            0o755,
                            body.as_bytes(),
                            &[("SCHILY.xattr.user.hl", b"shared")],
                        );
                        tar_push_hardlink(&mut tar, "h/hl1", "h/orig");
                        tar_push_hardlink(&mut tar, "h/hl2", "h/orig");
                        tar_finish(&mut tar);
                    }
                    "whiteouts" => {
                        tar_push_dir(&mut tar, "w/", 0o755, &[]);
                        tar_push_file(&mut tar, "w/keep.txt", 0o644, b"keep", &[]);
                        tar_push_file(&mut tar, "w/gone.txt", 0o644, b"gone", &[]);
                        tar_push_file(&mut tar, "w/.wh.gone.txt", 0o644, &[], &[]);
                        tar_push_dir(&mut tar, "w/sub/", 0o755, &[]);
                        tar_push_file(&mut tar, "w/sub/old.txt", 0o644, b"old", &[]);
                        tar_push_file(&mut tar, "w/sub/.wh..wh..opq", 0o644, &[], &[]);
                        tar_push_file(&mut tar, "w/sub/new.txt", 0o644, b"new", &[]);
                        tar_finish(&mut tar);
                    }
                    "special-names" => {
                        tar_push_dir(&mut tar, "sp/", 0o755, &[]);
                        tar_push_file(
                            &mut tar,
                            "sp/with space;semi#hash.txt",
                            0o644,
                            body.as_bytes(),
                            &[("SCHILY.xattr.user.sp", b"ok")],
                        );
                        tar_push_file(&mut tar, "sp/-dashfile", 0o644, b"dash", &[]);
                        tar_push_file(&mut tar, "sp/'singlequote'", 0o644, b"sq", &[]);
                        tar_push_file(
                            &mut tar,
                            "sp/has_dollar_$file",
                            0o644,
                            b"dlr",
                            &[("atime", b"1700001111")],
                        );
                        tar_finish(&mut tar);
                    }
                    "sparse" => {
                        tar_push_dir(&mut tar, "big/", 0o755, &[]);
                        let mut big = vec![0u8; 256 * 1024];
                        big[0..16].copy_from_slice(b"HEAD-SPARSE-FILE");
                        big[256 * 1024 - 16..].copy_from_slice(b"TAIL-SPARSE-FILE");
                        tar_push_file(&mut tar, "big/sparse.bin", 0o644, &big, &[]);
                        tar_finish(&mut tar);
                    }
                    "hostile-trunc" => {
                        tar_push_dir(&mut tar, "bad/", 0o755, &[]);
                        tar_push_file(&mut tar, "bad/cut.bin", 0o644, &vec![0x42u8; 8192], &[]);
                        // Deliberately truncate mid-file to test clean refusal without panic/leak.
                        tar.truncate(tar.len().saturating_sub(2048));
                    }
                    "sparse-huge" => {
                        // Adversarial PAX sparse file declaring a 1 GiB real size with tiny data
                        // (tests huge sparse OOM defenses like board 15283).
                        tar_push_dir(&mut tar, "sp/", 0o755, &[]);
                        tar_push_file(
                            &mut tar,
                            "sp/huge.bin",
                            0o644,
                            b"TINY",
                            &[
                                ("GNU.sparse.major", b"1"),
                                ("GNU.sparse.minor", b"0"),
                                ("GNU.sparse.name", b"sp/huge.bin"),
                                ("GNU.sparse.realsize", b"1073741824"),
                            ],
                        );
                        tar_finish(&mut tar);
                    }
                    "oci-adversarial" => {
                        // Real OCI image layout directory with whiteouts, opaque dir, and symlink
                        // escape attempt (tests OciImage::open / layer extraction, board 15182).
                        let _ = std::fs::remove_dir_all(&out_path);
                        let blobs = out_path.join("blobs/sha256");
                        std::fs::create_dir_all(&blobs)?;
                        std::fs::write(
                            out_path.join("oci-layout"),
                            r#"{"imageLayoutVersion":"1.0.0"}"#,
                        )?;
                        let mut layer = Vec::new();
                        tar_push_dir(&mut layer, "etc/", 0o755, &[]);
                        tar_push_file(&mut layer, "etc/ok.txt", 0o644, body.as_bytes(), &[]);
                        tar_push_symlink(&mut layer, "etc/escape", "../../../../etc/passwd", &[]);
                        tar_push_file(&mut layer, "etc/.wh.gone", 0o644, &[], &[]);
                        tar_push_dir(&mut layer, "var/", 0o755, &[]);
                        tar_push_file(&mut layer, "var/.wh..wh..opq", 0o644, &[], &[]);
                        tar_push_file(&mut layer, "var/fresh.txt", 0o644, b"fresh", &[]);
                        tar_finish(&mut layer);
                        let layer_sha = hex_lower(&sha256(&layer));
                        std::fs::write(blobs.join(&layer_sha), &layer)?;
                        let cfg = format!(
                            r#"{{"architecture":"arm64","os":"linux","rootfs":{{"type":"layers","diff_ids":["sha256:{layer_sha}"]}}}}"#
                        );
                        let cfg_sha = hex_lower(&sha256(cfg.as_bytes()));
                        std::fs::write(blobs.join(&cfg_sha), cfg.as_bytes())?;
                        let manifest = format!(
                            r#"{{"schemaVersion":2,"mediaType":"application/vnd.oci.image.manifest.v1+json","config":{{"mediaType":"application/vnd.oci.image.config.v1+json","digest":"sha256:{cfg_sha}","size":{}}},"layers":[{{"mediaType":"application/vnd.oci.image.layer.v1.tar","digest":"sha256:{layer_sha}","size":{}}}]}}"#,
                            cfg.len(),
                            layer.len()
                        );
                        let man_sha = hex_lower(&sha256(manifest.as_bytes()));
                        std::fs::write(blobs.join(&man_sha), manifest.as_bytes())?;
                        let index = format!(
                            r#"{{"schemaVersion":2,"manifests":[{{"mediaType":"application/vnd.oci.image.manifest.v1+json","digest":"sha256:{man_sha}","size":{}}}]}}"#,
                            manifest.len()
                        );
                        std::fs::write(out_path.join("index.json"), index.as_bytes())?;
                        println!("IMPORT_GEN_OK kind={kind} path={}", out_path.display());
                        return Ok(());
                    }
                    other => bail!("unknown import-gen kind {other:?}"),
                }
                std::fs::write(&out_path, &tar)?;
            }
        }
        println!("IMPORT_GEN_OK kind={kind} path={}", out_path.display());
        Ok(())
    }

    // -------------------------------------------------------------------------
    // Coverage-guided chaos exploration: chaos-agent (on hosts) & chaos-oracle (on driver)
    // -------------------------------------------------------------------------

    const DAEMON_LOG_PATH: &str = "/tmp/logs/cladefsd.log";
    const GRPC_SOCK_PATH: &str = "/run/cladefsd/control.sock";
    const VMS_SOCK_PATH: &str = "/run/cladefsd/vms.sock";

    // -------------------------------------------------------------------------
    // Batch 3 board-bug-driven helpers: shred-oracle, emfile-flood,
    // stalled-client, and tamper-file.
    // -------------------------------------------------------------------------

    fn cmd_shred_oracle(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 3, "usage: shred-oracle VMS_SOCK CELL_ID SEED [--tenant T]");
        let sock = PathBuf::from(&args[0]);
        let cell_str = &args[1];
        let cell_id: CellId = parse_cell_id(cell_str)?;
        let seed: u64 = args[2].parse().context("parsing SEED")?;
        let shred_tenant = flag_val(&args[3..], "--tenant")?;

        let cell = CellClient::connect_cell(&sock, cell_id)
            .with_context(|| format!("shred-oracle connect {cell_id}"))?;
        let info = cell.info().context("shred-oracle info")?;
        let seq = info.next_sequence.max(info.sequence_floor);
        let payload = build_extent_payload(seed, cell.cell(), seq, 2);
        cell.write(
            ExtentId { cell: cell.cell(), sequence: seq },
            0,
            &[VolatileSlice::from(payload.as_slice())],
        )
        .context("shred-oracle pre-shred write")?;
        cell.commit(Some(b"shred-oracle-v1")).context("shred-oracle pre-shred commit")?;

        // Sanity: verify pre-shred read returns exact plaintext.
        let mut buf = vec![0u8; payload.len()];
        cell.read(
            ExtentId { cell: cell.cell(), sequence: seq },
            0,
            &mut [VolatileSliceMut::from(buf.as_mut_slice())],
        )
        .context("shred-oracle pre-shred read")?;
        ensure!(buf == payload, "shred-oracle pre-shred plaintext mismatch");

        // Keep `cell` LIVE while shredding the cell (or tenant) through cladefsctl!
        let status = if let Some(tenant) = shred_tenant {
            Command::new("cladefsctl")
                .args(["--timeout", "2", "shred-tenant", tenant])
                .status()
                .context("spawning cladefsctl shred-tenant")?
        } else {
            Command::new("cladefsctl")
                .args(["--timeout", "2", "shred-cell", cell_str])
                .status()
                .context("spawning cladefsctl shred-cell")?
        };
        if !status.success() {
            // Transient partition or bucket error during shred is allowed; exit 2 (non-fatal).
            std::process::exit(2);
        }

        // Negative security oracle: ALREADY-OPEN handle MUST refuse read & commit after shred!
        buf.fill(0);
        if cell
            .read(
                ExtentId { cell: cell.cell(), sequence: seq },
                0,
                &mut [VolatileSliceMut::from(buf.as_mut_slice())],
            )
            .is_ok()
            && buf == payload
        {
            bail!(
                "SHRED_LEAK_CORRUPT live CellClient still read pre-shred plaintext for {cell_str} after shred!"
            );
        }
        let next_payload = build_extent_payload(seed + 1, cell.cell(), seq + 1, 1);
        if cell
            .write(
                ExtentId { cell: cell.cell(), sequence: seq + 1 },
                0,
                &[VolatileSlice::from(next_payload.as_slice())],
            )
            .is_ok()
            && cell.commit(Some(b"shred-oracle-after")).is_ok()
        {
            bail!(
                "SHRED_LEAK_CORRUPT live CellClient committed new data to {cell_str} after shred!"
            );
        }
        // Fresh handle MUST also refuse reading pre-shred plaintext!
        if let Ok(fresh) = CellClient::connect_cell(&sock, cell_id) {
            buf.fill(0);
            if fresh
                .read(
                    ExtentId { cell: fresh.cell(), sequence: seq },
                    0,
                    &mut [VolatileSliceMut::from(buf.as_mut_slice())],
                )
                .is_ok()
                && buf == payload
            {
                bail!(
                    "SHRED_LEAK_CORRUPT fresh CellClient still read pre-shred plaintext for {cell_str} after shred!"
                );
            }
        }
        println!("SHRED_ORACLE_OK cell={cell_str} tenant={}", shred_tenant.unwrap_or("-"));
        Ok(())
    }

    fn cmd_emfile_flood(args: &[String]) -> Result<()> {
        use std::os::unix::net::UnixStream;
        ensure!(args.len() >= 3, "usage: emfile-flood VMS_SOCK COUNT HOLD_MS");
        let sock = PathBuf::from(&args[0]);
        let count: usize = args[1].parse().context("parsing COUNT")?;
        let hold_ms: u64 = args[2].parse().context("parsing HOLD_MS")?;
        let mut conns = Vec::with_capacity(count);
        for _ in 0..count {
            match UnixStream::connect(&sock) {
                Ok(s) => conns.push(s),
                // Refused (descriptors out, its backlog full): the flood's end; `opened` says how
                // far it got.
                Err(_) => break,
            }
        }
        let opened = conns.len();
        std::thread::sleep(Duration::from_millis(hold_ms));
        drop(conns);
        println!("EMFILE_FLOOD_OK opened={opened} target={count}");
        Ok(())
    }

    fn cmd_stalled_client(args: &[String]) -> Result<()> {
        use std::os::unix::net::UnixStream;
        ensure!(args.len() >= 2, "usage: stalled-client VMS_SOCK HOLD_MS");
        let sock = PathBuf::from(&args[0]);
        let hold_ms: u64 = args[1].parse().context("parsing HOLD_MS")?;
        let mut s = UnixStream::connect(&sock)
            .with_context(|| format!("stalled-client connect {}", sock.display()))?;
        // Write a partial frame header and never finish or read (hostile stalled peer).
        let _ = s.write_all(&[0x40, 0x00, 0x00, 0x00, 0x01, 0x02]);
        // Hostile stalled peer: the daemon may hang up first, as it should.
        let _ = s.flush();
        std::thread::sleep(Duration::from_millis(hold_ms));
        Ok(())
    }

    fn collect_matching_files(dir: &std::path::Path, pattern: &str, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.is_dir() {
                collect_matching_files(&path, pattern, out);
            } else if meta.is_file() && meta.len() > 0 {
                let s = path.to_string_lossy();
                if pattern == "*" || s.contains(pattern) {
                    out.push(path);
                }
            }
        }
    }

    fn cmd_tamper_file(args: &[String]) -> Result<()> {
        use std::io::Seek as _;
        ensure!(args.len() >= 4, "usage: tamper-file TARGET_DIR PATTERN MODE SEED");
        let dir = PathBuf::from(&args[0]);
        let pattern = &args[1];
        let mode = args[2].as_str();
        let seed: u64 = args[3].parse().context("parsing SEED")?;

        let mut files = Vec::new();
        collect_matching_files(&dir, pattern, &mut files);
        files.sort();
        if files.is_empty() {
            println!("TAMPER_NO_MATCH dir={} pattern={pattern}", dir.display());
            return Ok(());
        }
        let target = &files[(seed as usize) % files.len()];
        let mut f = OpenOptions::new().read(true).write(true).open(target)?;
        let orig_len = f.metadata()?.len();
        let mut data = Vec::new();
        f.read_to_end(&mut data)?;
        match mode {
            "bitflip" => {
                if !data.is_empty() {
                    let idxs = [
                        (seed as usize) % data.len(),
                        data.len() / 2,
                        data.len().saturating_sub(1),
                        data.len().saturating_sub(8),
                    ];
                    for i in idxs {
                        if i < data.len() {
                            data[i] ^= 0xa5 ^ ((seed & 0xff) as u8);
                        }
                    }
                    f.seek(std::io::SeekFrom::Start(0))?;
                    f.write_all(&data)?;
                }
            }
            "truncate" => {
                let new_len = match seed % 5 {
                    0 => 0,
                    1 => 1.min(orig_len),
                    2 => 7.min(orig_len),
                    3 => (orig_len / 2).max(1).min(orig_len),
                    _ => orig_len.saturating_sub(1),
                };
                f.set_len(new_len)?;
            }
            "ff-edge" => {
                let spots = [
                    0usize,
                    8,
                    16,
                    data.len() / 2,
                    data.len().saturating_sub(16),
                    data.len().saturating_sub(8),
                ];
                for off in spots {
                    for b in 0..8 {
                        if off + b < data.len() {
                            data[off + b] = 0xff;
                        }
                    }
                }
                f.seek(std::io::SeekFrom::Start(0))?;
                f.write_all(&data)?;
            }
            "zero" => {
                let start = if seed % 2 == 0 { 0 } else { data.len().saturating_sub(4096) };
                let end = (start + 4096).min(data.len());
                for b in &mut data[start..end] {
                    *b = 0;
                }
                f.seek(std::io::SeekFrom::Start(0))?;
                f.write_all(&data)?;
            }
            other => bail!("unknown tamper mode {other:?}"),
        }
        f.sync_all().with_context(|| format!("syncing {}", target.display()))?;
        println!("TAMPER_FILE_OK path={} mode={mode} orig_len={orig_len}", target.display());
        Ok(())
    }

    fn s3_uri_encode(s: &str, encode_slash: bool) -> String {
        let mut out = String::with_capacity(s.len());
        for b in s.bytes() {
            let unreserved = b.is_ascii_alphanumeric()
                || matches!(b, b'-' | b'_' | b'.' | b'~')
                || (!encode_slash && b == b'/');
            if unreserved {
                out.push(b as char);
            } else {
                out.push_str(&format!("%{b:02X}"));
            }
        }
        out
    }

    fn decode_http_chunked(mut body: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        while let Some(pos) = body.windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&body[..pos]).unwrap_or("").trim();
            let hex = line.split(';').next().unwrap_or("");
            let Ok(len) = usize::from_str_radix(hex, 16) else {
                break;
            };
            body = &body[pos + 2..];
            if len == 0 || body.len() < len {
                break;
            }
            out.extend_from_slice(&body[..len]);
            body = &body[len..];
            if body.starts_with(b"\r\n") {
                body = &body[2..];
            }
        }
        out
    }

    fn s3_signed_exchange(
        host_port: &str,
        method: &str,
        canonical_uri: &str,
        canonical_query: &str,
        payload: &[u8],
    ) -> Result<(u16, Vec<u8>)> {
        let access_key = "cladefstest";
        let secret_key = "cladefstestsecret";
        let region = "us-east-1";
        let (date_stamp, amz_date) = utc_sigv4_timestamps()?;
        let payload_hash = hex_lower(&sha256(payload));
        let canonical_headers = format!(
            "host:{host_port}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n"
        );
        let signed_headers = "host;x-amz-content-sha256;x-amz-date";
        let canonical_request = format!(
            "{method}\n{canonical_uri}\n{canonical_query}\n{canonical_headers}\n{signed_headers}\n{payload_hash}"
        );
        let scope = format!("{date_stamp}/{region}/s3/aws4_request");
        let string_to_sign = format!(
            "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
            hex_lower(&sha256(canonical_request.as_bytes()))
        );
        let k_date = hmac_sha256(format!("AWS4{secret_key}").as_bytes(), date_stamp.as_bytes());
        let k_region = hmac_sha256(&k_date, region.as_bytes());
        let k_service = hmac_sha256(&k_region, b"s3");
        let k_signing = hmac_sha256(&k_service, b"aws4_request");
        let signature = hex_lower(&hmac_sha256(&k_signing, string_to_sign.as_bytes()));
        let target = if canonical_query.is_empty() {
            canonical_uri.to_owned()
        } else {
            format!("{canonical_uri}?{canonical_query}")
        };
        let header = format!(
            "{method} {target} HTTP/1.1\r\n\
             Host: {host_port}\r\n\
             x-amz-content-sha256: {payload_hash}\r\n\
             x-amz-date: {amz_date}\r\n\
             Authorization: AWS4-HMAC-SHA256 Credential={access_key}/{scope}, SignedHeaders={signed_headers}, Signature={signature}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            payload.len()
        );
        let mut stream =
            TcpStream::connect(host_port).with_context(|| format!("s3 connect {host_port}"))?;
        stream.set_read_timeout(Some(Duration::from_secs(5)))?;
        stream.set_write_timeout(Some(Duration::from_secs(5)))?;
        stream.write_all(header.as_bytes())?;
        if !payload.is_empty() {
            stream.write_all(payload)?;
        }
        stream.flush()?;
        let mut raw = Vec::new();
        stream.read_to_end(&mut raw)?;
        let Some(split) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
            bail!("malformed HTTP response from {host_port}");
        };
        let hdr_str = String::from_utf8_lossy(&raw[..split]);
        let first_line = hdr_str.lines().next().unwrap_or("");
        let status: u16 = first_line
            .split_whitespace()
            .nth(1)
            .ok_or_else(|| anyhow!("bad status line {first_line:?}"))?
            .parse()?;
        let chunked = hdr_str.to_ascii_lowercase().contains("transfer-encoding: chunked");
        let body_slice = &raw[split + 4..];
        let body = if chunked { decode_http_chunked(body_slice) } else { body_slice.to_vec() };
        Ok((status, body))
    }

    fn cmd_s3_tamper(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 5, "usage: s3-tamper HOST:PORT BUCKET CELL_ID MODE SEED");
        let host_port = &args[0];
        let bucket = &args[1];
        let cell_str = &args[2];
        let mode = args[3].as_str();
        let seed: u64 = args[4].parse().context("parsing SEED")?;

        // Format prefix matching cladefs's layout: tenants/{tenant:013}/cells/{cell:013}/
        let (t_part, c_part) =
            cell_str.split_once('/').ok_or_else(|| anyhow!("bad CELL_ID {cell_str}"))?;
        let prefix = format!("tenants/{t_part:0>13}/cells/{c_part:0>13}/");
        let query = format!("list-type=2&prefix={}", s3_uri_encode(&prefix, true));
        let (st, xml_bytes) =
            s3_signed_exchange(host_port, "GET", &format!("/{bucket}"), &query, b"")?;
        if st != 200 {
            println!("S3_TAMPER_LIST_ERR status={st}");
            return Ok(());
        }
        let xml = String::from_utf8_lossy(&xml_bytes);
        let mut keys = Vec::new();
        let mut rest = xml.as_ref();
        while let Some(a) = rest.find("<Key>") {
            rest = &rest[a + 5..];
            if let Some(b) = rest.find("</Key>") {
                keys.push(rest[..b].to_owned());
                rest = &rest[b + 6..];
            } else {
                break;
            }
        }
        keys.sort();
        if keys.is_empty() {
            println!("S3_TAMPER_NO_KEYS prefix={prefix}");
            return Ok(());
        }
        let key = &keys[(seed as usize) % keys.len()];
        let uri = format!("/{bucket}/{}", s3_uri_encode(key, false));
        let (gst, mut data) = s3_signed_exchange(host_port, "GET", &uri, "", b"")?;
        if gst != 200 || data.is_empty() {
            println!("S3_TAMPER_GET_ERR status={gst} key={key}");
            return Ok(());
        }
        let orig_len = data.len();
        match mode {
            "bitflip" => {
                for idx in [
                    (seed as usize) % data.len(),
                    data.len() / 2,
                    data.len().saturating_sub(1),
                    data.len().saturating_sub(8),
                ] {
                    if idx < data.len() {
                        data[idx] ^= 0x5a ^ ((seed & 0xff) as u8);
                    }
                }
            }
            "truncate" => {
                let new_len = match seed % 5 {
                    0 => 0,
                    1 => 1.min(orig_len),
                    2 => 7.min(orig_len),
                    3 => (orig_len / 2).max(1).min(orig_len),
                    _ => orig_len.saturating_sub(1),
                };
                data.truncate(new_len);
            }
            "ff-edge" => {
                for off in [
                    0usize,
                    8,
                    16,
                    data.len() / 2,
                    data.len().saturating_sub(16),
                    data.len().saturating_sub(8),
                ] {
                    for b in 0..8 {
                        if off + b < data.len() {
                            data[off + b] = 0xff;
                        }
                    }
                }
            }
            "zero" => {
                let start = if seed % 2 == 0 { 0 } else { data.len().saturating_sub(512) };
                let end = (start + 512).min(data.len());
                for b in &mut data[start..end] {
                    *b = 0;
                }
            }
            other => bail!("unknown s3-tamper mode {other:?}"),
        }
        let (pst, _) = s3_signed_exchange(host_port, "PUT", &uri, "", &data)?;
        println!(
            "S3_TAMPER_PUT_OK key={key} mode={mode} orig_len={orig_len} new_len={} status={pst}",
            data.len()
        );
        Ok(())
    }

    fn find_daemon_panic_line() -> Option<String> {
        // Not there yet (no daemon started), or unreadable for now: none this time; asked again at
        // the next health check, and the host audit at the end fails on a log it can't read.
        // Read lossily: a byte not UTF-8 (a line torn by a crash) must not hide a panic after it.
        let Ok(bytes) = std::fs::read(DAEMON_LOG_PATH) else {
            return None;
        };
        let text = String::from_utf8_lossy(&bytes);
        for line in text.lines() {
            if line.contains("panicked at")
                || line.contains("BUGGIFY VIOLATION")
                || line.contains("SIGSEGV")
                || line.contains("SIGABRT")
                || line.contains("fatal runtime error")
                || line.contains("assertion failed")
                || line.contains("assertion `")
            {
                return Some(line.to_owned());
            }
        }
        None
    }

    fn cmd_chaos_agent(args: &[String]) -> Result<()> {
        ensure!(args.len() == 1, "{}", usage());
        let listen_addr = &args[0];

        // Background panic/violation watchdog so crashes even during partitions fail immediately.
        std::thread::spawn(|| {
            loop {
                if let Some(line) = find_daemon_panic_line() {
                    bucket_cell::buggify::falsim_device::always_fail("cladefsd_panic", &line);
                    eprintln!("CHAOS_AGENT_PANIC_DETECTED: {line}");
                    std::thread::sleep(Duration::from_secs(5));
                }
                std::thread::sleep(Duration::from_millis(200));
            }
        });

        let listener = TcpListener::bind(listen_addr)
            .with_context(|| format!("binding chaos-agent on {listen_addr}"))?;
        println!("CHAOS_AGENT_READY addr={listen_addr}");
        // No one reads stdout: the agent serves all the same.
        let _ = std::io::stdout().flush();

        for incoming in listener.incoming() {
            let Ok(stream) = incoming else {
                continue;
            };
            std::thread::spawn(move || {
                // A connection's failure is its client's: it reads no reply, which it takes for
                // unreachable.
                let _ = handle_agent_conn(stream);
            });
        }
        Ok(())
    }

    fn handle_agent_conn(mut stream: TcpStream) -> Result<()> {
        // Not zero: can't fail.
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        // Not zero: can't fail.
        let _ = stream.set_write_timeout(Some(Duration::from_secs(30)));
        let mut line = String::new();
        {
            let mut reader = BufReader::new(&stream);
            reader.read_line(&mut line)?;
        }
        let req = line.trim_end_matches(['\r', '\n']);
        if req == "HEALTH" {
            if let Some(panic_line) = find_daemon_panic_line() {
                bucket_cell::buggify::falsim_device::always_fail("cladefsd_panic", &panic_line);
                writeln!(stream, "PANIC {panic_line}")?;
            } else if std::path::Path::new(GRPC_SOCK_PATH).exists()
                && std::path::Path::new(VMS_SOCK_PATH).exists()
            {
                writeln!(stream, "OK")?;
            } else {
                writeln!(stream, "STARTING")?;
            }
            stream.flush()?;
            return Ok(());
        }
        if let Some(rest) = req.strip_prefix("EXEC ") {
            let Some((timeout_str, shell_cmd)) = rest.split_once(' ') else {
                writeln!(stream, "RC 2 12\nbad EXEC req")?;
                return Ok(());
            };
            let timeout_ms: u64 = timeout_str.parse().unwrap_or(5000);
            let path_env = std::env::var_os("PATH")
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| "/app/bin:/bin:/falsim/tools:/falsim/tools/bin".into());
            let mut child = Command::new("/bin/sh")
                .arg("-c")
                .arg(shell_cmd)
                .env("CLADEFSD_GRPC", GRPC_SOCK_PATH)
                .env("AWS_ACCESS_KEY_ID", "cladefstest")
                .env("AWS_SECRET_ACCESS_KEY", "cladefstestsecret")
                .env("AWS_REGION", "us-east-1")
                .env("AWS_DEFAULT_REGION", "us-east-1")
                .env("AWS_ENDPOINT", "http://10.0.0.1:9000")
                .env("AWS_ALLOW_HTTP", "true")
                .env("PATH", path_env)
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()?;

            let mut stdout_pipe = child.stdout.take();
            let mut stderr_pipe = child.stderr.take();
            let t_out = std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(ref mut p) = stdout_pipe {
                    // Its output cut short: for diagnostics alone; the verdict is its exit status.
                    let _ = p.read_to_end(&mut buf);
                }
                buf
            });
            let t_err = std::thread::spawn(move || {
                let mut buf = Vec::new();
                if let Some(ref mut p) = stderr_pipe {
                    // Its output cut short: for diagnostics alone; the verdict is its exit status.
                    let _ = p.read_to_end(&mut buf);
                }
                buf
            });

            let deadline = Instant::now() + Duration::from_millis(timeout_ms);
            let status = loop {
                if let Some(st) = child.try_wait()? {
                    break Some(st);
                }
                if Instant::now() >= deadline {
                    // Exited already: nothing to kill; answered as a timeout.
                    let _ = child.kill();
                    // Reaped already, or killed just now: answered as a timeout.
                    let _ = child.wait();
                    break None;
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            let mut combined = t_out.join().unwrap_or_default();
            let err_bytes = t_err.join().unwrap_or_default();
            if !err_bytes.is_empty() {
                if !combined.is_empty() && !combined.ends_with(b"\n") {
                    combined.push(b'\n');
                }
                combined.extend_from_slice(&err_bytes);
            }
            if combined.len() > 32 * 1024 {
                combined.truncate(32 * 1024);
            }
            match status {
                Some(st) => {
                    let rc = st.code().unwrap_or(128);
                    writeln!(stream, "RC {rc} {}", combined.len())?;
                    stream.write_all(&combined)?;
                }
                None => {
                    writeln!(stream, "TIMEOUT {}", combined.len())?;
                    stream.write_all(&combined)?;
                }
            }
            stream.flush()?;
            return Ok(());
        }
        writeln!(stream, "RC 2 11\nunknown cmd")?;
        stream.flush()?;
        Ok(())
    }

    fn cmd_chaos_oracle(args: &[String]) -> Result<()> {
        ensure!(args.len() >= 2, "{}", usage());
        let host_a = args[0].clone();
        let host_b = args[1].clone();
        let flags = &args[2..];
        let ops: u64 = flag_val(flags, "--ops")?.unwrap_or("24").parse()?;
        let suite = flag_val(flags, "--suite")?.unwrap_or("mixed").to_owned();
        let budget_ms: u64 = flag_val(flags, "--budget-ms")?.unwrap_or("3500").parse()?;
        falsim_harness::chaos_oracle::run(falsim_harness::chaos_oracle::ChaosOracleOptions {
            host_a,
            host_b,
            ops,
            suite,
            budget_ms,
        })
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn transient_block_op_error_reexported() {
            assert!(falsim_harness::chaos_oracle::is_transient_block_op_error(
                "BLOCK_OP_FAIL op=read-hash err=reading block 0: EIO"
            ));
            assert!(!falsim_harness::chaos_oracle::is_transient_block_op_error(
                "DATA_LOSS_CORRUPT: EIO"
            ));
        }
    }
}
