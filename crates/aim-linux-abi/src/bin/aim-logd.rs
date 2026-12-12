//! Native logdw/logdr/logd for a private single-user test guest.
//! The launcher keeps stdin open and owns the disposable socket directory.
//! LXCR is transport metadata. It cannot authorize access to a shared guest.
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::DirBuilderExt;
use std::os::unix::net::{UnixDatagram, UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const FRAME: usize = 16;
const HEADER: usize = 11;
const MAX_PACKET: usize = FRAME + HEADER + 4068;
const CAPACITY: usize = 256 * 1024;
const BUFFERS: usize = 8;
const WRITABLE: usize = 6; // SECURITY and KERNEL have no private inputs.

fn word(bytes: &[u8]) -> u32 {
    u32::from_le_bytes(bytes[..4].try_into().unwrap())
}

struct Entry {
    serial: u64,
    bytes: Arc<Vec<u8>>,
}

#[derive(Default)]
struct Buffer {
    limit: Option<usize>,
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

impl Buffer {
    fn trim(&mut self) -> u64 {
        let before = self.entries.len();
        while self.used > self.limit.unwrap_or(CAPACITY) {
            self.used -= self.entries.pop_front().unwrap().bytes.len();
        }
        (before - self.entries.len()) as u64
    }
}

impl Store {
    fn push(&mut self, packet: &[u8]) {
        if !(FRAME + HEADER + 1..=MAX_PACKET).contains(&packet.len())
            || &packet[..4] != b"LXCR"
            || word(&packet[4..]) as i32 <= 0
            || packet[FRAME] as usize >= WRITABLE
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
        self.serial += 1;
        buffer.entries.push_back(Entry {
            serial: self.serial,
            bytes: Arc::new(record),
        });
        self.evicted += buffer.trim();
    }

    fn snapshot(&self, query: &Query, uid: Option<u32>, after: u64) -> Vec<Arc<Vec<u8>>> {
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
                            query.start.is_none_or(|start| {
                                (word(&e.bytes[12..]), word(&e.bytes[16..])) > start
                            }) && uid.is_none_or(|u| word(&e.bytes[24..]) == u)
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
    ids: [bool; WRITABLE],
    pid: Option<u32>,
    tail: usize,
    start: Option<(u32, u32)>,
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
            ids: [false; WRITABLE],
            pid: None,
            tail: usize::MAX,
            start: None,
        };
        for arg in args {
            let (name, value) = arg.split_once('=').ok_or_else(invalid)?;
            match name {
                "lids" => {
                    for id in value.split(',') {
                        let i: usize = id.parse().map_err(|_| invalid())?;
                        // logcat includes KERNEL in its default set. Only return
                        // the supported buffers in a mixed request.
                        match i {
                            6 | 7 => continue,
                            _ => *query.ids.get_mut(i).ok_or_else(invalid)? = true,
                        }
                    }
                }
                "start" => {
                    // liblog serializes log_time with exactly nine fractional digits.
                    let (sec, nsec) = value.split_once('.').ok_or_else(invalid)?;
                    if nsec.len() != 9 || !nsec.bytes().all(|b| b.is_ascii_digit()) {
                        return Err(invalid());
                    }
                    query.start = Some((
                        sec.parse().map_err(|_| invalid())?,
                        nsec.parse().map_err(|_| invalid())?,
                    ));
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
    identities: Option<PathBuf>,
    store: Mutex<Store>,
    changed: Condvar,
}

fn peer(stream: &UnixStream, logs: &Logs) -> io::Result<(u32, Option<u32>)> {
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
    let guest_uid = if let Some(table) = &logs.identities {
        let mut file = std::fs::File::open(table.join(pid.to_string()))?;
        file.lock_shared()?;
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        if !text.lines().any(|l| l.starts_with("uid\t")) {
            return Err(invalid());
        }
        let id = aim_linux_abi::sys::cred::Identity::parse(&text).map_err(io::Error::other)?;
        Some(id.uid[1])
    } else {
        None
    };
    Ok((pid as u32, guest_uid))
}

fn serve(mut stream: UnixStream, logs: &Logs) -> io::Result<()> {
    let (pid, guest_uid) = peer(&stream, logs)?;
    // AIM carries SOCK_SEQPACKET over a Darwin stream with a 16-byte prefix.
    let mut frame = [0; FRAME];
    stream.read_exact(&mut frame)?;
    let len = word(&frame) as usize;
    if word(&frame[4..]) != pid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let claimed = word(&frame[8..]);
    if guest_uid.is_some_and(|uid| uid != claimed) {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let filter = (guest_uid != Some(0)).then_some(claimed);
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
        let records = store.snapshot(&query, filter, cursor);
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

fn control_request(store: &mut Store, uid: Option<u32>, request: &str) -> String {
    let mut args = request.split_ascii_whitespace();
    let command = args.next().unwrap_or_default();
    if !matches!(
        command,
        "getLogSize" | "getLogSizeReadable" | "getLogSizeUsed" | "setLogSize" | "clear"
    ) {
        return "500 Command not recognized".into();
    }
    let Some(id) = args.next() else {
        return "Missing Argument".into();
    };
    let Some(buffer) = id
        .parse::<usize>()
        .ok()
        .and_then(|i| store.buffers.get_mut(i))
    else {
        return "Range Error".into();
    };
    let value = args.next();
    if args.next().is_some() || (command != "setLogSize" && value.is_some()) {
        return "Invalid".into();
    }
    match command {
        "getLogSize" => buffer.limit.unwrap_or(CAPACITY).to_string(),
        "getLogSizeUsed" | "getLogSizeReadable" => buffer.used.to_string(),
        _ if uid != Some(0) => "Permission Denied".into(),
        "clear" => {
            buffer.entries.clear();
            buffer.used = 0;
            "success".into()
        }
        "setLogSize" => {
            let Some(value) = value else {
                return "Missing Argument".into();
            };
            let Ok(size) = buffer_size(value) else {
                return "busy".into();
            };
            buffer.limit = Some(size);
            store.evicted += buffer.trim();
            "success".into()
        }
        _ => unreachable!(),
    }
}

fn serve_control(mut stream: UnixStream, logs: &Logs) -> io::Result<()> {
    use std::io::{BufRead, BufReader};
    let (_, uid) = peer(&stream, logs)?;
    // liblog writes a NUL-terminated command on a fresh stream per request.
    let mut request = Vec::new();
    BufReader::new((&stream).take(128)).read_until(0, &mut request)?;
    let text = request
        .strip_suffix(&[0])
        .and_then(|b| std::str::from_utf8(b).ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "invalid logd command"))?;
    let mut response = control_request(&mut logs.store.lock().unwrap(), uid, text);
    response.push('\0');
    stream.write_all(response.as_bytes())
}

fn run(
    socket: UnixDatagram,
    listener: UnixListener,
    control: UnixListener,
    identities: Option<PathBuf>,
    store: Store,
) -> io::Result<()> {
    // During the init restart delay the same socket queues device-wide writes.
    let size: i32 = if identities.is_some() {
        2 * 1024 * 1024
    } else {
        212_992
    };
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
    let logs = Arc::new(Logs {
        identities,
        store: Mutex::new(store),
        changed: Condvar::new(),
    });
    let mut events = [
        0,
        socket.as_raw_fd(),
        listener.as_raw_fd(),
        control.as_raw_fd(),
    ]
    .map(|fd| libc::pollfd {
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
        type Handler = fn(UnixStream, &Logs) -> io::Result<()>;
        for (event, socket, name, handler) in [
            (&events[2], &listener, "logdr", serve as Handler),
            (&events[3], &control, "logd", serve_control as Handler),
        ] {
            if event.revents == 0 {
                continue;
            }
            let (stream, _) = socket.accept()?;
            // One reference per reader plus the ingestion loop.
            if Arc::strong_count(&logs) > 8 {
                eprintln!("{name}: connection limit reached");
                continue;
            }
            let reader = logs.clone();
            std::thread::Builder::new()
                .name(name.into())
                .spawn(move || {
                    // logcat -m disconnects as soon as its match count is reached.
                    if let Err(e) = handler(stream, &reader)
                        && !matches!(
                            e.kind(),
                            io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset
                        )
                    {
                        eprintln!("{name}: {e}");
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

fn buffer_size(value: &str) -> io::Result<usize> {
    let (number, scale) = match value.as_bytes().last() {
        Some(b'K' | b'k') => (&value[..value.len() - 1], 1024),
        Some(b'M' | b'm') => (&value[..value.len() - 1], 1024 * 1024),
        _ => (value, 1),
    };
    number
        .parse::<usize>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .filter(|n| (65536..=268435456).contains(n))
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid log buffer size"))
}

fn main() -> io::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or_else(|| io::Error::other("usage: aim-logd NEW_SOCKET_DIR"))?;
    if path == "--inherited" {
        let mut args = std::env::args_os().skip(2);
        let table = PathBuf::from(args.next().ok_or_else(invalid)?);
        let mut store = Store::default();
        for buffer in &mut store.buffers {
            let size = args.next().ok_or_else(invalid)?;
            buffer.limit = Some(buffer_size(size.to_str().ok_or_else(invalid)?)?);
        }
        let mut fd = || -> io::Result<i32> {
            let n = args
                .next()
                .and_then(|s| s.to_str()?.parse::<i32>().ok())
                .filter(|n| *n > 2)
                .ok_or_else(invalid)?;
            // SAFETY: F_GETFD checks that the inherited descriptor is open.
            if unsafe { libc::fcntl(n, libc::F_GETFD) } < 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(n)
        };
        let writer = fd()?;
        let reader = fd()?;
        let control = fd()?;
        if writer == reader || [writer, reader].contains(&control) || args.next().is_some() {
            return Err(invalid());
        }
        // SAFETY: init passes three distinct, open and exclusively owned sockets.
        return unsafe {
            run(
                UnixDatagram::from_raw_fd(writer),
                UnixListener::from_raw_fd(reader),
                UnixListener::from_raw_fd(control),
                Some(table),
                store,
            )
        };
    }
    std::fs::DirBuilder::new().mode(0o700).create(&path)?;
    std::env::set_current_dir(&path)?;
    let result = (|| {
        run(
            UnixDatagram::bind("logdw")?,
            UnixListener::bind("logdr")?,
            UnixListener::bind("logd")?,
            None,
            Store::default(),
        )
    })();
    for name in ["logdr", "logdw", "logd"] {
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
    fn control_operations_require_a_verified_root_and_keep_buffers_separate() {
        let mut s = Store::default();
        let mut p = packet(0, 1, 2, 3);
        p.resize(MAX_PACKET, 0);
        for _ in 0..17 {
            s.push(&p);
        }
        s.push(&packet(3, 1, 2, 7));
        for uid in [None, Some(2000)] {
            for command in ["clear 0", "setLogSize 0 65536"] {
                assert_eq!(control_request(&mut s, uid, command), "Permission Denied");
            }
        }
        let root = Some(0);
        assert_eq!(control_request(&mut s, root, "getLogSizeUsed 0"), "69632");
        assert_eq!(control_request(&mut s, root, "setLogSize 0 1234"), "busy");
        assert_eq!(
            control_request(&mut s, root, "setLogSize 0 65536"),
            "success"
        );
        assert_eq!(s.evicted, 1);
        assert_eq!(
            control_request(&mut s, root, "getLogSizeReadable 0"),
            "65536"
        );
        assert_eq!(control_request(&mut s, root, "clear 0"), "success");
        assert_eq!(control_request(&mut s, root, "getLogSize 0"), "65536");
        assert_eq!(control_request(&mut s, root, "getLogSizeUsed 0"), "0");
        assert_eq!(control_request(&mut s, root, "getLogSizeUsed 3"), "29");
        assert_eq!(control_request(&mut s, root, "clear 8"), "Range Error");
        assert_eq!(control_request(&mut s, root, "clear"), "Missing Argument");
        assert_eq!(control_request(&mut s, root, "clear 3 extra"), "Invalid");
        assert_eq!(s.buffers[3].entries.len(), 1);
    }

    #[test]
    fn time_filter_is_exclusive_at_nanosecond_precision() {
        let mut s = Store::default();
        for (sec, ns, b) in [
            (10u32, 123456788u32, 1),
            (10, 123456789, 2),
            (10, 123456790, 3),
            (11, 0, 4),
        ] {
            let mut p = packet(0, 1, 2, b);
            p[FRAME + 3..FRAME + 7].copy_from_slice(&sec.to_le_bytes());
            p[FRAME + 7..FRAME + 11].copy_from_slice(&ns.to_le_bytes());
            s.push(&p);
        }
        let q = Query::parse(b"dumpAndClose lids=0 start=10.123456789").unwrap();
        let found = s.snapshot(&q, None, 0);
        assert_eq!(found.iter().map(|e| e[28]).collect::<Vec<_>>(), [3, 4]);
        assert!(Query::parse(b"stream lids=0 start=10.1000000000").is_err());
    }

    #[test]
    fn image_buffer_limits() {
        assert_eq!(buffer_size("1M").unwrap(), 1048576);
        assert_eq!(buffer_size("64K").unwrap(), 65536);
        for size in ["0", "1K", "300M", "bad", "18446744073709551615M"] {
            assert!(buffer_size(size).is_err());
        }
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
        let records = s.snapshot(&q, Some(2), 0);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0][28], 2);
        assert_eq!(records[1][28], 3);
        assert_eq!(word(&records[0][20..]), 3);
        assert_eq!(s.snapshot(&q, Some(2), 2).len(), 1);
        assert!(s.snapshot(&q, Some(2), 3).is_empty());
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
        let all = Query::parse(b"dumpAndClose lids=0,1,2,3,4,5,6,7").unwrap();
        assert_eq!(all.ids, [true; WRITABLE]);
        for request in [
            "stream lids=6",
            "dumpAndClose lids=6,7",
            "dumpAndClose lids=0,8",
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
        let saved = s.snapshot(&q, Some(2), 0);
        p[FRAME + HEADER] = 9;
        for _ in 0..64 {
            s.push(&p);
        }
        assert_eq!(s.evicted, 1);
        assert_eq!(s.buffers[0].used, CAPACITY);
        assert_eq!(saved[1][28], 1);
        let now = s.snapshot(&q, Some(2), 0);
        assert_eq!((now[0][28], now[1][28]), (7, 9));
    }
}
