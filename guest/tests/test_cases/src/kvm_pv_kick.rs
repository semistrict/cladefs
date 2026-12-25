// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Whether this kernel's KVM keeps a PV kick across an async page-ready (board 19089).
//!
//! A PV spinlock's waiter checks the lock, then executes `HLT`, with interrupts off if it took them
//! off before; `KVM_HC_KICK_CPU` in between must keep that `HLT` from blocking, as nothing but an
//! NMI ends it otherwise. From Linux 6.15 on, KVM drops the kick if an async page fault completes
//! for the vCPU between the two (guest/linux/patches/0028).
//!
//! [`probe`] has one vCPU do the three in order, so that no timing is in it: it kicks itself, has
//! KVM complete an async page fault, and halts. The completion is the one that KVM queues when a
//! guest turns async page faults on (`MSR_KVM_ASYNC_PF_EN`), which wakes every waiter, and goes the
//! way of any other: KVM handles it as it enters the guest again, before the `HLT`. Whether that
//! blocked is what KVM says of the vCPU (`KVM_GET_MP_STATE`) once a signal has ended its run.
//!
//! The guest runs in real mode, which an Intel CPU without unrestricted guests can't: KVM emulates
//! it there, its hypercalls not among what it emulates.

use anyhow::{Context as _, anyhow, ensure};
use nix::errno::Errno;
use nix::libc;
use nix::sys::signal::{SaFlags, SigAction, SigHandler, SigSet, Signal, sigaction};
use std::fs::File;
use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _};
use std::os::unix::thread::JoinHandleExt as _;
use std::time::Duration;

/// What KVM does with a kick that a page-ready follows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kick {
    /// The `HLT` after them doesn't block.
    Kept,
    /// It blocks, for good.
    Lost,
}

/// How often the vCPU's run is interrupted, to see whether it is halted: no verdict hangs on it.
const LOOK: Duration = Duration::from_millis(20);

/// The guest's only memory, the last 64 KiB below 4 GiB: a vCPU starts 16 bytes from its end, in
/// real mode, interrupts off, `CS` over all of it.
const MEMORY: usize = 64 << 10;
const MEMORY_AT: u64 = (4 << 30) - MEMORY as u64;
const RESET: usize = MEMORY - 16;
/// Where in it the guest reads what it is to do: [`KICK`] and [`AMD`].
const FLAGS: usize = 0x8000;
/// The guest kicks itself before it halts.
const KICK: u8 = 1;
/// The CPU is AMD's, whose hypercall is `VMMCALL`, not `VMCALL`.
const AMD: u8 = 2;
/// Where in it KVM writes of async page faults (`struct kvm_vcpu_pv_apf_data`): flags, then the
/// token of the page that is ready, `!0` for every waiter's.
const APF_DATA: usize = 0x9000;
/// The port that the guest writes once past its `HLT`.
const PAST_HLT: u16 = 0x10;

// The guest: at `kvm_pv_kick_reset`, which goes at [`RESET`], a jump to `kvm_pv_kick_start`, at 0.
std::arch::global_asm!(
    ".pushsection .rodata.kvm_pv_kick, \"a\"",
    ".code16",
    "kvm_pv_kick_start:",
    "testb ${KICK}, %cs:{FLAGS}",
    "jz 3f",
    "movl $5, %eax",   // KVM_HC_KICK_CPU
    "xorl %ebx, %ebx", // no flags
    "xorl %ecx, %ecx", // the vCPU of APIC ID 0: this one
    "testb ${AMD}, %cs:{FLAGS}",
    "jz 2f",
    "vmmcall",
    "jmp 3f",
    "2: vmcall",
    "3: xorl %edx, %edx",
    "movl $0x4b564d06, %ecx", // MSR_KVM_ASYNC_PF_INT: the vector a page-ready interrupts with
    "movl $0x30, %eax",
    "wrmsr",
    "movl $0x4b564d02, %ecx", // MSR_KVM_ASYNC_PF_EN: enabled, ready by interrupt
    "movl ${APF_EN}, %eax",
    "wrmsr",
    "hlt",
    "outb %al, ${PAST_HLT}",
    "kvm_pv_kick_reset:",
    ".byte 0xe9", // jmp to 0, 16 bytes on, past the segment's end
    ".word 16 - 3",
    "kvm_pv_kick_end:",
    ".code64",
    ".popsection",
    KICK = const KICK,
    AMD = const AMD,
    FLAGS = const FLAGS,
    APF_EN = const (MEMORY_AT as u32 + APF_DATA as u32) | 0b1001,
    PAST_HLT = const PAST_HLT,
    options(att_syntax),
);

