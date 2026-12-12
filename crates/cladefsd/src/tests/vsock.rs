// Copyright 2026 The cladefs Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Exercise the export guest's actual driver boundary, including guest RAM.
use proptest::prelude::*;
use std::sync::{Arc, mpsc};
use std::time::Duration;
use unkernel_host::vsock::*;
use unkernel_host::wasi::RamSlice;

const PAYLOAD: usize = 64 << 10;
const CREDIT: usize = 256 << 10;
const PACKETS: usize = 1024;
const BYTES: usize = 4 << 20;

fn packet(op: u16, len: u32) -> VsockHeader {
    VsockHeader {
        src_cid: VSOCK_GUEST_CID,
        dst_cid: VSOCK_HOST_CID,
        src_port: 9,
        dst_port: 49152,
        len,
        sock_type: VSOCK_TYPE_STREAM,
        op,
        flags: 0,
        buf_alloc: u32::MAX,
        fwd_cnt: 0,
    }
}

fn send(host: &mut VsockHost, ram: &RamSlice, h: VsockHeader, n: usize) -> (i32, bool) {
    ram.write_bytes(0, &h.encode_packet(&[])).unwrap();
    ram.write_bytes(24, &h.len.to_le_bytes()).unwrap();
    host.driver_send(ram, 0, VSOCK_HEADER_SIZE, n)
}

fn connect(host: &mut VsockHost, ram: &RamSlice) -> VsockStream {
    let (tx, rx) = mpsc::channel();
    assert!(host.start_connect(9, Duration::from_secs(1), tx));
    assert_eq!(host.driver_recv(ram, 0, 0), VSOCK_HEADER_SIZE as i32);
    assert_eq!(send(host, ram, packet(VSOCK_OP_RESPONSE, 0), 0), (0, false));
    rx.recv().unwrap().unwrap()
}

fn length() -> impl Strategy<Value = u32> {
    prop_oneof![
        8 => prop::sample::select(vec![0, 1, 4095, 4096, 4097, 65535, 65536, 65537,
            262143, 262144, 262145, u32::MAX]),
        1 => any::<u32>(),
    ]
}

