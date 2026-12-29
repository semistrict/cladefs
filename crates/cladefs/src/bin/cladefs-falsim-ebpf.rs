// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zero-dependency guest eBPF ELF64 + BTF loader for Falsim exploration.
//!
//! Loads `cladefs_detectors.bpf.o`, resolves `R_BPF_64_64` section-map references and
//! `R_BPF_64_32` `/dev/falsim-cov` kfunc BTF IDs against `/sys/kernel/btf/vmlinux`, attaches
//! all `fentry/*`, `fexit/*`, and `raw_tp/*` programs via `SYS_bpf`, writes a ready marker
//! file, and stays resident holding the BPF link FDs across snapshot rewinds.

#![cfg(target_os = "linux")]

use std::collections::HashMap;
use std::env;
use std::ffi::CString;
use std::fs;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

const DEFAULT_OBJ_PATH: &str = "/lib/cladefs_detectors.bpf.o";
const DEFAULT_BTF_PATH: &str = "/sys/kernel/btf/vmlinux";

// Linux UAPI `enum bpf_cmd` values.
const BPF_MAP_CREATE: libc::c_int = 0;
const BPF_MAP_UPDATE_ELEM: libc::c_int = 2;
const BPF_PROG_LOAD: libc::c_int = 5;
const BPF_RAW_TRACEPOINT_OPEN: libc::c_int = 17;
const BPF_MAP_FREEZE: libc::c_int = 22;

// Linux UAPI BPF map/program/attach types and flags.
const BPF_MAP_TYPE_ARRAY: u32 = 2;
const BPF_F_RDONLY_PROG: u32 = 1 << 7;
const BPF_ANY: u64 = 0;
const BPF_PROG_TYPE_RAW_TRACEPOINT: u32 = 17;
const BPF_PROG_TYPE_TRACING: u32 = 26;
const BPF_TRACE_FENTRY: u32 = 24;
const BPF_TRACE_FEXIT: u32 = 25;
const BPF_PSEUDO_MAP_VALUE: u8 = 2;
const BPF_PSEUDO_KFUNC_CALL: u8 = 2;

// ELF64 + BPF relocation constants.
const SHT_SYMTAB: u32 = 2;
const SHT_RELA: u32 = 4;
const SHT_REL: u32 = 9;
const R_BPF_64_64: u32 = 1;
const R_BPF_64_32: u32 = 10;

// Linux UAPI BTF header and kind constants.
const BTF_MAGIC: u16 = 0xeb9f;
const BTF_VERSION: u8 = 1;
const BTF_KIND_INT: u32 = 1;
const BTF_KIND_ARRAY: u32 = 3;
const BTF_KIND_STRUCT: u32 = 4;
const BTF_KIND_UNION: u32 = 5;
const BTF_KIND_ENUM: u32 = 6;
const BTF_KIND_FUNC: u32 = 12;
const BTF_KIND_FUNC_PROTO: u32 = 13;
const BTF_KIND_VAR: u32 = 14;
const BTF_KIND_DATASEC: u32 = 15;
const BTF_KIND_DECL_TAG: u32 = 17;
const BTF_KIND_ENUM64: u32 = 19;

// Fixed size of the `bpf_attr` syscall buffer (larger than Linux 7.4's union bpf_attr).
const BPF_ATTR_LEN: usize = 256;

// Offsets inside `struct cladefs_ebpf_cfg` in `tools/falsim/ebpf/cladefs_detectors.bpf.c`.
const CFG_OFF_ENABLED: usize = 0;
const CFG_OFF_FAIL_BUFFERED_WRITE: usize = 4;
const CFG_OFF_BUFFERED_WRITE_MIN_BYTES: usize = 8;
const CFG_OFF_FAIL_BUFFERED_READ: usize = 12;
const CFG_OFF_FAIL_KVM_RETRY_STORM: usize = 16;
const CFG_OFF_KVM_RETRY_STORM_THRESHOLD: usize = 20;
const CFG_OFF_FAIL_JOURNAL_ABORT: usize = 24;
const CFG_MIN_SIZE: usize = 28;

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::Release);
}

#[derive(Debug, Clone)]
struct CliConfig {
    obj_path: PathBuf,
    btf_path: PathBuf,
    ready_file: Option<PathBuf>,
    fail_buffered_write: bool,
    buffered_write_fail_min_bytes: u32,
    fail_buffered_read: bool,
    fail_kvm_retry_storm: bool,
    kvm_retry_storm_threshold: u32,
    fail_journal_abort: bool,
    require_btf: bool,
    check_only: bool,
}

impl Default for CliConfig {
    fn default() -> Self {
        Self {
            obj_path: PathBuf::from(DEFAULT_OBJ_PATH),
            btf_path: PathBuf::from(DEFAULT_BTF_PATH),
            ready_file: None,
            fail_buffered_write: false,
            buffered_write_fail_min_bytes: 512,
            fail_buffered_read: false,
            fail_kvm_retry_storm: false,
            kvm_retry_storm_threshold: 256,
            fail_journal_abort: false,
            require_btf: false,
            check_only: false,
        }
    }
}

