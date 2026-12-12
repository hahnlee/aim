//! Standalone logdw/logdr for a private single-user test guest.
//! The launcher keeps stdin open and owns the disposable socket directory.
//! LXCR is transport metadata. It cannot authorize access to a shared guest.
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const FRAME: usize = 16;
const HEADER: usize = 11;
const MAX_PACKET: usize = FRAME + HEADER + 4068;
const CAPACITY: usize = 256 * 1024;
const BUFFERS: usize = 6; // MAIN through CRASH. No SECURITY or KERNEL.

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

struct Entry {
    serial: u64,
    bytes: Arc<Vec<u8>>,
}

#[derive(Default)]
struct Buffer {
    used: usize,
    entries: VecDeque<Entry>,
}

#[derive(Default)]
struct Store {
    buffers: [Buffer; BUFFERS],
    serial: u64,
    rejected: u64,
    evicted: u64,
}

impl Store {
    fn push(&mut self, packet: &[u8]) {
        if !(FRAME + HEADER + 1..=MAX_PACKET).contains(&packet.len())
            || &packet[..4] != b"LXCR"
            || word(&packet[4..]) as i32 <= 0
            || packet[FRAME] as usize >= BUFFERS
            || word(&packet[FRAME + 7..]) >= 1_000_000_000
        {
            self.rejected += 1;
            return;
        }
        // private/android_logger.h android_log_header_t -> log/log_read.h logger_entry.
        let h = &packet[FRAME..];
        let payload = &h[HEADER..];
        let id = h[0] as usize;
        let mut record = vec![0u8; 28 + payload.len()];
        record[..2].copy_from_slice(&(payload.len() as u16).to_le_bytes());
        record[2..4].copy_from_slice(&28u16.to_le_bytes());
        record[4..8].copy_from_slice(&packet[4..8]);
        record[8..10].copy_from_slice(&h[1..3]);
        record[12..20].copy_from_slice(&h[3..11]);
        record[20..24].copy_from_slice(&(id as u32).to_le_bytes());
        record[24..28].copy_from_slice(&packet[8..12]);
        record[28..].copy_from_slice(payload);
        let buffer = &mut self.buffers[id];
        buffer.used += record.len();
        while buffer.used > CAPACITY {
            buffer.used -= buffer.entries.pop_front().unwrap().bytes.len();
            self.evicted += 1;
        }
        self.serial += 1;
        buffer.entries.push_back(Entry {
            serial: self.serial,
            bytes: Arc::new(record),
        });
    }

    fn snapshot(&self, query: &Query, uid: u32, after: u64) -> Vec<Arc<Vec<u8>>> {
        let mut entries = Vec::new();
        for (buffer, selected) in self.buffers.iter().zip(query.ids) {
            if selected {
                entries.extend(
                    buffer
                        .entries
                        .iter()
                        .rev()
                        .take_while(|e| e.serial > after)
                        .filter(|e| {
                            word(&e.bytes[24..]) == uid
                                && query.pid.is_none_or(|pid| pid == word(&e.bytes[4..]))
                        }),
                );
            }
        }
        entries.sort_unstable_by_key(|e| e.serial);
        let skip = entries.len().saturating_sub(query.tail);
        entries
            .into_iter()
            .skip(skip)
            .map(|e| e.bytes.clone())
            .collect()
    }
}

struct Query {
    follow: bool,
    ids: [bool; BUFFERS],
    pid: Option<u32>,
    tail: usize,
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "unsupported logdr request")
}

impl Query {
    fn parse(request: &[u8]) -> io::Result<Self> {
        let mut args = std::str::from_utf8(request.strip_suffix(&[0]).unwrap_or(request))
            .map_err(|_| invalid())?
            .split_ascii_whitespace();
        let follow = match args.next() {
            Some("dumpAndClose") => false,
            Some("stream") => true,
            _ => return Err(invalid()),
        };
        let mut query = Query {
            follow,
            ids: [false; BUFFERS],
            pid: None,
            tail: usize::MAX,
        };
        for arg in args {
            let (name, value) = arg.split_once('=').ok_or_else(invalid)?;
            match name {
                "lids" => {
                    for id in value.split(',') {
                        let i: usize = id.parse().map_err(|_| invalid())?;
                        *query.ids.get_mut(i).ok_or_else(invalid)? = true;
                    }
                }
                "pid" => query.pid = Some(value.parse().map_err(|_| invalid())?),
                "tail" => query.tail = value.parse().map_err(|_| invalid())?,
                _ => return Err(invalid()),
            }
        }
        if !query.ids.contains(&true) {
            return Err(invalid());
        }
        Ok(query)
    }
}

