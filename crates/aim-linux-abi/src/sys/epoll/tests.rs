use super::*;
use crate::sys::fork_state::{Reader, Writer};

/// A fork child makes the epoll again on its fd number from the
/// parent's state, with its interest list.
#[test]
fn an_epoll_is_rebuilt_from_its_saved_state() {
    fdtab::init();
    let ep = epoll_create1([0; 6]) as i32;
    let efd = super::super::event::eventfd2([0, 0o4000, 0, 0, 0, 0]) as i32;
    assert!(ep >= 0 && efd >= 0);
    let ev = [EPOLLIN as u64, 0x55];
    let add = [
        ep as u64,
        EPOLL_CTL_ADD,
        efd as u64,
        ev.as_ptr() as u64,
        0,
        0,
    ];
    assert_eq!(epoll_ctl(add), 0);
    let Some(Kind::Epoll(e)) = fdtab::get(ep) else {
        panic!("no epoll")
    };
    let mut w = Writer::default();
    save(&e, &mut w);
    let saved = w.into_bytes();
    // As in the child: the number is held by a placeholder.
    // SAFETY: replacing our own kqueue fd with /dev/null.
    unsafe {
        let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
        libc::dup2(null, ep);
        libc::close(null);
    }
    let loaded = load(&mut Reader::new(&saved));
    fdtab::insert(ep, Kind::Epoll(loaded.clone()));
    rebuild(vec![(ep, loaded)]).unwrap();
    let one = 1u64;
    super::super::event::write(efd, &one as *const u64 as u64, 8);
    let mut out = [0u64; 2];
    let n = epoll_pwait([ep as u64, out.as_mut_ptr() as u64, 1, 1000, 0, 0]);
    assert_eq!((n, out[1]), (1, 0x55));
    for fd in [ep, efd] {
        fdtab::on_close(fd);
        // SAFETY: our test fds.
        unsafe { libc::close(fd) };
    }
}

fn ctl(ep: i32, op: u64, fd: i32) -> i64 {
    let ev = [EPOLLIN as u64, 0];
    epoll_ctl([ep as u64, op, fd as u64, ev.as_ptr() as u64, 0, 0])
}

/// epoll_ctl04 and epoll_ctl05: ELOOP for a chain of more than five epolls,
/// counted below and above the new link, or for a loop; EINVAL for an epoll
/// in itself.
#[test]
fn epolls_nest_five_deep_without_a_loop() {
    let _view = crate::vfs::test_view();
    fdtab::init();
    let eps: Vec<i32> = (0..6).map(|_| epoll_create1([0; 6]) as i32).collect();
    let add = |ep: usize, fd: usize| ctl(eps[ep], EPOLL_CTL_ADD, eps[fd]);
    // 0 watches 1 watches 2, and 3 watches 4 watches 5.
    for ep in [0, 1, 3, 4] {
        assert_eq!(add(ep, ep + 1), 0);
    }
    assert_eq!(add(2, 3), -(ELOOP as i64));
    assert_eq!(add(2, 4), 0);
    assert_eq!(add(5, 0), -(ELOOP as i64));
    assert_eq!(add(2, 0), -(ELOOP as i64));
    assert_eq!(add(0, 1), -(EEXIST as i64));
    // 5 is one shallower without 4 above it.
    let more = epoll_create1([0; 6]) as i32;
    assert_eq!(ctl(eps[5], EPOLL_CTL_ADD, more), -(ELOOP as i64));
    assert_eq!(ctl(eps[2], EPOLL_CTL_DEL, eps[4]), 0);
    assert_eq!(ctl(eps[5], EPOLL_CTL_ADD, more), 0);
    let dup = super::super::fs::dup([eps[0] as u64, 0, 0, 0, 0, 0]) as i32;
    assert!(dup >= 0);
    for fd in [eps[0], dup] {
        assert_eq!(ctl(eps[0], EPOLL_CTL_ADD, fd), -(EINVAL as i64));
    }
    for fd in eps.into_iter().chain([dup, more]) {
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}