fn parse_args<I>(args: I) -> Result<CliConfig, String>
where
    I: IntoIterator<Item = String>,
{
    let mut cfg = CliConfig::default();
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--obj" => {
                let val = iter.next().ok_or_else(|| "missing value for --obj".to_owned())?;
                cfg.obj_path = PathBuf::from(val);
            }
            "--btf" => {
                let val = iter.next().ok_or_else(|| "missing value for --btf".to_owned())?;
                cfg.btf_path = PathBuf::from(val);
            }
            "--ready" => {
                let val = iter.next().ok_or_else(|| "missing value for --ready".to_owned())?;
                cfg.ready_file = Some(PathBuf::from(val));
            }
            "--fail-buffered-write" => cfg.fail_buffered_write = true,
            "--buffered-write-fail-min-bytes" => {
                let val = iter.next().ok_or_else(|| {
                    "missing value for --buffered-write-fail-min-bytes".to_owned()
                })?;
                cfg.buffered_write_fail_min_bytes = val.parse::<u32>().map_err(|_| {
                    format!("invalid --buffered-write-fail-min-bytes value \"{val}\"")
                })?;
            }
            "--fail-buffered-read" => cfg.fail_buffered_read = true,
            "--fail-kvm-retry-storm" => cfg.fail_kvm_retry_storm = true,
            "--kvm-retry-storm-threshold" => {
                let val = iter
                    .next()
                    .ok_or_else(|| "missing value for --kvm-retry-storm-threshold".to_owned())?;
                cfg.kvm_retry_storm_threshold = val
                    .parse::<u32>()
                    .map_err(|_| format!("invalid --kvm-retry-storm-threshold value \"{val}\""))?;
            }
            "--fail-journal-abort" => cfg.fail_journal_abort = true,
            "--require-btf" => cfg.require_btf = true,
            "--check-only" => cfg.check_only = true,
            other => {
                return Err(format!(
                    "unknown argument \"{other}\"; usage: cladefs-falsim-ebpf [--obj PATH] [--btf PATH] [--ready PATH] [--fail-buffered-write] [--buffered-write-fail-min-bytes N] [--fail-buffered-read] [--fail-kvm-retry-storm] [--kvm-retry-storm-threshold N] [--fail-journal-abort] [--require-btf] [--check-only]"
                ));
            }
        }
    }
    Ok(cfg)
}

fn read_u16_le(buf: &[u8], off: usize) -> Result<u16, String> {
    let slice = buf
        .get(off..off.checked_add(2).ok_or_else(|| "u16 offset overflow".to_owned())?)
        .ok_or_else(|| format!("truncated u16 at offset {off}"))?;
    let mut arr = [0u8; 2];
    arr.copy_from_slice(slice);
    Ok(u16::from_le_bytes(arr))
}

fn read_u32_le(buf: &[u8], off: usize) -> Result<u32, String> {
    let slice = buf
        .get(off..off.checked_add(4).ok_or_else(|| "u32 offset overflow".to_owned())?)
        .ok_or_else(|| format!("truncated u32 at offset {off}"))?;
    let mut arr = [0u8; 4];
    arr.copy_from_slice(slice);
    Ok(u32::from_le_bytes(arr))
}

fn read_u64_le(buf: &[u8], off: usize) -> Result<u64, String> {
    let slice = buf
        .get(off..off.checked_add(8).ok_or_else(|| "u64 offset overflow".to_owned())?)
        .ok_or_else(|| format!("truncated u64 at offset {off}"))?;
    let mut arr = [0u8; 8];
    arr.copy_from_slice(slice);
    Ok(u64::from_le_bytes(arr))
}

fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
    if let Some(dst) = buf.get_mut(off..off.saturating_add(4)) {
        dst.copy_from_slice(&val.to_le_bytes());
    }
}

fn write_u64_le(buf: &mut [u8], off: usize, val: u64) {
    if let Some(dst) = buf.get_mut(off..off.saturating_add(8)) {
        dst.copy_from_slice(&val.to_le_bytes());
    }
}

fn read_cstr(table: &[u8], off: usize) -> Result<&str, String> {
    let tail = table.get(off..).ok_or_else(|| format!("string offset {off} out of range"))?;
    let end = tail.iter().position(|&b| b == 0).unwrap_or(tail.len());
    std::str::from_utf8(&tail[..end]).map_err(|e| format!("invalid UTF-8 string at {off}: {e}"))
}

fn btf_type_extra_size(kind: u32, vlen: usize) -> Result<usize, String> {
    let mul = |unit: usize| -> Result<usize, String> {
        vlen.checked_mul(unit).ok_or_else(|| "BTF vlen overflow".to_owned())
    };
    match kind {
        BTF_KIND_INT => Ok(4),
        BTF_KIND_ARRAY => Ok(12),
        BTF_KIND_STRUCT | BTF_KIND_UNION => mul(12),
        BTF_KIND_ENUM => mul(8),
        BTF_KIND_FUNC_PROTO => mul(8),
        BTF_KIND_VAR => Ok(4),
        BTF_KIND_DATASEC => mul(12),
        BTF_KIND_DECL_TAG => Ok(4),
        BTF_KIND_ENUM64 => mul(12),
        _ => Ok(0),
    }
}