#[derive(Default)]
struct Logs {
    store: Mutex<Store>,
    changed: Condvar,
}

fn serve(mut stream: UnixStream, logs: &Logs) -> io::Result<()> {
    let timeout = Some(Duration::from_secs(2));
    stream.set_read_timeout(timeout)?;
    stream.set_write_timeout(timeout)?;
    let (mut uid, mut gid, mut pid) = (0, 0, 0i32);
    let mut size = size_of_val(&pid) as libc::socklen_t;
    // SAFETY: the connected socket is live and each output has the requested type.
    unsafe {
        if libc::getpeereid(stream.as_raw_fd(), &mut uid, &mut gid) != 0
            || libc::getsockopt(
                stream.as_raw_fd(),
                libc::SOL_LOCAL,
                libc::LOCAL_PEERPID,
                (&raw mut pid).cast(),
                &mut size,
            ) != 0
        {
            return Err(io::Error::last_os_error());
        }
        if uid != libc::geteuid() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
    }
    // AIM carries SOCK_SEQPACKET over a Darwin stream with a 16-byte prefix.
    let mut frame = [0; FRAME];
    stream.read_exact(&mut frame)?;
    let len = word(&frame) as usize;
    if word(&frame[4..]) != pid as u32 {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let mut request = [0; 512];
    let data = request.get_mut(..len).ok_or_else(invalid)?;
    stream.read_exact(data)?;
    let mut query = Query::parse(data)?;
    let mut cursor = 0;
    let mut first = true;
    loop {
        let mut store = logs.store.lock().unwrap();
        if !first && store.serial == cursor {
            let (guard, _) = logs
                .changed
                .wait_timeout(store, Duration::from_secs(1))
                .unwrap();
            store = guard;
        }
        let records = store.snapshot(&query, word(&frame[8..]), cursor);
        cursor = store.serial;
        drop(store);
        if query.follow && records.is_empty() {
            let mut poll = libc::pollfd {
                fd: stream.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one live descriptor. A reader sends only its initial request.
            let status = unsafe { libc::poll(&mut poll, 1, 0) };
            if status < 0 {
                return Err(io::Error::last_os_error());
            }
            if status > 0 {
                return Ok(());
            }
        }
        for record in records {
            let mut reply = [0; FRAME];
            reply[..4].copy_from_slice(&(record.len() as u32).to_le_bytes());
            reply[4..8].copy_from_slice(&std::process::id().to_le_bytes());
            stream.write_all(&reply)?;
            stream.write_all(&record)?;
        }
        if !query.follow {
            return Ok(());
        }
        first = false;
        query.tail = usize::MAX;
    }
}

fn run() -> io::Result<()> {
    let socket = UnixDatagram::bind("logdw")?;
    let size: i32 = 212_992;
    // SAFETY: a live socket and an integer socket option.
    if unsafe {
        libc::setsockopt(
            socket.as_raw_fd(),
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            (&raw const size).cast(),
            size_of_val(&size) as _,
        )
    } != 0
    {
        return Err(io::Error::last_os_error());
    }
    socket.set_nonblocking(true)?;
    let listener = UnixListener::bind("logdr")?;
    let logs = Arc::new(Logs::default());
    let mut events = [0, socket.as_raw_fd(), listener.as_raw_fd()].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let mut packet = [0; MAX_PACKET + 1];
    println!("ready");
    loop {
        // SAFETY: initialized poll descriptors.
        if unsafe { libc::poll(events.as_mut_ptr(), events.len() as _, -1) } < 0 {
            let error = io::Error::last_os_error();
            if error.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(error);
        }
        if events[1].revents != 0 {
            // Bound the work per poll so a busy writer cannot starve new readers.
            let mut store = logs.store.lock().unwrap();
            let before = store.serial;
            for _ in 0..64 {
                match socket.recv(&mut packet) {
                    Ok(n) => store.push(&packet[..n]),
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(e),
                }
            }
            let changed = store.serial != before;
            drop(store);
            if changed {
                logs.changed.notify_all();
            }
        }
        if events[0].revents != 0 {
            break;
        }
        if events[2].revents != 0 {
            let (stream, _) = listener.accept()?;
            // One reference per reader plus the ingestion loop.
            if Arc::strong_count(&logs) > 8 {
                eprintln!("logdr: reader limit reached");
                continue;
            }
            let reader = logs.clone();
            std::thread::Builder::new()
                .name("logdr".into())
                .spawn(move || {
                    // logcat -m disconnects as soon as its match count is reached.
                    if let Err(e) = serve(stream, &reader)
                        && !matches!(
                            e.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        )
                    {
                        eprintln!("logdr: {e}");
                    }
                })?;
        }
    }
    let s = logs.store.lock().unwrap();
    println!(
        "accepted={} rejected={} evicted={}",
        s.serial, s.rejected, s.evicted
    );
    Ok(())
}

fn main() -> io::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or_else(|| io::Error::other("usage: aim-logd NEW_SOCKET_DIR"))?;
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    std::env::set_current_dir(&path)?;
    let result = run();
    for name in ["logdr", "logdw"] {
        if let Err(e) = std::fs::remove_file(name)
            && e.kind() != io::ErrorKind::NotFound
        {
            eprintln!("remove {name}: {e}");
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet(id: u8, pid: u32, uid: u32, byte: u8) -> Vec<u8> {
        let mut p = vec![0; FRAME + HEADER];
        p[..4].copy_from_slice(b"LXCR");
        p[4..8].copy_from_slice(&pid.to_le_bytes());
        p[8..12].copy_from_slice(&uid.to_le_bytes());
        p[FRAME] = id;
        p.push(byte);
        p
    }

    #[test]
    fn filter_before_tail_and_merge_in_arrival_order() {
        let mut s = Store::default();
        for (id, pid, uid, b) in [
            (0, 1, 2, 1),
            (3, 1, 2, 2),
            (0, 1, 2, 3),
            (0, 1, 4, 4),
            (0, 5, 2, 5),
        ] {
            s.push(&packet(id, pid, uid, b));
        }
        let q = Query::parse(b"dumpAndClose lids=0,3 pid=1 tail=2").unwrap();
        let records = s.snapshot(&q, 2, 0);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0][28], 2);
        assert_eq!(records[1][28], 3);
        assert_eq!(word(&records[0][20..]), 3);
        assert_eq!(s.snapshot(&q, 2, 2).len(), 1);
        assert!(s.snapshot(&q, 2, 3).is_empty());
    }

    #[test]
    fn invalid_packets_and_restricted_buffers_do_not_enter_storage() {
        let mut s = Store::default();
        let mut p = packet(0, 1, 2, 3);
        s.push(&p[..FRAME]);
        p[0] = 0;
        s.push(&p);
        s.push(&packet(6, 1, 2, 3));
        s.push(&packet(7, 1, 2, 3));
        let mut p = packet(0, 1, 2, 3);
        p.resize(MAX_PACKET + 1, 0);
        s.push(&p);
        assert_eq!((s.serial, s.rejected), (0, 5));
        for request in [
            "stream lids=6",
            "dumpAndClose lids=0,7",
            "dumpAndClose",
            "stream lids=0 bad=1",
        ] {
            assert!(Query::parse(request.as_bytes()).is_err());
        }
    }

    #[test]
    fn eviction_is_per_buffer_and_preserves_reader_snapshots() {
        let mut s = Store::default();
        s.push(&packet(3, 1, 2, 7));
        let mut p = packet(0, 1, 2, 1);
        p.resize(MAX_PACKET, 0);
        s.push(&p);
        let q = Query::parse(b"stream lids=0,3").unwrap();
        let saved = s.snapshot(&q, 2, 0);
        p[FRAME + HEADER] = 9;
        for _ in 0..64 {
            s.push(&p);
        }
        assert_eq!(s.evicted, 1);
        assert_eq!(s.buffers[0].used, CAPACITY);
        assert_eq!(saved[1][28], 1);
        let now = s.snapshot(&q, 2, 0);
        assert_eq!((now[0][28], now[1][28]), (7, 9));
    }
}
