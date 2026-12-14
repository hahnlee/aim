//! Round-trip latency of a small call and reply through the daemon, and
//! what each call costs the caller and the worker pool, between two binder files on
//! two threads of this process, driven the way IPCThreadState drives the
//! driver:
//!
//! - client: one BINDER_WRITE_READ with [BC_FREE_BUFFER(previous reply),
//!   BC_TRANSACTION] that returns [BR_NOOP, BR_TRANSACTION_COMPLETE,
//!   BR_REPLY];
//! - server looper: [BC_FREE_BUFFER] + a read returning BR_TRANSACTION,
//!   then [BC_REPLY] returning [BR_NOOP, BR_TRANSACTION_COMPLETE].
//!
//! Run with `cargo test -p aim-binder-host --release --test latency --
//! --nocapture --test-threads=1` for process-wide counters. Debug builds run a
//! short smoke version.

mod support;

use std::time::{Duration, Instant};

use aim_binder_driver::uapi::*;
use aim_binder_host::client::Client;
use aim_binder_host::server::Server;
use support::*;

const STOP: u32 = 0xdead;

unsafe extern "C" {
    static mach_task_self_: u32;
    fn mach_thread_self() -> u32;
    fn mach_port_deallocate(task: u32, name: u32) -> i32;
    fn thread_info(thread: u32, flavor: u32, info: *mut i32, count: *mut u32) -> i32;
}

/// `THREAD_BASIC_INFO` of `thread_info`.
const THREAD_BASIC_INFO: u32 = 3;

/// The calling thread's user and system CPU time.
fn thread_times() -> (Duration, Duration) {
    // time_value_t user_time, system_time, then fields we do not read.
    let mut info = [0i32; 10];
    let mut count = info.len() as u32;
    // SAFETY: thread_info into a local array of the size it is told.
    unsafe {
        let port = mach_thread_self();
        thread_info(port, THREAD_BASIC_INFO, info.as_mut_ptr(), &mut count);
        mach_port_deallocate(mach_task_self_, port);
    }
    let t = |s: i32, us: i32| Duration::new(s as u64, 0) + Duration::from_micros(us as u64);
    (t(info[0], info[1]), t(info[2], info[3]))
}

/// Sample the pool only at the batch boundaries, outside the timed calls.
/// Darwin reports proc_threadinfo CPU times in nanoseconds.
fn worker_cpu() -> Duration {
    const PROC_PIDLISTTHREADS: i32 = 6;
    let pid = std::process::id() as i32;
    let mut ids = [0u64; 256];
    let mut nanos = 0;
    // SAFETY: proc_pidinfo writes into local buffers of the supplied sizes.
    unsafe {
        let size = size_of_val(&ids) as i32;
        let n = libc::proc_pidinfo(pid, PROC_PIDLISTTHREADS, 0, ids.as_mut_ptr().cast(), size);
        assert!(n > 0 && n < size);
        for &id in &ids[..n as usize / size_of::<u64>()] {
            let mut info: libc::proc_threadinfo = std::mem::zeroed();
            let len = size_of_val(&info) as i32;
            if libc::proc_pidinfo(
                pid,
                libc::PROC_PIDTHREADINFO,
                id,
                (&raw mut info).cast(),
                len,
            ) == len
                && std::ffi::CStr::from_ptr(info.pth_name.as_ptr()).to_bytes() == b"binder-worker"
            {
                nanos += info.pth_user_time + info.pth_system_time;
            }
        }
    }
    Duration::from_nanos(nanos)
}

/// Include the server looper so moving work between peers counts once.
fn process_cpu() -> Duration {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: clock_gettime writes a single timespec to the local buffer.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_PROCESS_CPUTIME_ID, &mut time) };
    assert_eq!(rc, 0);
    Duration::new(time.tv_sec as u64, time.tv_nsec as u32)
}

/// Darwin TASK_EVENTS_INFO counts the caller, looper and daemon together.
/// Sample only at batch boundaries and run this test in isolation.
fn task_events() -> [u32; 3] {
    const TASK_EVENTS_INFO: u32 = 2;
    let mut info = [0i32; 8];
    let mut count = info.len() as u32;
    // SAFETY: the buffer has TASK_EVENTS_INFO_COUNT integer_t entries.
    let kr = unsafe {
        libc::task_info(
            mach_task_self_,
            TASK_EVENTS_INFO,
            info.as_mut_ptr(),
            &mut count,
        )
    };
    assert_eq!(kr, 0);
    assert_eq!(count as usize, info.len());
    let [_, _, _, sent, _, mach_calls, _, switches] = info;
    [sent as u32, mach_calls as u32, switches as u32]
}

fn transaction(code: u32, data: &[u8]) -> TransactionData {
    TransactionData {
        code,
        data_size: data.len() as u64,
        buffer: data.as_ptr() as u64,
        ..Default::default()
    }
}