/// Parses `/sys/kernel/btf/vmlinux` into a map of kernel function name -> BTF type ID.
fn parse_btf_funcs(btf: &[u8]) -> Result<HashMap<String, u32>, String> {
    if btf.len() < 24 {
        return Err("vmlinux BTF smaller than header".to_owned());
    }
    let magic = read_u16_le(btf, 0)?;
    let version = btf[2];
    let hdr_len = read_u32_le(btf, 4)? as usize;
    let type_off = read_u32_le(btf, 8)? as usize;
    let type_len = read_u32_le(btf, 12)? as usize;
    let str_off = read_u32_le(btf, 16)? as usize;
    let str_len = read_u32_le(btf, 20)? as usize;

    if magic != BTF_MAGIC || version != BTF_VERSION {
        return Err(format!("invalid vmlinux BTF header: magic={magic:#x} version={version}"));
    }
    let type_start =
        hdr_len.checked_add(type_off).ok_or_else(|| "BTF type_off overflow".to_owned())?;
    let type_end =
        type_start.checked_add(type_len).ok_or_else(|| "BTF type_len overflow".to_owned())?;
    let str_start =
        hdr_len.checked_add(str_off).ok_or_else(|| "BTF str_off overflow".to_owned())?;
    let str_end =
        str_start.checked_add(str_len).ok_or_else(|| "BTF str_len overflow".to_owned())?;
    if type_end > btf.len() || str_end > btf.len() {
        return Err("truncated vmlinux BTF sections".to_owned());
    }

    let strings = &btf[str_start..str_end];
    let mut funcs = HashMap::new();
    let mut pos = type_start;
    let mut id: u32 = 1;

    while let Some(next_hdr) = pos.checked_add(12) {
        if next_hdr > type_end {
            break;
        }
        let name_off = read_u32_le(btf, pos)? as usize;
        let info = read_u32_le(btf, pos + 4)?;
        let kind = (info >> 24) & 0x1f;
        let vlen = (info & 0xffff) as usize;

        if kind == BTF_KIND_FUNC && name_off < strings.len() {
            if let Ok(name) = read_cstr(strings, name_off) {
                if !name.is_empty() {
                    funcs.entry(name.to_owned()).or_insert(id);
                }
            }
        }
        let extra = btf_type_extra_size(kind, vlen)?;
        let step = 12usize.checked_add(extra).ok_or_else(|| "BTF step overflow".to_owned())?;
        let next_pos = pos.checked_add(step).ok_or_else(|| "BTF pos overflow".to_owned())?;
        if next_pos > type_end {
            break;
        }
        pos = next_pos;
        id = id.checked_add(1).ok_or_else(|| "BTF id overflow".to_owned())?;
    }
    Ok(funcs)
}

#[derive(Debug, Clone)]
struct ElfSection {
    name: String,
    sh_type: u32,
    sh_offset: usize,
    sh_size: usize,
    sh_link: u32,
    sh_info: u32,
}

#[derive(Debug, Clone)]
struct ElfSymbol {
    name: String,
    st_shndx: u16,
    st_value: u64,
}