proptest! {
    #[test]
    fn guest_lengths_are_checked_before_delivery(n in length(), declared in length(), same in any::<bool>(), small in any::<bool>()) {
        let mut memory = vec![0u8; CREDIT + 128];
        // SAFETY: memory stays allocated and exclusively accessed through ram for this case.
        let ram = unsafe { RamSlice::new(memory.as_mut_ptr(), memory.len()) };
        let mut host = VsockHost::new(true, Arc::new(|_| {}));
        let max = if small { 4096 } else { PAYLOAD };
        host.driver_init(3, (max + VSOCK_HEADER_SIZE) as u32);
        let stream = connect(&mut host, &ram);
        let declared = if same { n } else { declared };
        let accepted = n == declared && n as usize <= max;
        let (status, irq) = send(&mut host, &ram, packet(VSOCK_OP_RW, declared), n as usize);
        prop_assert_eq!(status, if accepted { 0 } else { -22 });
        prop_assert!(!irq);
        let mut out = vec![0; CREDIT + 1];
        let read = stream.try_read(&mut out);
        if accepted && n != 0 {
            prop_assert_eq!(read.unwrap(), n as usize);
        } else {
            prop_assert_eq!(read.unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        }
    }

    #[test]
    fn guest_receive_credit_is_a_hard_limit(tail in 1usize..=PAYLOAD, excess in 0usize..=1, peer in length()) {
        let mut memory = vec![0u8; PAYLOAD + VSOCK_HEADER_SIZE];
        // SAFETY: memory outlives the guest RAM view, which has exclusive access.
        let ram = unsafe { RamSlice::new(memory.as_mut_ptr(), memory.len()) };
        let mut host = VsockHost::new(true, Arc::new(|_| {}));
        let stream = connect(&mut host, &ram);
        let mut left = CREDIT - tail + excess;
        while left != 0 {
            let n = left.min(PAYLOAD);
            prop_assert_eq!(send(&mut host, &ram, packet(VSOCK_OP_RW, n as u32), n), (0, false));
            left -= n;
        }
        let mut h = packet(VSOCK_OP_RW, tail as u32);
        h.fwd_cnt = peer;
        let (status, irq) = send(&mut host, &ram, h, tail);
        prop_assert_eq!(status, 0);
        prop_assert_eq!(irq, excess != 0);
        let mut out = vec![0; CREDIT + 1];
        let delivered = stream.try_read(&mut out).unwrap();
        prop_assert_eq!(delivered, if excess == 0 { CREDIT } else { CREDIT - tail + excess });
        if excess != 0 {
            prop_assert_eq!(stream.try_read(&mut out).unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
            prop_assert_eq!(host.driver_recv(&ram, 1, VSOCK_HEADER_SIZE), VSOCK_HEADER_SIZE as i32);
            prop_assert_eq!(VsockHeader::decode(ram.get(1, VSOCK_HEADER_SIZE).unwrap()).unwrap().op, VSOCK_OP_RST);
        }
    }
}

#[test]
fn guest_queue_bounds_apply_to_resets_credit_and_data() {
    let mut memory = vec![0u8; PAYLOAD + VSOCK_HEADER_SIZE];
    // SAFETY: memory outlives the guest RAM view, which has exclusive access.
    let ram = unsafe { RamSlice::new(memory.as_mut_ptr(), memory.len()) };
    for op in [VSOCK_OP_REQUEST, VSOCK_OP_CREDIT_REQUEST, VSOCK_OP_RW] {
        let mut host = VsockHost::new(true, Arc::new(|_| {}));
        let stream = connect(&mut host, &ram);
        for i in 0..PACKETS * 2 {
            if op == VSOCK_OP_RW {
                if stream.try_write(&[0; PAYLOAD]).is_err() {
                    break;
                }
                host.handle_action(VsockAction::WakeTx {
                    local_port: stream.local_port(),
                    remote_port: 9,
                });
            } else {
                let mut h = packet(op, 0);
                if op == VSOCK_OP_REQUEST {
                    // Vary src_port so distinct unsolicited RSTs cannot coalesce and must hit
                    // the hard queue packet limit.
                    h.src_port = 100 + i as u32;
                }
                send(&mut host, &ram, h, 0);
            }
        }
        let mut count = 0;
        let mut bytes = 0;
        while host.driver_rx_len() > 0 {
            count += 1;
            bytes += host.driver_recv(&ram, 0, 0) as usize;
        }
        assert!(
            count > 0 && count <= PACKETS && bytes <= BYTES,
            "{op}: {count} packets, {bytes} bytes"
        );
    }
}

#[test]
fn unread_prefix_does_not_double_credit_receive_window() {
    let mut memory = vec![0u8; PAYLOAD + VSOCK_HEADER_SIZE];
    // SAFETY: memory outlives the guest RAM view, which has exclusive access.
    let ram = unsafe { RamSlice::new(memory.as_mut_ptr(), memory.len()) };
    let (action_tx, action_rx) = mpsc::channel();
    let mut host = VsockHost::new(
        true,
        Arc::new(move |action| {
            let _ = action_tx.send(action);
        }),
    );
    let stream = connect(&mut host, &ram);

    // Guest sends 1024 bytes; host reads them (consuming 1024) and pushes 512 trailing bytes back.
    assert_eq!(send(&mut host, &ram, packet(VSOCK_OP_RW, 1024), 1024), (0, false));
    let mut out = vec![0u8; CREDIT + 1];
    assert_eq!(stream.try_read(&mut out[..1024]).unwrap(), 1024);
    for action in action_rx.try_iter() {
        host.handle_action(action);
    }
    stream.unread_prefix(&out[..512]);

    // Reading the pushed-back prefix must NOT emit another Consumed action.
    assert_eq!(stream.try_read(&mut out[..512]).unwrap(), 512);
    assert!(
        action_rx.try_iter().next().is_none(),
        "unread_prefix bytes must not re-credit receive window"
    );

    // Now fill the full CREDIT window; one extra byte must still reset the connection.
    let mut left = CREDIT;
    while left != 0 {
        let n = left.min(PAYLOAD);
        assert_eq!(send(&mut host, &ram, packet(VSOCK_OP_RW, n as u32), n), (0, false));
        left -= n;
    }
    assert_eq!(send(&mut host, &ram, packet(VSOCK_OP_RW, 1), 1), (0, true));
    assert_eq!(stream.try_read(&mut out).unwrap(), CREDIT);
    assert_eq!(stream.try_read(&mut out).unwrap_err().kind(), std::io::ErrorKind::ConnectionReset);
}