unsafe extern "C" {
    static kvm_pv_kick_start: u8;
    static kvm_pv_kick_reset: u8;
    static kvm_pv_kick_end: u8;
}

const KVMIO: u8 = 0xae;
/// `KVM_EXIT_IO`.
const EXIT_IO: u32 = 2;
/// `KVM_MP_STATE_HALTED`: a vCPU that `HLT` blocks.
const HALTED: u32 = 3;
/// The local APIC's spurious-interrupt vector register, and in it, the APIC enabled.
const APIC_SVR: usize = 0xf0;
const APIC_ENABLED: u32 = 0x1ff;

/// `struct kvm_userspace_memory_region`.
#[repr(C)]
pub struct MemoryRegion {
    slot: u32,
    flags: u32,
    guest_phys_addr: u64,
    memory_size: u64,
    userspace_addr: u64,
}

/// `struct kvm_lapic_state`: its registers.
#[repr(C, align(4))]
pub struct Lapic([u8; 1024]);

/// The start of `struct kvm_run`, up to what `KVM_EXIT_IO` says.
#[repr(C)]
struct Run {
    request_interrupt_window: u8,
    immediate_exit: u8,
    padding: [u8; 6],
    exit_reason: u32,
    ready_for_interrupt_injection: u8,
    if_flag: u8,
    flags: u16,
    cr8: u64,
    apic_base: u64,
    io_direction: u8,
    io_size: u8,
    io_port: u16,
}

nix::ioctl_write_int_bad!(kvm_create_vm, nix::request_code_none!(KVMIO, 0x01));
nix::ioctl_write_int_bad!(kvm_get_vcpu_mmap_size, nix::request_code_none!(KVMIO, 0x04));
nix::ioctl_write_int_bad!(kvm_create_vcpu, nix::request_code_none!(KVMIO, 0x41));
nix::ioctl_write_ptr!(kvm_set_user_memory_region, KVMIO, 0x46, MemoryRegion);
nix::ioctl_write_int_bad!(kvm_create_irqchip, nix::request_code_none!(KVMIO, 0x60));
nix::ioctl_write_int_bad!(kvm_run, nix::request_code_none!(KVMIO, 0x80));
nix::ioctl_read!(kvm_get_mp_state, KVMIO, 0x98, u32);
nix::ioctl_read!(kvm_get_lapic, KVMIO, 0x8e, Lapic);
nix::ioctl_write_ptr!(kvm_set_lapic, KVMIO, 0x8f, Lapic);

/// `len` bytes of zeroed memory, or of `file`'s, shared, mapped for as long as the process lives.
fn map(len: usize, file: Option<&File>) -> anyhow::Result<*mut u8> {
    let (flags, fd) = match file {
        Some(file) => (libc::MAP_SHARED, file.as_raw_fd()),
        None => (libc::MAP_PRIVATE | libc::MAP_ANONYMOUS, -1),
    };
    let prot = libc::PROT_READ | libc::PROT_WRITE;
    // SAFETY: a new mapping, where the kernel finds room for it.
    let at = unsafe { libc::mmap(std::ptr::null_mut(), len, prot, flags, fd, 0) };
    ensure!(at != libc::MAP_FAILED, "mmap: {}", io::Error::last_os_error());
    Ok(at.cast())
}

/// The signal that ends a vCPU's run, and does nothing else.
const INTERRUPT: Signal = Signal::SIGUSR2;

extern "C" fn interrupted(_: libc::c_int) {}