#[derive(Debug, Clone)]
struct ElfRel {
    r_offset: u64,
    sym_idx: usize,
    r_type: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum AttachKind {
    Fentry(String),
    Fexit(String),
    RawTp(String),
}

#[derive(Debug, Clone)]
struct BpfProgSpec {
    sec_name: String,
    attach: AttachKind,
    insns: Vec<u8>,
    rels: Vec<ElfRel>,
}

#[derive(Debug, Clone)]
struct DataSecSpec {
    sec_idx: usize,
    is_rodata: bool,
    is_data: bool,
    bytes: Vec<u8>,
}

#[derive(Debug, Clone)]
struct ParsedBpfElf {
    data_secs: Vec<DataSecSpec>,
    progs: Vec<BpfProgSpec>,
    syms: Vec<ElfSymbol>,
    cfg_sym: Option<(usize, usize)>,
}

fn classify_prog_section(sec_name: &str) -> Option<AttachKind> {
    if let Some(func) = sec_name.strip_prefix("fentry/") {
        if !func.is_empty() {
            return Some(AttachKind::Fentry(func.to_owned()));
        }
    }
    if let Some(func) = sec_name.strip_prefix("fexit/") {
        if !func.is_empty() {
            return Some(AttachKind::Fexit(func.to_owned()));
        }
    }
    if let Some(tp) = sec_name.strip_prefix("raw_tp/") {
        if !tp.is_empty() {
            return Some(AttachKind::RawTp(tp.to_owned()));
        }
    }
    None
}

fn parse_bpf_elf(elf: &[u8]) -> Result<ParsedBpfElf, String> {
    if elf.len() < 64 || &elf[0..4] != b"\x7fELF" {
        return Err("BPF object is not a valid ELF64 file".to_owned());
    }
    if elf[4] != 2 || elf[5] != 1 {
        return Err("BPF object must be 64-bit little-endian ELF".to_owned());
    }
    let e_shoff = read_u64_le(elf, 40)? as usize;
    let e_shentsize = read_u16_le(elf, 58)? as usize;
    let e_shnum = read_u16_le(elf, 60)? as usize;
    let e_shstrndx = read_u16_le(elf, 62)? as usize;
    if e_shoff == 0 || e_shnum == 0 || e_shentsize < 64 || e_shstrndx >= e_shnum {
        return Err("BPF ELF has invalid section header table".to_owned());
    }

    let sh_table_end = e_shnum
        .checked_mul(e_shentsize)
        .and_then(|n| e_shoff.checked_add(n))
        .ok_or_else(|| "ELF section header overflow".to_owned())?;
    if sh_table_end > elf.len() {
        return Err("ELF section header table truncated".to_owned());
    }

    let shstr_hdr = e_shoff + e_shstrndx * e_shentsize;
    let shstr_off = read_u64_le(elf, shstr_hdr + 24)? as usize;
    let shstr_size = read_u64_le(elf, shstr_hdr + 32)? as usize;
    let shstr_end =
        shstr_off.checked_add(shstr_size).ok_or_else(|| "ELF shstrtab overflow".to_owned())?;
    let shstr = elf.get(shstr_off..shstr_end).ok_or_else(|| "ELF shstrtab truncated".to_owned())?;

    let mut sections = Vec::with_capacity(e_shnum);
    for idx in 0..e_shnum {
        let base = e_shoff + idx * e_shentsize;
        let sh_name = read_u32_le(elf, base)? as usize;
        let sh_type = read_u32_le(elf, base + 4)?;
        let sh_offset = read_u64_le(elf, base + 24)? as usize;
        let sh_size = read_u64_le(elf, base + 32)? as usize;
        let sh_link = read_u32_le(elf, base + 40)?;
        let sh_info = read_u32_le(elf, base + 44)?;
        let name = read_cstr(shstr, sh_name)?.to_owned();
        sections.push(ElfSection { name, sh_type, sh_offset, sh_size, sh_link, sh_info });
    }

    let symtab = sections
        .iter()
        .find(|s| s.sh_type == SHT_SYMTAB)
        .ok_or_else(|| "BPF ELF missing SHT_SYMTAB".to_owned())?;
    let strtab_sec = sections
        .get(symtab.sh_link as usize)
        .ok_or_else(|| "BPF ELF symtab sh_link out of range".to_owned())?;
    let strtab_end = strtab_sec
        .sh_offset
        .checked_add(strtab_sec.sh_size)
        .ok_or_else(|| "ELF strtab overflow".to_owned())?;
    let strtab = elf
        .get(strtab_sec.sh_offset..strtab_end)
        .ok_or_else(|| "ELF strtab truncated".to_owned())?;

    let symtab_end = symtab
        .sh_offset
        .checked_add(symtab.sh_size)
        .ok_or_else(|| "ELF symtab overflow".to_owned())?;
    if symtab_end > elf.len() || symtab.sh_size % 24 != 0 {
        return Err("ELF symtab truncated or misaligned".to_owned());
    }
    let nsyms = symtab.sh_size / 24;
    let mut syms = Vec::with_capacity(nsyms);
    let mut cfg_sym = None;
    for s in 0..nsyms {
        let base = symtab.sh_offset + s * 24;
        let st_name = read_u32_le(elf, base)? as usize;
        let st_shndx = read_u16_le(elf, base + 6)?;
        let st_value = read_u64_le(elf, base + 8)?;
        let name = read_cstr(strtab, st_name)?.to_owned();
        if name == "cfg" {
            cfg_sym = Some((st_shndx as usize, st_value as usize));
        }
        syms.push(ElfSymbol { name, st_shndx, st_value });
    }

    let mut data_secs = Vec::new();
    for (idx, sec) in sections.iter().enumerate() {
        let is_rodata = sec.name.starts_with(".rodata");
        let is_data = sec.name == ".data";
        let is_bss = sec.name == ".bss";
        if !is_rodata && !is_data && !is_bss {
            continue;
        }
        let bytes = if is_bss {
            vec![0u8; sec.sh_size]
        } else {
            let end = sec
                .sh_offset
                .checked_add(sec.sh_size)
                .ok_or_else(|| format!("section {} overflow", sec.name))?;
            elf.get(sec.sh_offset..end)
                .ok_or_else(|| format!("section {} truncated", sec.name))?
                .to_vec()
        };
        data_secs.push(DataSecSpec { sec_idx: idx, is_rodata, is_data, bytes });
    }

    let mut rels_by_target: HashMap<usize, Vec<ElfRel>> = HashMap::new();
    for sec in &sections {
        if sec.sh_type == SHT_RELA {
            return Err(format!("unsupported SHT_RELA section {}", sec.name));
        }
        if sec.sh_type != SHT_REL {
            continue;
        }
        let end = sec
            .sh_offset
            .checked_add(sec.sh_size)
            .ok_or_else(|| format!("rel section {} overflow", sec.name))?;
        if end > elf.len() || sec.sh_size % 16 != 0 {
            return Err(format!("rel section {} truncated", sec.name));
        }
        let target = sec.sh_info as usize;
        let entry = rels_by_target.entry(target).or_default();
        for r in 0..(sec.sh_size / 16) {
            let base = sec.sh_offset + r * 16;
            let r_offset = read_u64_le(elf, base)?;
            let r_info = read_u64_le(elf, base + 8)?;
            let sym_idx = (r_info >> 32) as usize;
            let r_type = (r_info & 0xffff_ffff) as u32;
            entry.push(ElfRel { r_offset, sym_idx, r_type });
        }
    }

    let mut progs = Vec::new();
    for (idx, sec) in sections.iter().enumerate() {
        let Some(attach) = classify_prog_section(&sec.name) else {
            continue;
        };
        if sec.sh_size == 0 || sec.sh_size % 8 != 0 {
            return Err(format!("program section {} has invalid size {}", sec.name, sec.sh_size));
        }
        let end = sec
            .sh_offset
            .checked_add(sec.sh_size)
            .ok_or_else(|| format!("program section {} overflow", sec.name))?;
        let insns = elf
            .get(sec.sh_offset..end)
            .ok_or_else(|| format!("program section {} truncated", sec.name))?
            .to_vec();
        let rels = rels_by_target.remove(&idx).unwrap_or_default();
        progs.push(BpfProgSpec { sec_name: sec.name.clone(), attach, insns, rels });
    }

    Ok(ParsedBpfElf { data_secs, progs, syms, cfg_sym })
}

fn sys_bpf(cmd: libc::c_int, attr: &[u8; BPF_ATTR_LEN]) -> io::Result<libc::c_int> {
    // SAFETY: `attr` is a valid zero-initialized BPF attribute buffer of size `BPF_ATTR_LEN`.
    let rc = unsafe { libc::syscall(libc::SYS_bpf, cmd, attr.as_ptr(), BPF_ATTR_LEN) };
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc as libc::c_int) }
}

