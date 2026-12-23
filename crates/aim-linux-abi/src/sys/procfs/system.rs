//! The system-wide files: `cpuinfo`, `meminfo`, `stat`, sysctls.

use super::process::{boot_time, mach_task_self_, ncpu};
use super::*;

fn sysctl_u64(name: &str) -> u64 {
    let c = CString::new(name).unwrap();
    let mut v = 0u64;
    let mut len = 8usize;
    // SAFETY: sysctlbyname into a u64.
    unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            (&mut v as *mut u64).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    v
}

pub(super) fn sysctl_string(name: &str) -> String {
    let c = CString::new(name).unwrap();
    let mut buf = [0u8; 256];
    let mut len = buf.len();
    // SAFETY: sysctlbyname into our buffer.
    unsafe {
        libc::sysctlbyname(
            c.as_ptr(),
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    String::from_utf8_lossy(&buf[..len.min(buf.len())])
        .trim_end_matches('\0')
        .to_string()
}

unsafe extern "C" {
    fn mach_host_self() -> u32;
    fn host_statistics64(host: u32, flavor: i32, info: *mut i32, count: *mut u32) -> i32;
    fn host_processor_info(
        host: u32,
        flavor: i32,
        count: *mut u32,
        info: *mut *mut i32,
        n: *mut u32,
    ) -> i32;
    fn mach_vm_deallocate(t: libc::mach_port_t, a: u64, s: u64) -> i32;
}

pub(super) fn meminfo() -> String {
    let total = sysctl_u64("hw.memsize");
    let page = 16384u64;
    // vm_statistics64: free, active, inactive, wire, ... (natural_t counts).
    let mut v = [0i32; 64];
    let mut count = 38u32;
    // SAFETY: HOST_VM_INFO64 (4) into a large enough buffer.
    unsafe { host_statistics64(mach_host_self(), 4, v.as_mut_ptr(), &mut count) };
    let pages = |i: usize| v[i] as u32 as u64 * page / 1024;
    let (free, active, inactive, wired) = (pages(0), pages(1), pages(2), pages(3));
    // external_page_count (file-backed) is word 34 of vm_statistics64.
    let cached = pages(34);
    let avail = aim_host_memory::available() / 1024;
    let kb = total / 1024;
    format!(
        "MemTotal:       {kb:>8} kB\nMemFree:        {free:>8} kB\nMemAvailable:   {avail:>8} kB\n\
         Buffers:               0 kB\nCached:         {cached:>8} kB\nSwapCached:            0 kB\n\
         Active:         {active:>8} kB\nInactive:       {inactive:>8} kB\nUnevictable:    {wired:>8} kB\n\
         Mlocked:               0 kB\nSwapTotal:             0 kB\nSwapFree:              0 kB\n\
         Dirty:                 0 kB\nWriteback:             0 kB\nAnonPages:      {active:>8} kB\n\
         Mapped:         {cached:>8} kB\nShmem:                 0 kB\nSlab:                  0 kB\n\
         SReclaimable:          0 kB\nSUnreclaim:            0 kB\nKernelStack:           0 kB\n\
         PageTables:            0 kB\nCommitLimit:    {kb:>8} kB\nCommitted_AS:   {:>8} kB\n\
         VmallocTotal:   {:>8} kB\nVmallocUsed:           0 kB\nVmallocChunk:          0 kB\n",
        kb - free,
        1u64 << 37,
    )
}

const HWCAP_NAMES: [&str; 32] = [
    "fp", "asimd", "evtstrm", "aes", "pmull", "sha1", "sha2", "crc32", "atomics", "fphp",
    "asimdhp", "cpuid", "asimdrdm", "jscvt", "fcma", "lrcpc", "dcpop", "sha3", "sm3", "sm4",
    "asimddp", "sha512", "sve", "asimdfhm", "dit", "uscat", "ilrcpc", "flagm", "ssbs", "sb",
    "paca", "pacg",
];

const HWCAP2_NAMES: [&str; 38] = [
    "dcpodp",
    "sve2",
    "sveaes",
    "svepmull",
    "svebitperm",
    "svesha3",
    "svesm4",
    "flagm2",
    "frint",
    "svei8mm",
    "svef32mm",
    "svef64mm",
    "svebf16",
    "i8mm",
    "bf16",
    "dgh",
    "rng",
    "bti",
    "mte",
    "ecv",
    "afp",
    "rpres",
    "mte3",
    "sme",
    "smei16i64",
    "smef64f64",
    "smei8i32",
    "smef16f32",
    "smeb16f32",
    "smef32f32",
    "smefa64",
    "wfxt",
    "ebf16",
    "sveebf16",
    "cssc",
    "rprfm",
    "sve2p1",
    "sme2",
];

pub(super) fn cpuinfo() -> String {
    let (h, h2) = crate::hwcap::host_hwcaps();
    let mut feats: Vec<&str> = (0..32)
        .filter(|b| h & (1 << b) != 0)
        .map(|b| HWCAP_NAMES[b])
        .collect();
    feats.extend(
        (0..HWCAP2_NAMES.len())
            .filter(|b| h2 & (1 << b) != 0)
            .map(|b| HWCAP2_NAMES[b]),
    );
    let feats = feats.join(" ");
    let mut out = String::new();
    for i in 0..ncpu() {
        out.push_str(&format!(
            "processor\t: {i}\nBogoMIPS\t: 48.00\nFeatures\t: {feats}\nCPU implementer\t: 0x61\n\
             CPU architecture: 8\nCPU variant\t: 0x0\nCPU part\t: 0x000\nCPU revision\t: 0\n\n"
        ));
    }
    out
}

pub(super) fn proc_stat() -> String {
    let mut n = 0u32;
    let mut info: *mut i32 = std::ptr::null_mut();
    let mut cnt = 0u32;
    // SAFETY: PROCESSOR_CPU_LOAD_INFO (2): per-CPU [user, system, idle, nice]
    // tick counts in a vm_allocated array we release below.
    let ok = unsafe { host_processor_info(mach_host_self(), 2, &mut n, &mut info, &mut cnt) } == 0;
    let mut cpus = Vec::new();
    if ok {
        for i in 0..n as usize {
            // SAFETY: n entries of 4 ints.
            let t = unsafe { std::slice::from_raw_parts(info.add(i * 4), 4) };
            cpus.push([
                t[0] as u32 as u64,
                t[3] as u32 as u64,
                t[1] as u32 as u64,
                t[2] as u32 as u64,
            ]);
        }
        // SAFETY: releasing the kernel's array.
        unsafe { mach_vm_deallocate(mach_task_self_, info as u64, cnt as u64 * 4) };
    }
    let mut total = [0u64; 4];
    for c in &cpus {
        for k in 0..4 {
            total[k] += c[k];
        }
    }
    let line = |name: &str, c: &[u64; 4]| {
        format!("{name} {} {} {} {} 0 0 0 0 0 0\n", c[0], c[1], c[2], c[3])
    };
    let mut out = line("cpu ", &total);
    for (i, c) in cpus.iter().enumerate() {
        out.push_str(&line(&format!("cpu{i}"), c));
    }
    out.push_str(&format!(
        "intr 0\nctxt 0\nbtime {}\nprocesses 0\nprocs_running 1\nprocs_blocked 0\nsoftirq 0\n",
        boot_time().0
    ));
    out
}

pub(super) fn uptime() -> String {
    let (s, us) = boot_time();
    let up = now() - (s as f64 + us as f64 / 1e6);
    format!("{up:.2} {:.2}\n", up * ncpu() as f64 * 0.9)
}

/// `/proc/config.gz`: the configuration of the kernel the layer plays, as
/// libvintf's `RuntimeInfo` reads it (system_server's `Debug.isVmapStack`
/// aborts when it cannot). Options the layer does not provide are absent.
pub(super) const KERNEL_CONFIG: &str = "\
# Linux/arm64 6.6.0 Kernel Configuration (aim-linux-abi)
CONFIG_ARM64=y
CONFIG_64BIT=y
CONFIG_MMU=y
CONFIG_SMP=y
CONFIG_ARM64_4K_PAGES=y
CONFIG_ANDROID_BINDER_IPC=y
CONFIG_ASHMEM=y
CONFIG_MEMFD_CREATE=y
CONFIG_BPF_SYSCALL=y
CONFIG_CGROUPS=y
CONFIG_INOTIFY_USER=y
CONFIG_EPOLL=y
CONFIG_EVENTFD=y
CONFIG_SIGNALFD=y
CONFIG_TIMERFD=y
CONFIG_FUTEX=y
CONFIG_POSIX_TIMERS=y
CONFIG_INPUT_EVDEV=y
CONFIG_UNIX=y
CONFIG_INET=y
CONFIG_IPV6=y
CONFIG_SECCOMP=y
CONFIG_SECCOMP_FILTER=y
CONFIG_SECURITY_SELINUX=y
CONFIG_VMAP_STACK=y
";

/// `data` as a gzip file of stored (uncompressed) deflate blocks.
pub(super) fn gzip_stored(data: &[u8]) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3];
    let mut chunks = data.chunks(0xffff).peekable();
    if chunks.peek().is_none() {
        out.extend([1, 0, 0, 0xff, 0xff]);
    }
    while let Some(c) = chunks.next() {
        let len = c.len() as u16;
        out.push(chunks.peek().is_none() as u8);
        out.extend(len.to_le_bytes());
        out.extend((!len).to_le_bytes());
        out.extend(c);
    }
    let mut crc = !0u32;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
        }
    }
    out.extend((!crc).to_le_bytes());
    out.extend((data.len() as u32).to_le_bytes());
    out
}

pub(super) fn loadavg() -> String {
    let mut l = [0f64; 3];
    // SAFETY: three doubles.
    unsafe { libc::getloadavg(l.as_mut_ptr(), 3) };
    format!("{:.2} {:.2} {:.2} 1/1 {}\n", l[0], l[1], l[2], pid())
}

fn uuid(bytes: [u8; 16]) -> String {
    let h: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!(
        "{}-{}-{}-{}-{}\n",
        &h[..8],
        &h[8..12],
        &h[12..16],
        &h[16..20],
        &h[20..]
    )
}

pub(super) fn random_uuid() -> String {
    let mut b = [0u8; 16];
    // SAFETY: local buffer.
    unsafe { libc::getentropy(b.as_mut_ptr().cast(), 16) };
    b[6] = (b[6] & 0x0f) | 0x40;
    b[8] = (b[8] & 0x3f) | 0x80;
    uuid(b)
}

pub(super) fn cpu_range() -> String {
    format!("0-{}\n", ncpu() - 1)
}
