use super::*;

#[test]
fn socket_names_fit_and_end_in_nul() {
    let (a, len) = sockaddr("12345.sock");
    assert_eq!(len as usize, 2 + 10 + 1);
    assert_eq!(a.sun_path[10], 0);
}

#[test]
fn process_ends_only_after_its_signal_replies() {
    use std::sync::mpsc::{self, RecvTimeoutError};
    static ANSWERS: Answers = Answers::new();
    let answering = ANSWERS.begin().unwrap();
    let (done, ended) = mpsc::channel();
    let ending = std::thread::spawn(move || {
        ANSWERS.end();
        done.send(()).unwrap();
    });
    assert_eq!(
        ended.recv_timeout(Duration::from_millis(300)),
        Err(RecvTimeoutError::Timeout)
    );
    // Requests taken once the process is ending are not waited for.
    assert!(ANSWERS.begin().is_none());
    drop(answering);
    ended.recv_timeout(Duration::from_secs(2)).unwrap();
    ending.join().unwrap();
}

#[test]
fn overlapping_signal_requests_cannot_hold_the_exit_back() {
    use std::sync::mpsc;
    static ANSWERS: Answers = Answers::new();
    // A peer whose requests always overlap: it takes the next before
    // its previous one is answered.
    let first = ANSWERS.begin().unwrap();
    let peer = std::thread::spawn(move || {
        let mut held = Some(first);
        while held.is_some() {
            let next = ANSWERS.begin();
            std::thread::sleep(Duration::from_millis(1));
            held = next;
        }
    });
    let (done, ended) = mpsc::channel();
    let ending = std::thread::spawn(move || {
        ANSWERS.end();
        done.send(()).unwrap();
    });
    ended.recv_timeout(Duration::from_secs(2)).unwrap();
    ending.join().unwrap();
    peer.join().unwrap();
}

#[test]
fn exited_thread_keeps_its_route_until_wait_delivers() {
    use std::os::fd::AsRawFd;
    use std::os::unix::net::UnixStream;
    use std::sync::mpsc::{self, RecvTimeoutError};

    let peer = unsafe { libc::getpid() };
    let end_thread = |tracer| {
        let reservation = crate::sys::pidns::tids::allocate().unwrap();
        let tid = reservation.tid;
        tracee::lock().attach(
            tid,
            Traced {
                tracer,
                options: 0,
                trap: false,
                stopped: None,
                report: None,
                message: 0,
            },
        );
        tracee::thread_ended(tid, 3 << 8, Some(reservation));
        tid
    };
    let tid = end_thread(peer);
    let (done, exited) = mpsc::channel();
    let ending = std::thread::spawn(move || {
        tracee::process_ending(0);
        done.send(()).unwrap();
    });
    assert_eq!(
        exited.recv_timeout(Duration::from_millis(300)),
        Err(RecvTimeoutError::Timeout)
    );
    assert_eq!(thread::owner(tid), peer);

    // Notification is only a wakeup: a cancelled blocking receive
    // must not consume the exit report.
    let (writer, reader) = UnixStream::pair().unwrap();
    notify(writer.as_raw_fd(), peer, tid);
    assert_eq!(Reader::new(&recv(reader.as_raw_fd()).unwrap()).i64(), 0);
    assert_eq!(thread::owner(tid), peer);

    // A failed status write also leaves it available for another wait.
    writer.shutdown(std::net::Shutdown::Write).unwrap();
    assert!(!wait_status(writer.as_raw_fd(), peer, tid));
    assert!(tracee::lock().ended.contains_key(&tid));
    let (writer, reader) = UnixStream::pair().unwrap();
    assert!(wait_status(writer.as_raw_fd(), peer, tid));
    let bytes = recv(reader.as_raw_fd()).unwrap();
    let mut reply = Reader::new(&bytes);
    assert_eq!(reply.i64(), 1);
    assert_eq!(reply.i32(), 3 << 8);
    exited.recv_timeout(Duration::from_secs(2)).unwrap();
    ending.join().unwrap();
    assert_eq!(thread::owner(tid), 0);

    // An automatic attach may never get a connection. Such a tracer's
    // death must still release the report and allow process teardown.
    let mut tracer = std::process::Command::new("/bin/sleep")
        .arg("0.3")
        .spawn()
        .unwrap();
    let tid = end_thread(tracer.id() as i32);
    tracee::process_ending(0);
    assert!(tracer.wait().unwrap().success());
    assert_eq!(thread::owner(tid), 0);
    assert!(tracee::lock().ended.is_empty());
}