fn create_section_map(data: &[u8], is_rodata: bool) -> Result<OwnedFd, String> {
    let val_size = data.len().max(1);
    let val_size_u32 = u32::try_from(val_size).map_err(|_| "section map too large".to_owned())?;

    let mut attr = [0u8; BPF_ATTR_LEN];
    write_u32_le(&mut attr, 0, BPF_MAP_TYPE_ARRAY);
    write_u32_le(&mut attr, 4, 4);
    write_u32_le(&mut attr, 8, val_size_u32);
    write_u32_le(&mut attr, 12, 1);
    if is_rodata {
        write_u32_le(&mut attr, 16, BPF_F_RDONLY_PROG);
    }

    let raw_fd = sys_bpf(BPF_MAP_CREATE, &attr)
        .map_err(|e| format!("BPF_MAP_CREATE(size={val_size}, ro={is_rodata}): {e}"))?;
    // SAFETY: `BPF_MAP_CREATE` returned a fresh valid file descriptor.
    let map_fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    let mut init = vec![0u8; val_size];
    init[..data.len()].copy_from_slice(data);
    let key: u32 = 0;

    let mut update_attr = [0u8; BPF_ATTR_LEN];
    write_u32_le(&mut update_attr, 0, map_fd.as_raw_fd() as u32);
    write_u64_le(&mut update_attr, 8, (&key as *const u32) as u64);
    write_u64_le(&mut update_attr, 16, init.as_ptr() as u64);
    write_u64_le(&mut update_attr, 24, BPF_ANY);
    sys_bpf(BPF_MAP_UPDATE_ELEM, &update_attr)
        .map_err(|e| format!("BPF_MAP_UPDATE_ELEM(size={val_size}): {e}"))?;

    if is_rodata {
        let mut freeze_attr = [0u8; BPF_ATTR_LEN];
        write_u32_le(&mut freeze_attr, 0, map_fd.as_raw_fd() as u32);
        sys_bpf(BPF_MAP_FREEZE, &freeze_attr).map_err(|e| format!("BPF_MAP_FREEZE: {e}"))?;
    }
    Ok(map_fd)
}

fn patch_program_insns(
    prog: &BpfProgSpec,
    syms: &[ElfSymbol],
    map_fds: &HashMap<usize, RawFd>,
    btf_funcs: &HashMap<String, u32>,
) -> Result<Vec<u8>, String> {
    let mut insns = prog.insns.clone();
    let insn_cnt = insns.len() / 8;

    for rel in &prog.rels {
        let idx = (rel.r_offset / 8) as usize;
        if rel.r_offset % 8 != 0 || idx >= insn_cnt {
            return Err(format!(
                "relocation offset {} out of range in {}",
                rel.r_offset, prog.sec_name
            ));
        }
        let sym = syms.get(rel.sym_idx).ok_or_else(|| {
            format!("relocation symbol {} out of range in {}", rel.sym_idx, prog.sec_name)
        })?;
        let off = idx * 8;

        match rel.r_type {
            R_BPF_64_64 => {
                if idx + 1 >= insn_cnt {
                    return Err(format!("R_BPF_64_64 at last insn in {}", prog.sec_name));
                }
                let &mfd = map_fds.get(&(sym.st_shndx as usize)).ok_or_else(|| {
                    format!(
                        "missing map for section {} (symbol {}) in {}",
                        sym.st_shndx, sym.name, prog.sec_name
                    )
                })?;
                let existing_imm = read_u32_le(&insns, off + 4)?;
                let sym_val = u32::try_from(sym.st_value)
                    .map_err(|_| format!("symbol {} offset overflow", sym.name))?;
                let map_off = existing_imm.wrapping_add(sym_val);
                insns[off + 1] = (insns[off + 1] & 0x0f) | (BPF_PSEUDO_MAP_VALUE << 4);
                write_u32_le(&mut insns, off + 4, mfd as u32);
                write_u32_le(&mut insns, off + 8 + 4, map_off);
            }
            R_BPF_64_32 => {
                let &btf_id = btf_funcs.get(&sym.name).ok_or_else(|| {
                    format!(
                        "kfunc {} not found in vmlinux BTF (used by {})",
                        sym.name, prog.sec_name
                    )
                })?;
                insns[off + 1] = (insns[off + 1] & 0x0f) | (BPF_PSEUDO_KFUNC_CALL << 4);
                // Clear `off` (2 bytes at off + 2) for vmlinux BTF (module index 0).
                insns[off + 2] = 0;
                insns[off + 3] = 0;
                write_u32_le(&mut insns, off + 4, btf_id);
            }
            other => {
                return Err(format!(
                    "unsupported BPF reloc type {other} for symbol {} in {}",
                    sym.name, prog.sec_name
                ));
            }
        }
    }
    Ok(insns)
}

