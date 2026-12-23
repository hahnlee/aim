use super::deliver::take;
use super::*;

#[test]
fn retired_guest_state_never_receives_a_handler() {
    const TEST: &str = "sys::signal::exit_tests::retired_guest_state_never_receives_a_handler";
    let modes = ["__thread_exit", "__group_exit", "__group_fault"];
    let mode = std::env::args().find(|a| modes.contains(&a.as_str()));
    let Some(mode) = mode else {
        for mode in modes {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", TEST, "--skip", mode, "--nocapture"])
                .spawn()
                .unwrap();
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                if let Some(status) = child.try_wait().unwrap() {
                    assert!(status.success(), "{mode}: {status}");
                    break;
                }
                if std::time::Instant::now() >= deadline {
                    child.kill().unwrap();
                    child.wait().unwrap();
                    panic!("{mode}: delivery onto retired state hung");
                }
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        return;
    };

    let ctx = context::init_thread();
    install_host_handlers();
    let th = thread::current().unwrap();
    // A pending handler was already taken by an interrupted syscall.
    ACTIONS.lock().unwrap()[9].handler = 0x1234;
    ACTIONS.lock().unwrap()[10].handler = 0x1234;
    assert_eq!(send_thread(th, Siginfo::new(10, sigframe::SI_TKILL)), 0);
    assert!(interrupted(th));
    if mode == "__thread_exit" {
        th.begin_exit();
    } else {
        // This subprocess owns both contexts. A peer in a host call
        // must finish that call but must never resume its guest.
        let (tx, rx) = std::sync::mpsc::channel();
        let (resume, wait) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let peer = context::init_thread();
            tx.send(0).unwrap();
            wait.recv().unwrap();
            let peer_thread = thread::current().unwrap();
            assert!(thread::exiting_peer());
            assert_eq!(peer_thread.sig.attn.load(SeqCst), 1);
            assert!(take(peer_thread).is_none());
            if mode == "__group_fault" {
                // SAFETY: the peer owns this context and synthetic fault.
                unsafe {
                    let mut mc: DarwinMcontext = std::mem::zeroed();
                    mc.pc = super::super::arena::LO;
                    mc.esr = 0x9200_0006;
                    peer_thread.sig.mask.store(bit(11), SeqCst);
                    assert_eq!(guest_fault(&*peer, libc::SIGSEGV, 1, 0, &mut mc), Some(11));
                    peer_thread.sig.mask.store(0, SeqCst);
                    tx.send(peer_thread.sig.attn.load(SeqCst)).unwrap();
                    let _ = guest_fault(&*peer, libc::SIGSEGV, 1, 0, &mut mc);
                }
            } else {
                tx.send(peer_thread.sig.attn.load(SeqCst)).unwrap();
                linux_abi_deliver(peer);
            }
            tx.send(2).unwrap();
        });
        assert_eq!(rx.recv().unwrap(), 0);
        thread::begin_group_exit();
        resume.send(()).unwrap();
        assert_eq!(rx.recv().unwrap(), 1);
        assert_eq!(
            rx.recv_timeout(std::time::Duration::from_millis(30)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        );
    }
    // The guest stack is gone. Both syscall-exit and real host-carrier
    // delivery must leave it untouched, including the stashed handler.
    unsafe {
        (*ctx).sp = 1;
        (*ctx).pc = 0x5678;
        (*ctx).in_host = 0;
        linux_abi_deliver(ctx);
        assert_eq!(libc::pthread_kill(libc::pthread_self(), CARRIER), 0);
        assert_eq!(((*ctx).sp, (*ctx).pc), (1, 0x5678));
        let mut mc: DarwinMcontext = std::mem::zeroed();
        mc.pc = 0x5678;
        mc.sp = 1;
        mc.esr = 0x9200_0006;
        // A genuine fault still takes the fatal path, never a guest
        // handler or an ignored/retried SIGSEGV.
        assert_eq!(guest_fault(&*ctx, libc::SIGSEGV, 1, 0, &mut mc), Some(11));
    }
}
