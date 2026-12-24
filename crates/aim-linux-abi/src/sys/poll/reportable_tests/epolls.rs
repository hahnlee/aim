//! `ep_eventpoll_poll`: an epoll fd is readable while one of its interests
//! is ready, not for what was ready and is gone (#3522).

use super::*;
use std::time::{Duration, Instant};

const EPOLLONESHOT: u32 = 1 << 30;
const EPOLLET: u32 = 1 << 31;

fn pipe() -> (i64, i64) {
    let mut ends = [0i32; 2];
    let ends_at = ends.as_mut_ptr() as u64;
    assert_eq!(fs::pipe2([ends_at, O_NONBLOCK | O_CLOEXEC, 0, 0, 0, 0]), 0);
    (ends[0].into(), ends[1].into())
}

fn write(fd: i64) {
    assert_eq!(fs::write([fd as u64, b"x".as_ptr() as u64, 1, 0, 0, 0]), 1);
}

fn read(fd: i64) {
    let mut byte = 0u8;
    let at = &mut byte as *mut u8 as u64;
    assert_eq!(fs::read([fd as u64, at, 1, 0, 0, 0]), 1);
}

/// What poll, select and a level-triggered epoll around `ep` find.
fn seen(ep: i64, outer: i64) -> [i64; 3] {
    [polled(ep, POLLIN).0, selected(ep).0, waited(outer, 0).0]
}

#[test]
fn an_epoll_is_not_readable_for_what_was_read() {
    let _view = crate::vfs::test_view();
    for flags in [0, EPOLLET, EPOLLONESHOT] {
        // Each look first, as the first one clears what is stale.
        for first in 0..3 {
            let (reader, writer) = pipe();
            let ep = watching(reader, 0x1 | flags);
            let outer = watching(ep, 0x1);
            write(writer);
            for _ in 0..2 {
                assert_eq!(seen(ep, outer), [1; 3], "flags {flags:#x}");
            }
            read(reader);
            let mut now = [0; 3];
            now[first] = match first {
                0 => polled(ep, POLLIN).0,
                1 => selected(ep).0,
                _ => waited(outer, 0).0,
            };
            assert_eq!(now, [0; 3], "flags {flags:#x} look {first}");
            // A wait that starts then sleeps until there is more.
            write(writer);
            read(reader);
            let (start, cpu) = (Instant::now(), thread_cpu());
            assert_eq!(waited(outer, 100).0, 0);
            assert!(start.elapsed() >= Duration::from_millis(100));
            assert!(thread_cpu() - cpu < 20_000_000);
            write(writer);
            assert_eq!(seen(ep, outer), [1; 3], "flags {flags:#x}");
            // The looks left the interest to its own wait.
            assert_eq!(waited(ep, 0), (1, 0x1), "flags {flags:#x}");
            let again = i64::from(flags == 0);
            assert_eq!(waited(ep, 0).0, again, "flags {flags:#x}");
            assert_eq!(seen(ep, outer), [again; 3], "flags {flags:#x}");
            close(&[outer, ep, reader, writer]);
        }
    }
}

/// An edge-triggered interest in an epoll reports once however often the
/// epoll is waited on, and again for more.
#[test]
fn an_edge_on_an_epoll_is_reported_once() {
    let _view = crate::vfs::test_view();
    let (reader, writer) = pipe();
    let ep = watching(reader, 0x1);
    let edge = watching(ep, 0x1 | EPOLLET);
    for _ in 0..2 {
        write(writer);
        assert_eq!((waited(edge, 0).0, waited(edge, 50).0), (1, 0));
        read(reader);
        assert_eq!(waited(edge, 0).0, 0);
        assert_eq!(waited(ep, 0).0, 0);
    }
    close(&[edge, ep, reader, writer]);
}

/// What this layer keeps of a socket, which no knote fires for, is ready
/// to a poll of the epoll too, a blocked one included.
#[test]
fn an_epoll_is_readable_for_an_unconnected_tcp_socket() {
    let _view = crate::vfs::test_view();
    let socket = crate::sys::net::socket([2, 1 | O_NONBLOCK, 0, 0, 0, 0]);
    assert!(socket >= 0);
    let ep = watching(socket, 0x1);
    let outer = watching(ep, 0x1);
    assert_eq!(waited(ep, 0), (1, 0x10));
    assert_eq!(seen(ep, outer), [1; 3]);
    let mut entry = libc::pollfd {
        fd: ep as i32,
        events: POLLIN,
        revents: 0,
    };
    let mut timeout = [5i64, 0];
    let start = Instant::now();
    let at = timeout.as_mut_ptr() as u64;
    assert_eq!(ppoll([&mut entry as *mut _ as u64, 1, at, 0, 0, 0]), 1);
    assert!(start.elapsed() < Duration::from_secs(2));
    close(&[outer, ep, socket]);
}

/// A vnode note outside the watch's mask is no event.
#[test]
fn an_epoll_is_not_readable_for_an_unwatched_inotify_event() {
    let (_view, dir) = crate::vfs::test_view();
    let name = format!("epoll-inotify-{}", std::process::id());
    let host = dir.join("data").join(&name);
    std::fs::write(&host, b"").unwrap();
    let guest = std::ffi::CString::new(format!("/data/{name}")).unwrap();
    let ino = inotify::inotify_init1([O_NONBLOCK, 0, 0, 0, 0, 0]);
    // IN_MODIFY alone.
    let watch = inotify::inotify_add_watch([ino as u64, guest.as_ptr() as u64, 0x2, 0, 0, 0]);
    assert!(watch >= 0, "{watch}");
    let path = std::ffi::CString::new(host.to_str().unwrap()).unwrap();
    for first in 0..3 {
        let ep = watching(ino, 0x1);
        let outer = watching(ep, 0x1);
        // SAFETY: the file made above.
        assert_eq!(unsafe { libc::chmod(path.as_ptr(), 0o600 + first) }, 0);
        let now = match first {
            0 => polled(ep, POLLIN).0,
            1 => selected(ep).0,
            _ => waited(outer, 0).0,
        };
        assert_eq!(now, 0, "look {first}");
        close(&[outer, ep]);
    }
    let ep = watching(ino, 0x1);
    let outer = watching(ep, 0x1);
    std::fs::write(&host, b"x").unwrap();
    assert_eq!(waited(outer, 2000).0, 1);
    assert_eq!(seen(ep, outer), [1; 3]);
    close(&[outer, ep, ino]);
    std::fs::remove_file(&host).unwrap();
}