fn load_and_attach_prog(
    prog: &BpfProgSpec,
    syms: &[ElfSymbol],
    map_fds: &HashMap<usize, RawFd>,
    btf_funcs: &HashMap<String, u32>,
) -> Result<Option<(OwnedFd, OwnedFd)>, String> {
    let (prog_type, expected_attach_type, attach_btf_id, raw_tp_name) = match &prog.attach {
        AttachKind::Fentry(func) => match btf_funcs.get(func) {
            Some(&id) => (BPF_PROG_TYPE_TRACING, BPF_TRACE_FENTRY, id, None),
            None => return Ok(None),
        },
        AttachKind::Fexit(func) => match btf_funcs.get(func) {
            Some(&id) => (BPF_PROG_TYPE_TRACING, BPF_TRACE_FEXIT, id, None),
            None => return Ok(None),
        },
        AttachKind::RawTp(tp) => {
            let trace_sym = format!("__bpf_trace_{tp}");
            if !btf_funcs.contains_key(&trace_sym) {
                return Ok(None);
            }
            (BPF_PROG_TYPE_RAW_TRACEPOINT, 0, 0, Some(tp.as_str()))
        }
    };

    let insns = patch_program_insns(prog, syms, map_fds, btf_funcs)?;
    let insn_cnt = u32::try_from(insns.len() / 8)
        .map_err(|_| format!("program {} too large", prog.sec_name))?;
    let license = CString::new("GPL").map_err(|e| format!("license CString: {e}"))?;
    let mut log_buf = vec![0u8; 65_536];

    let mut load_attr = [0u8; BPF_ATTR_LEN];
    write_u32_le(&mut load_attr, 0, prog_type);
    write_u32_le(&mut load_attr, 4, insn_cnt);
    write_u64_le(&mut load_attr, 8, insns.as_ptr() as u64);
    write_u64_le(&mut load_attr, 16, license.as_ptr() as u64);
    write_u32_le(&mut load_attr, 24, 1);
    write_u32_le(&mut load_attr, 28, log_buf.len() as u32);
    write_u64_le(&mut load_attr, 32, log_buf.as_mut_ptr() as u64);
    write_u32_le(&mut load_attr, 68, expected_attach_type);
    write_u32_le(&mut load_attr, 108, attach_btf_id);

    let prog_raw = match sys_bpf(BPF_PROG_LOAD, &load_attr) {
        Ok(fd) => fd,
        Err(err) => {
            let nul = log_buf.iter().position(|&b| b == 0).unwrap_or(log_buf.len());
            let log = String::from_utf8_lossy(&log_buf[..nul]);
            return Err(format!("BPF_PROG_LOAD({}) failed: {err}\n{log}", prog.sec_name));
        }
    };
    // SAFETY: `BPF_PROG_LOAD` returned a fresh valid file descriptor.
    let prog_fd = unsafe { OwnedFd::from_raw_fd(prog_raw) };

    let tp_cstr = raw_tp_name
        .map(|s| CString::new(s).map_err(|e| format!("raw_tp CString: {e}")))
        .transpose()?;
    let mut open_attr = [0u8; BPF_ATTR_LEN];
    if let Some(ref c) = tp_cstr {
        write_u64_le(&mut open_attr, 0, c.as_ptr() as u64);
    }
    write_u32_le(&mut open_attr, 8, prog_fd.as_raw_fd() as u32);

    let link_raw = sys_bpf(BPF_RAW_TRACEPOINT_OPEN, &open_attr)
        .map_err(|e| format!("BPF_RAW_TRACEPOINT_OPEN({}) failed: {e}", prog.sec_name))?;
    // SAFETY: `BPF_RAW_TRACEPOINT_OPEN` returned a fresh valid file descriptor.
    let link_fd = unsafe { OwnedFd::from_raw_fd(link_raw) };

    Ok(Some((prog_fd, link_fd)))
}

fn write_ready_marker(path: &Path, attached: usize, skipped: usize) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create ready dir {}: {e}", parent.display()))?;
        }
    }
    let tmp = path.with_extension("ready.tmp");
    let body = format!("attached={attached} skipped={skipped}\n");
    fs::write(&tmp, body).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    fs::rename(&tmp, path)
        .map_err(|e| format!("rename {} -> {}: {e}", tmp.display(), path.display()))?;
    Ok(())
}

fn apply_cfg_overrides(
    sec: &mut DataSecSpec,
    cfg_off: usize,
    cli: &CliConfig,
) -> Result<(), String> {
    let end =
        cfg_off.checked_add(CFG_MIN_SIZE).ok_or_else(|| "cfg symbol offset overflow".to_owned())?;
    if end > sec.bytes.len() {
        return Err(format!(
            "cfg symbol at +{cfg_off} exceeds .data section size {}",
            sec.bytes.len()
        ));
    }
    write_u32_le(&mut sec.bytes, cfg_off + CFG_OFF_ENABLED, 1);
    write_u32_le(
        &mut sec.bytes,
        cfg_off + CFG_OFF_FAIL_BUFFERED_WRITE,
        u32::from(cli.fail_buffered_write),
    );
    write_u32_le(
        &mut sec.bytes,
        cfg_off + CFG_OFF_BUFFERED_WRITE_MIN_BYTES,
        cli.buffered_write_fail_min_bytes,
    );
    write_u32_le(
        &mut sec.bytes,
        cfg_off + CFG_OFF_FAIL_BUFFERED_READ,
        u32::from(cli.fail_buffered_read),
    );
    write_u32_le(
        &mut sec.bytes,
        cfg_off + CFG_OFF_FAIL_KVM_RETRY_STORM,
        u32::from(cli.fail_kvm_retry_storm),
    );
    write_u32_le(
        &mut sec.bytes,
        cfg_off + CFG_OFF_KVM_RETRY_STORM_THRESHOLD,
        cli.kvm_retry_storm_threshold,
    );
    write_u32_le(
        &mut sec.bytes,
        cfg_off + CFG_OFF_FAIL_JOURNAL_ABORT,
        u32::from(cli.fail_journal_abort),
    );
    Ok(())
}

