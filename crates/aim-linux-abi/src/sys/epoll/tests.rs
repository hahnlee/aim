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

fn ready(ep: i32) -> i64 {
    let mut out = [0u64; 2];
    epoll_pwait([ep as u64, out.as_mut_ptr() as u64, 1, 0, 0, 0])
}

fn new() -> i32 {
    epoll_create1([0; 6]) as i32
}

fn close(fds: &[i32]) {
    for &fd in fds {
        assert_eq!(super::super::fs::close([fd as u64, 0, 0, 0, 0, 0]), 0);
    }
}

/// A readable eventfd.
fn readable() -> i32 {
    super::super::event::eventfd2([1, 0o4000, 0, 0, 0, 0]) as i32
}

/// Links Darwin refuses for the level its kqueues got from earlier ones.
#[test]
fn a_tree_of_epolls_is_built_in_any_order() {
    let _view = crate::vfs::test_view();
    fdtab::init();
    let efd = readable();
    // The outer and the inner link before the one between.
    let [a, b, c, d] = [new(), new(), new(), new()];
    for (ep, fd) in [(d, efd), (a, b), (c, d), (b, c)] {
        assert_eq!(ctl(ep, EPOLL_CTL_ADD, fd), 0);
    }
    assert_eq!([a, b, c, d].map(ready), [1; 4]);
    // A change of a link whose inner epoll grew since adds it again.
    let deeper = new();
    assert_eq!(ctl(c, EPOLL_CTL_DEL, d), 0);
    assert_eq!([a, b, c].map(ready), [0; 3]);
    assert_eq!(ctl(deeper, EPOLL_CTL_ADD, d), 0);
    assert_eq!(ctl(c, EPOLL_CTL_ADD, deeper), 0);
    assert_eq!(ctl(b, EPOLL_CTL_MOD, c), 0);
    assert_eq!([a, b, c].map(ready), [1; 3]);
    close(&[a, b, c, d, deeper]);
    // A leaf, then a deep one.
    let [top, leaf, e, f, g] = [new(), new(), new(), new(), new()];
    for (ep, fd) in [(g, efd), (f, g), (e, f), (top, leaf), (top, e)] {
        assert_eq!(ctl(ep, EPOLL_CTL_ADD, fd), 0);
    }
    assert_eq!(ready(top), 1);
    close(&[top, leaf, e, f, g]);
    // One link reversed over and over.
    let [a, b] = [new(), new()];
    for turn in 0..8 {
        let (ep, fd) = if turn % 2 == 0 { (a, b) } else { (b, a) };
        assert_eq!(ctl(ep, EPOLL_CTL_ADD, fd), 0, "turn {turn}");
        assert_eq!(ctl(ep, EPOLL_CTL_DEL, fd), 0);
    }
    close(&[a, b, efd]);
}

/// A fork child keeps nested epolls whatever order their lists are in.
#[test]
fn nested_epolls_are_rebuilt_in_any_order() {
    if fdtab::isolated_kernel_test("sys::epoll::tests::nested_epolls_are_rebuilt_in_any_order") {
        return;
    }
    let _view = crate::vfs::test_view();
    fdtab::init();
    let efd = readable();
    // Each round hashes the lists anew.
    for round in 0..16 {
        let [top, leaf, a, b, c] = [new(), new(), new(), new(), new()];
        for (ep, fd) in [(c, efd), (b, c), (a, b), (top, a), (top, leaf), (top, c)] {
            assert_eq!(ctl(ep, EPOLL_CTL_ADD, fd), 0);
        }
        let mut eps = vec![top, leaf, a, b, c];
        eps.rotate_left(round % 5);
        let mut loaded = Vec::new();
        for fd in eps.clone() {
            let Some(Kind::Epoll(ep)) = fdtab::get(fd) else {
                panic!("no epoll")
            };
            let mut w = Writer::default();
            save(&ep, &mut w);
            loaded.push((fd, load(&mut Reader::new(&w.into_bytes()))));
        }
        for (fd, ep) in &loaded {
            // SAFETY: as in the child, a placeholder on the number.
            unsafe {
                let null = libc::open(c"/dev/null".as_ptr(), libc::O_RDONLY);
                libc::dup2(null, *fd);
                libc::close(null);
            }
            fdtab::insert(*fd, Kind::Epoll(ep.clone()));
        }
        rebuild(loaded.clone()).unwrap();
        let kept = |fd: i32| {
            let ep = &loaded.iter().find(|(number, _)| *number == fd).unwrap().1;
            ep.interest.lock().unwrap().len()
        };
        assert_eq!(
            [top, leaf, a, b, c].map(kept),
            [3, 0, 1, 1, 1],
            "round {round}"
        );
        assert_eq!([top, leaf, a, b, c].map(ready), [1, 0, 1, 1, 1]);
        close(&eps);
    }
    close(&[efd]);
}