#[test]
fn small_call_round_trip_latency() {
    let (warmup, iterations) = if cfg!(debug_assertions) {
        (100, 1_000)
    } else {
        (2_000, 20_000)
    };
    let name = format!("dev.aim.test.binder-host.latency.{}", std::process::id());
    let _server = Server::start(&name).unwrap();
    let client = Client::connect(&name).unwrap();
    let (server_tid, client_tid) = (20, 10);
    let service = open(&client, 1000, "u:r:servicemanager:s0");
    let mut fbo = FlatBinderObject {
        kind: BINDER_TYPE_BINDER,
        binder: 0x1234,
        cookie: 0x5678,
        ..Default::default()
    }
    .encode();
    service
        .ioctl(
            server_tid,
            BINDER_SET_CONTEXT_MGR_EXT,
            fbo.as_mut_ptr() as u64,
            &mut Own,
        )
        .unwrap();
    let mut enter = Vec::new();
    cmd(&mut enter, BC_ENTER_LOOPER, &[]);
    write_read(&service, server_tid, &enter, false).unwrap();

    let looper = std::thread::spawn(move || {
        let reply = 42u64.to_le_bytes();
        let mut pending = Vec::new();
        loop {
            let read = write_read(&service, server_tid, &pending, true).unwrap();
            pending.clear();
            let Some(tr) = returns(&read)
                .into_iter()
                .find_map(|(c, tr)| (c == BR_TRANSACTION).then(|| tr.unwrap()))
            else {
                continue;
            };
            let mut write = Vec::new();
            cmd(&mut write, BC_REPLY, &transaction(0, &reply).encode());
            let done = write_read(&service, server_tid, &write, true).unwrap();
            debug_assert_eq!(returns(&done)[1].0, BR_TRANSACTION_COMPLETE);
            cmd(&mut pending, BC_FREE_BUFFER, &tr.buffer.to_le_bytes());
            if tr.code == STOP {
                write_read(&service, server_tid, &pending, false).unwrap();
                return;
            }
        }
    });

    let caller = open(&client, 10_001, "u:r:untrusted_app:s0");
    let data = [7u8; 64];
    let mut samples = Vec::with_capacity(iterations);
    let mut ioctls = 0;
    let mut previous: Option<u64> = None;
    let mut cpu = (Duration::ZERO, Duration::ZERO);
    let mut workers = Duration::ZERO;
    let mut total = Duration::ZERO;
    let mut events = [0; 3];
    for i in 0..warmup + iterations + 1 {
        if i == warmup {
            events = task_events();
            workers = worker_cpu();
            total = process_cpu();
            cpu = thread_times();
        }
        let mut write = Vec::new();
        if let Some(buffer) = previous {
            cmd(&mut write, BC_FREE_BUFFER, &buffer.to_le_bytes());
        }
        let code = if i == warmup + iterations { STOP } else { 1 };
        cmd(
            &mut write,
            BC_TRANSACTION,
            &transaction(code, &data).encode(),
        );
        let start = Instant::now();
        let mut read = write_read(&caller, client_tid, &write, true).unwrap();
        ioctls += 1;
        let reply = loop {
            if let Some((_, tr)) = returns(&read).into_iter().find(|(c, _)| *c == BR_REPLY) {
                break tr.unwrap();
            }
            read = write_read(&caller, client_tid, &[], true).unwrap();
            ioctls += 1;
        };
        let elapsed = start.elapsed();
        previous = Some(reply.buffer);
        if i == warmup + iterations - 1 {
            let now = thread_times();
            total = process_cpu() - total;
            workers = worker_cpu() - workers;
            cpu = (now.0 - cpu.0, now.1 - cpu.1);
            for (value, end) in events.iter_mut().zip(task_events()) {
                *value = end.wrapping_sub(*value);
            }
        }
        if i >= warmup && i < warmup + iterations {
            samples.push(elapsed);
        }
    }
    let mut write = Vec::new();
    cmd(&mut write, BC_FREE_BUFFER, &previous.unwrap().to_le_bytes());
    write_read(&caller, client_tid, &write, false).unwrap();
    looper.join().unwrap();

    samples.sort();
    let us = |d: Duration| d.as_secs_f64() * 1e6;
    let pct = |p: f64| us(samples[((samples.len() as f64 * p) as usize).min(samples.len() - 1)]);
    let per_call = |d: Duration| us(d) / iterations as f64;
    eprintln!(
        "binder round trip through the daemon ({iterations} calls, {} build): \
         p50 {:.2} µs, p90 {:.2} µs, p99 {:.2} µs; caller CPU per call: \
         user {:.2} µs, system {:.2} µs; worker CPU {:.3} µs; {:.2} ioctls per call",
        if cfg!(debug_assertions) {
            "debug"
        } else {
            "release"
        },
        pct(0.50),
        pct(0.90),
        pct(0.99),
        per_call(cpu.0),
        per_call(cpu.1),
        per_call(workers),
        ioctls as f64 / (warmup + iterations + 1) as f64,
    );
    let [sent, mach, switches] = events.map(|n| n as f64 / iterations as f64);
    eprintln!(
        "task per call: {sent:.2} messages sent, {mach:.2} Mach syscalls, \
         {switches:.2} context switches, {:.3} µs CPU",
        per_call(total),
    );
}

#[test]
fn socket_retirement_barrier() {
    let name = format!("dev.aim.test.binder-host.drain.{}", std::process::id());
    let _server = Server::start(&name).unwrap();
    let client = Client::connect(&name).unwrap();
    client.socket_scm_endpoint().unwrap();
    let mut buffer = aim_binder_host::mach::Buffer::default();
    let iterations = if cfg!(debug_assertions) { 100 } else { 20_000 };
    for _ in 0..iterations / 10 {
        assert!(client.try_drain_sockets(&mut buffer).unwrap());
    }
    let start = Instant::now();
    let before = thread_times();
    for _ in 0..iterations {
        assert!(client.try_drain_sockets(&mut buffer).unwrap());
    }
    let after = thread_times();
    let elapsed = start.elapsed();
    let cpu = (after.0 - before.0) + (after.1 - before.1);
    let us = |d: Duration| d.as_secs_f64() * 1e6 / iterations as f64;
    eprintln!(
        "socket retirement ({iterations} calls): {:.3} µs elapsed, {:.3} µs caller CPU",
        us(elapsed),
        us(cpu)
    );
}