fn run(cli: CliConfig) -> Result<(), String> {
    let elf_bytes = fs::read(&cli.obj_path)
        .map_err(|e| format!("read BPF object {}: {e}", cli.obj_path.display()))?;
    let mut parsed = parse_bpf_elf(&elf_bytes)?;
    if parsed.progs.is_empty() {
        return Err(format!("no BPF programs found in {}", cli.obj_path.display()));
    }

    if cli.check_only {
        println!(
            "cladefs-falsim-ebpf: parsed {} programs and {} data sections from {}",
            parsed.progs.len(),
            parsed.data_secs.len(),
            cli.obj_path.display()
        );
        return Ok(());
    }

    let btf_bytes = match fs::read(&cli.btf_path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound && !cli.require_btf => {
            eprintln!(
                "cladefs-falsim-ebpf: {} absent; skipping eBPF detectors on this kernel",
                cli.btf_path.display()
            );
            if let Some(ref ready) = cli.ready_file {
                write_ready_marker(ready, 0, parsed.progs.len())?;
            }
            return Ok(());
        }
        Err(err) => {
            return Err(format!("read BTF {}: {err}", cli.btf_path.display()));
        }
    };
    let btf_funcs = parse_btf_funcs(&btf_bytes)?;
    if !btf_funcs.contains_key("bpf_falsim_probe") {
        if !cli.require_btf {
            eprintln!(
                "cladefs-falsim-ebpf: bpf_falsim_probe kfunc absent in {}; skipping eBPF detectors",
                cli.btf_path.display()
            );
            if let Some(ref ready) = cli.ready_file {
                write_ready_marker(ready, 0, parsed.progs.len())?;
            }
            return Ok(());
        }
        return Err("bpf_falsim_probe kfunc not found in vmlinux BTF".to_owned());
    }

    if let Some((cfg_shndx, cfg_off)) = parsed.cfg_sym {
        let data_sec = parsed
            .data_secs
            .iter_mut()
            .find(|s| s.sec_idx == cfg_shndx && s.is_data)
            .ok_or_else(|| format!("cfg symbol section {cfg_shndx} is not .data"))?;
        apply_cfg_overrides(data_sec, cfg_off, &cli)?;
    }

    let mut owned_maps = Vec::with_capacity(parsed.data_secs.len());
    let mut map_fds = HashMap::with_capacity(parsed.data_secs.len());
    for sec in &parsed.data_secs {
        let fd = create_section_map(&sec.bytes, sec.is_rodata)?;
        map_fds.insert(sec.sec_idx, fd.as_raw_fd());
        owned_maps.push(fd);
    }

    let mut attached_fds = Vec::with_capacity(parsed.progs.len());
    let mut attached_names = Vec::new();
    let mut skipped_names = Vec::new();
    for prog in &parsed.progs {
        match load_and_attach_prog(prog, &parsed.syms, &map_fds, &btf_funcs)? {
            Some((pfd, lfd)) => {
                attached_names.push(prog.sec_name.clone());
                attached_fds.push((pfd, lfd));
            }
            None => {
                skipped_names.push(prog.sec_name.clone());
            }
        }
    }

    if attached_fds.is_empty() {
        return Err("no eBPF detector programs could be attached".to_owned());
    }

    // Install clean SIGTERM/SIGINT handlers so holding link FDs wakes promptly on shutdown.
    // SAFETY: `handle_signal` is an async-signal-safe atomic store.
    unsafe {
        libc::signal(libc::SIGTERM, handle_signal as *const () as libc::sighandler_t);
        libc::signal(libc::SIGINT, handle_signal as *const () as libc::sighandler_t);
    }

    eprintln!(
        "cladefs-falsim-ebpf: attached {} hooks (skipped {}): [{}]",
        attached_names.len(),
        skipped_names.len(),
        attached_names.join(", ")
    );
    if !skipped_names.is_empty() {
        eprintln!(
            "cladefs-falsim-ebpf: skipped absent kernel symbols: [{}]",
            skipped_names.join(", ")
        );
    }
    if let Some(ref ready) = cli.ready_file {
        write_ready_marker(ready, attached_names.len(), skipped_names.len())?;
    }

    // Stay alive holding `owned_maps` and `attached_fds` so the attached BPF links remain active
    // across snapshot creation and every exploration rewind.
    while !STOP.load(Ordering::Acquire) {
        thread::sleep(Duration::from_secs(60));
    }

    drop(attached_fds);
    drop(owned_maps);
    Ok(())
}