/// Runs the guest, which kicks itself first if `kick`: whether it got past its `HLT`.
fn halts_through(kick: bool) -> anyhow::Result<bool> {
    let memory = map(MEMORY, None)?;
    let vendor = std::arch::x86_64::__cpuid(0).ebx.to_le_bytes();
    let amd = [*b"Auth", *b"Hygo"].contains(&vendor);
    // SAFETY: the guest's code, as assembled above, ends 16 bytes from its reset jump at most, and
    // starts well below FLAGS; no vCPU runs yet, so that nothing else uses its memory.
    unsafe {
        let (start, reset, end) = (
            &raw const kvm_pv_kick_start,
            &raw const kvm_pv_kick_reset,
            &raw const kvm_pv_kick_end,
        );
        memory.copy_from_nonoverlapping(start, reset.offset_from_unsigned(start));
        memory.add(RESET).copy_from_nonoverlapping(reset, end.offset_from_unsigned(reset));
        *memory.add(FLAGS) = if kick { KICK } else { 0 } | if amd { AMD } else { 0 };
    }

    let kvm = File::options().read(true).write(true).open("/dev/kvm").context("/dev/kvm")?;
    // SAFETY: KVM's ioctls, on its descriptors, each with what it takes: `memory` stays mapped, and
    // each new descriptor is owned here alone.
    let (vm, vcpu, run) = unsafe {
        let vm = File::from_raw_fd(kvm_create_vm(kvm.as_raw_fd(), 0).context("KVM_CREATE_VM")?);
        kvm_create_irqchip(vm.as_raw_fd(), 0).context("KVM_CREATE_IRQCHIP")?;
        let region = MemoryRegion {
            slot: 0,
            flags: 0,
            guest_phys_addr: MEMORY_AT,
            memory_size: MEMORY as u64,
            userspace_addr: memory as u64,
        };
        kvm_set_user_memory_region(vm.as_raw_fd(), &region)
            .context("KVM_SET_USER_MEMORY_REGION")?;
        let vcpu =
            File::from_raw_fd(kvm_create_vcpu(vm.as_raw_fd(), 0).context("KVM_CREATE_VCPU")?);
        // KVM completes no async page fault for a vCPU whose APIC is off.
        let mut lapic = Lapic([0; 1024]);
        kvm_get_lapic(vcpu.as_raw_fd(), &mut lapic).context("KVM_GET_LAPIC")?;
        lapic.0[APIC_SVR..APIC_SVR + 4].copy_from_slice(&APIC_ENABLED.to_le_bytes());
        kvm_set_lapic(vcpu.as_raw_fd(), &lapic).context("KVM_SET_LAPIC")?;
        let len = kvm_get_vcpu_mmap_size(kvm.as_raw_fd(), 0).context("KVM_GET_VCPU_MMAP_SIZE")?;
        let run = map(len as usize, Some(&vcpu))?;
        (vm, vcpu, run)
    };

    let run = run as usize;
    let vcpu = std::thread::spawn(move || {
        loop {
            // SAFETY: the vCPU is this thread's alone, and `run` its mapping, KVM's own until
            // KVM_RUN is back.
            let exit = unsafe {
                kvm_run(vcpu.as_raw_fd(), 0).map(|_| {
                    let run = &*(run as *const Run);
                    (run.exit_reason, run.io_port)
                })
            };
            match exit {
                Ok(exit) => {
                    ensure!(exit == (EXIT_IO, PAST_HLT), "the vCPU left the guest for {exit:?}");
                    return Ok(true);
                }
                // Interrupted: at its HLT for good, or not there yet, and it goes on.
                Err(Errno::EINTR) => {
                    let mut state = 0;
                    // SAFETY: KVM writes the state, a u32, to `state`.
                    unsafe { kvm_get_mp_state(vcpu.as_raw_fd(), &mut state) }
                        .context("KVM_GET_MP_STATE")?;
                    if state == HALTED {
                        return Ok(false);
                    }
                }
                Err(err) => return Err(err).context("KVM_RUN"),
            }
        }
    });
    while !vcpu.is_finished() {
        std::thread::sleep(LOOK);
        // SAFETY: the thread isn't joined yet, so that its ID is good even if it has just ended.
        let err = unsafe { libc::pthread_kill(vcpu.as_pthread_t() as _, INTERRUPT as libc::c_int) };
        ensure!([0, libc::ESRCH].contains(&err), "interrupting the vCPU: {}", Errno::from_raw(err));
    }
    let through = vcpu.join().map_err(|_| anyhow!("the vCPU's thread panicked"))??;
    drop(vm);
    // SAFETY: within `memory`, aligned; KVM wrote it on the vCPU's thread, which has ended.
    let token = unsafe { memory.add(APF_DATA + 4).cast::<u32>().read_volatile() };
    ensure!(token == !0, "KVM completed no async page fault: token {token:#x}");
    Ok(through)
}

/// What this kernel's KVM does with a kick that a page-ready follows.
pub fn probe() -> anyhow::Result<Kick> {
    let nothing =
        SigAction::new(SigHandler::Handler(interrupted), SaFlags::empty(), SigSet::empty());
    // SAFETY: the handler does nothing.
    unsafe { sigaction(INTERRUPT, &nothing) }.context("sigaction")?;
    // Without a kick, the HLT blocks: neither the page-ready nor its interrupt ends it, so that
    // only the kick can below.
    ensure!(!halts_through(false)?, "an HLT with interrupts off and no kick doesn't block");
    Ok(if halts_through(true)? { Kick::Kept } else { Kick::Lost })
}
