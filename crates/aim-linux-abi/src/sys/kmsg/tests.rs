use super::*;

#[test]
fn records_read_back_as_written() {
    let record = Record {
        prefix: 14,
        seq: 7,
        usec: 1_234_567,
        text: b"a\\b\tc\nd\x7f".to_vec(),
    };
    let line = record.line();
    assert_eq!(line, b"14,7,1234567,-;a\\x5cb\\x09c\\x0ad\\x7f\n");
    assert_eq!(Record::parse(&line), Some(record.clone()));
    assert_eq!(
        record.syslog_text(),
        b"<14>[    1.234567] a\\b\tc\n<14>[    1.234567] d\x7f\n"
    );
}

#[test]
fn prefixes_give_level_and_facility() {
    assert_eq!(parse_prefix(b"<3>boom"), (LOG_USER, 3, &b"boom"[..]));
    assert_eq!(parse_prefix(b"<14>x"), (1, 6, &b"x"[..]));
    assert_eq!(parse_prefix(b"<0>k"), (LOG_USER, 0, &b"k"[..]));
    assert_eq!(parse_prefix(b"<>e"), (LOG_USER, 0, &b"e"[..]));
    assert_eq!(
        parse_prefix(b"<3 x"),
        (LOG_USER, DEFAULT_LEVEL, &b"<3 x"[..])
    );
    assert_eq!(
        parse_prefix(b"plain"),
        (LOG_USER, DEFAULT_LEVEL, &b"plain"[..])
    );
}

#[test]
fn headers_round_trip() {
    let mut h = Header::empty();
    h.next_seq = 3;
    h.end = 900;
    h.saved_console = u64::MAX;
    assert_eq!(Header::decode(&h.encode()), Some(h));
    assert_eq!(Header::decode(&[]), None);
}

struct TestRing(Ring);

impl std::ops::Deref for TestRing {
    type Target = Ring;
    fn deref(&self) -> &Ring {
        &self.0
    }
}

impl Drop for TestRing {
    fn drop(&mut self) {
        std::fs::remove_file(&self.0.path).unwrap();
    }
}

fn ring(tag: &str) -> TestRing {
    let path = std::env::temp_dir().join(format!("aim-kmsg-{tag}-{}", std::process::id()));
    std::fs::write(&path, b"").unwrap();
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    TestRing(Ring {
        file: file.into(),
        path,
    })
}

#[test]
fn the_ring_keeps_the_newest_records() {
    let ring = ring("trim");
    let text = vec![b'x'; 1000];
    for _ in 0..200 {
        ring.append(LOG_USER, 6, &text).unwrap();
    }
    let h = ring.lock().unwrap().header;
    assert_eq!(h.next_seq, 200);
    assert!(h.end - h.first_off <= LOG_BUF_LEN);
    let records = ring.records(h.first_off, h.end).unwrap();
    assert_eq!(records.len() as u64, 200 - h.first_seq);
    assert_eq!(records.last().unwrap().1.seq, 199);
    assert!(h.punched > 0 && h.punched <= h.first_off);
}

#[test]
fn syslog_reads_consume_and_continue_cut_records() {
    let ring = ring("syslog");
    ring.append(LOG_USER, 3, b"first").unwrap();
    ring.append(LOG_USER, 4, b"second\n").unwrap();
    let first = Record::parse(&ring.line_at(HEADER).unwrap().0).unwrap();
    let whole = first.syslog_text();
    let part = syslog_read(&ring, 5).unwrap();
    assert_eq!(part, whole[..5]);
    let rest = syslog_read(&ring, 4096).unwrap();
    assert_eq!([&part[..], &rest[..]].concat()[..whole.len()], whole[..]);
    assert!(rest.ends_with(b"] second\n"));
    let h = ring.lock().unwrap().header;
    assert_eq!((h.syslog_seq, h.syslog_partial), (2, 0));
    // READ_ALL is not destructive and keeps the newest that fit.
    let all = syslog_all(&ring, 4096, false).unwrap();
    assert!(all.starts_with(b"<11>[") && all.ends_with(b"] second\n"));
    let newest = syslog_all(&ring, all.len() - 1, false).unwrap();
    assert!(newest.starts_with(b"<12>["));
    syslog_all(&ring, 0, true).unwrap();
    assert!(syslog_all(&ring, 4096, false).unwrap().is_empty());
}