fn main() -> ExitCode {
    let cli = match parse_args(env::args().skip(1)) {
        Ok(cfg) => cfg,
        Err(msg) => {
            eprintln!("cladefs-falsim-ebpf: {msg}");
            return ExitCode::from(1);
        }
    };
    if let Err(err) = run(cli) {
        eprintln!("cladefs-falsim-ebpf: error: {err}");
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_minimal_btf(func_names: &[&str]) -> Vec<u8> {
        let mut strings = vec![0u8];
        let mut name_offs = Vec::new();
        for &name in func_names {
            name_offs.push(strings.len() as u32);
            strings.extend_from_slice(name.as_bytes());
            strings.push(0);
        }
        let mut types = Vec::new();
        // Type 1: a dummy BTF_KIND_INT (12 + 4 bytes) to exercise extra-size skipping.
        types.extend_from_slice(&0u32.to_le_bytes());
        types.extend_from_slice(&(BTF_KIND_INT << 24).to_le_bytes());
        types.extend_from_slice(&4u32.to_le_bytes());
        types.extend_from_slice(&32u32.to_le_bytes());
        // Type 2: a dummy BTF_KIND_STRUCT with 2 members (12 + 24 bytes).
        types.extend_from_slice(&0u32.to_le_bytes());
        types.extend_from_slice(&((BTF_KIND_STRUCT << 24) | 2).to_le_bytes());
        types.extend_from_slice(&8u32.to_le_bytes());
        types.extend_from_slice(&[0u8; 24]);
        // Types 3..: BTF_KIND_FUNC entries.
        for noff in name_offs {
            types.extend_from_slice(&noff.to_le_bytes());
            types.extend_from_slice(&(BTF_KIND_FUNC << 24).to_le_bytes());
            types.extend_from_slice(&0u32.to_le_bytes());
        }

        let mut btf = Vec::new();
        btf.extend_from_slice(&BTF_MAGIC.to_le_bytes());
        btf.push(BTF_VERSION);
        btf.push(0);
        btf.extend_from_slice(&24u32.to_le_bytes());
        btf.extend_from_slice(&0u32.to_le_bytes());
        btf.extend_from_slice(&(types.len() as u32).to_le_bytes());
        btf.extend_from_slice(&(types.len() as u32).to_le_bytes());
        btf.extend_from_slice(&(strings.len() as u32).to_le_bytes());
        btf.extend_from_slice(&types);
        btf.extend_from_slice(&strings);
        btf
    }

    #[test]
    fn parses_btf_funcs_and_skips_variable_kinds() {
        let btf = build_minimal_btf(&["bpf_falsim_probe", "kvm_tdp_mmu_map", "ext4_punch_hole"]);
        let funcs = parse_btf_funcs(&btf).expect("valid BTF");
        assert_eq!(funcs.get("bpf_falsim_probe"), Some(&3));
        assert_eq!(funcs.get("kvm_tdp_mmu_map"), Some(&4));
        assert_eq!(funcs.get("ext4_punch_hole"), Some(&5));
    }

    #[test]
    fn compiled_detectors_bpf_object_parses_and_relocates_cleanly() {
        let obj_path = env!("CLADEFS_EBPF_OBJ");
        let elf = fs::read(obj_path).expect("compiled cladefs_detectors.bpf.o must exist");
        let mut parsed = parse_bpf_elf(&elf).expect("ELF64 BPF parse");

        // Verify key detector programs are present.
        let sec_names: Vec<&str> = parsed.progs.iter().map(|p| p.sec_name.as_str()).collect();
        for expected in [
            "raw_tp/sched_process_exec",
            "fentry/ext4_dio_read_iter",
            "fexit/ext4_buffered_write_iter",
            "fentry/ext4_iomap_read_folio",
            "fentry/ext4_punch_hole",
            "fexit/ext4_punch_hole",
            "fentry/ext4_sync_file",
            "fexit/ext4_sync_file",
            "fentry/blkdev_issue_flush",
            "fentry/jbd2_journal_abort",
            "raw_tp/ext4_error",
            "fentry/kvm_mmu_invalidate_start",
            "fentry/kvm_mmu_invalidate_end",
            "fentry/kvm_mmu_page_fault",
            "fexit/kvm_mmu_page_fault",
            "fentry/kvm_tdp_mmu_map",
            "fexit/kvm_tdp_mmu_map",
            "fentry/kvm_arch_vcpu_pre_fault_memory",
            "fentry/handle_userfault",
            "fentry/mwriteprotect_range",
            "fentry/madvise_dontneed_free_valid_vma",
            "fentry/__split_huge_pmd",
        ] {
            assert!(
                sec_names.contains(&expected),
                "missing expected BPF program section {expected}; got {sec_names:?}"
            );
        }

        // Verify `cfg` lives in `.data` and CLI override patching works.
        let (cfg_shndx, cfg_off) = parsed.cfg_sym.expect("cfg symbol must exist");
        let data_sec = parsed
            .data_secs
            .iter_mut()
            .find(|s| s.sec_idx == cfg_shndx && s.is_data)
            .expect("cfg must be in .data");
        let cli = CliConfig {
            fail_buffered_write: true,
            fail_kvm_retry_storm: true,
            kvm_retry_storm_threshold: 128,
            ..CliConfig::default()
        };
        apply_cfg_overrides(data_sec, cfg_off, &cli).expect("apply cfg overrides");
        assert_eq!(read_u32_le(&data_sec.bytes, cfg_off + CFG_OFF_FAIL_BUFFERED_WRITE), Ok(1));
        assert_eq!(read_u32_le(&data_sec.bytes, cfg_off + CFG_OFF_FAIL_KVM_RETRY_STORM), Ok(1));
        assert_eq!(
            read_u32_le(&data_sec.bytes, cfg_off + CFG_OFF_KVM_RETRY_STORM_THRESHOLD),
            Ok(128)
        );

        // Verify every relocation in every program resolves against synthetic maps + kfunc BTF IDs.
        let map_fds: HashMap<usize, RawFd> = parsed
            .data_secs
            .iter()
            .enumerate()
            .map(|(i, s)| (s.sec_idx, 100 + i as RawFd))
            .collect();
        let kfuncs: HashMap<String, u32> = [
            ("bpf_falsim_probe", 10),
            ("bpf_falsim_probe_buf", 11),
            ("bpf_falsim_probe_max", 12),
            ("bpf_falsim_probe_max_buf", 13),
            ("bpf_falsim_state_set", 14),
            ("bpf_falsim_state_clear", 15),
            ("bpf_falsim_fail", 16),
            ("bpf_falsim_fail_buf", 17),
            ("bpf_falsim_point", 18),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_owned(), v))
        .collect();
        for prog in &parsed.progs {
            patch_program_insns(prog, &parsed.syms, &map_fds, &kfuncs)
                .unwrap_or_else(|e| panic!("relocation failed for {}: {e}", prog.sec_name));
        }
    }
}
