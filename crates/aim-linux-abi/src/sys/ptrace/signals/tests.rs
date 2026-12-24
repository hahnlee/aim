use super::*;
use std::time::Duration;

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
