use super::*;
use crate::gatt::{Characteristic, Descriptor, Service};

fn db() -> Db {
    Db::build(
        "Band",
        &[
            Service {
                uuid: Uuid::short(0x180d),
                primary: true,
                characteristics: vec![
                    Characteristic {
                        id: 1,
                        uuid: Uuid::short(0x2a37),
                        properties: props::NOTIFY,
                        descriptors: vec![Descriptor { id: 2, uuid: CCCD }],
                    },
                    Characteristic {
                        id: 3,
                        uuid: Uuid::short(0x2a39),
                        properties: props::WRITE | props::READ,
                        descriptors: vec![],
                    },
                ],
            },
            Service {
                uuid: Uuid::parse("6E400001-B5A3-F393-E0A9-E50E24DCCA9E").unwrap(),
                primary: true,
                characteristics: vec![Characteristic {
                    id: 4,
                    uuid: Uuid::short(0x2a19),
                    properties: props::READ | props::INDICATE,
                    descriptors: vec![Descriptor {
                        id: 5,
                        uuid: Uuid::short(0x2901),
                    }],
                }],
            },
        ],
    )
}
// Handles: 1 GAP, 2-3 Device Name, 4 GATT, 5-6 Service Changed, 7 its
// CCCD; 8 heart rate, 9-10 measurement, 11 its CCCD, 12-13 control
// point; 14 custom service, 15-16 battery level, 17 user description,
// 18 CCCD.

fn pdus(b: &mut Bearer) -> Vec<Vec<u8>> {
    b.drain()
        .into_iter()
        .map(|o| match o {
            Output::Pdu(p) => p,
            o => panic!("unexpected {o:?}"),
        })
        .collect()
}

fn one(b: &mut Bearer, req: &[u8]) -> Vec<u8> {
    b.on_pdu(req);
    let mut p = pdus(b);
    assert_eq!(p.len(), 1, "{p:?}");
    p.remove(0)
}

#[test]
fn exchange_mtu() {
    let mut b = Bearer::new(db(), 185);
    assert_eq!(one(&mut b, &[0x02, 0x00, 0x02]), vec![0x03, 185, 0]);
    assert_eq!(b.mtu, 185);
    let mut b = Bearer::new(db(), 185);
    assert_eq!(one(&mut b, &[0x02, 50, 0]), vec![0x03, 185, 0]);
    assert_eq!(b.mtu, 50);
}

#[test]
fn discover_primary_services() {
    let mut b = Bearer::new(db(), 23);
    // 16-bit services share an entry length; the 128-bit one comes in a
    // second request.
    assert_eq!(
        one(&mut b, &[0x10, 1, 0, 0xff, 0xff, 0x00, 0x28]),
        vec![
            0x11, 6, 1, 0, 3, 0, 0x00, 0x18, 4, 0, 7, 0, 0x01, 0x18, 8, 0, 13, 0, 0x0d, 0x18
        ]
    );
    let r = one(&mut b, &[0x10, 14, 0, 0xff, 0xff, 0x00, 0x28]);
    assert_eq!(&r[..6], &[0x11, 20, 14, 0, 18, 0]);
    assert_eq!(r[21], 0x6e);
    assert_eq!(
        one(&mut b, &[0x10, 19, 0, 0xff, 0xff, 0x00, 0x28]),
        vec![0x01, 0x10, 19, 0, err::ATTRIBUTE_NOT_FOUND]
    );
    assert_eq!(
        one(&mut b, &[0x10, 1, 0, 0xff, 0xff, 0x03, 0x28]),
        vec![0x01, 0x10, 1, 0, err::UNSUPPORTED_GROUP_TYPE]
    );
    // By UUID.
    assert_eq!(
        one(&mut b, &[0x06, 1, 0, 0xff, 0xff, 0x00, 0x28, 0x0d, 0x18]),
        vec![0x07, 8, 0, 13, 0]
    );
}

#[test]
fn discover_characteristics_and_descriptors() {
    let mut b = Bearer::new(db(), 23);
    assert_eq!(
        one(&mut b, &[0x08, 8, 0, 13, 0, 0x03, 0x28]),
        vec![
            0x09, 7, 9, 0, 0x10, 10, 0, 0x37, 0x2a, 12, 0, 0x0a, 13, 0, 0x39, 0x2a
        ]
    );
    assert_eq!(
        one(&mut b, &[0x04, 11, 0, 11, 0]),
        vec![0x05, 1, 11, 0, 0x02, 0x29]
    );
    assert_eq!(
        one(&mut b, &[0x04, 17, 0, 0xff, 0xff]),
        vec![0x05, 1, 17, 0, 0x01, 0x29, 18, 0, 0x02, 0x29]
    );
    assert_eq!(
        one(&mut b, &[0x04, 0, 0, 5, 0]),
        vec![0x01, 0x04, 0, 0, err::INVALID_HANDLE]
    );
}

#[test]
fn device_name_by_type_is_local() {
    let mut b = Bearer::new(db(), 23);
    assert_eq!(
        one(&mut b, &[0x08, 1, 0, 0xff, 0xff, 0x00, 0x2a]),
        vec![0x09, 6, 3, 0, b'B', b'a', b'n', b'd']
    );
    assert_eq!(
        one(&mut b, &[0x0a, 6, 0]),
        vec![0x01, 0x0a, 6, 0, err::READ_NOT_PERMITTED]
    );
}

#[test]
fn remote_reads_and_blobs() {
    let mut b = Bearer::new(db(), 23);
    b.on_pdu(&[0x0a, 13, 0]);
    assert_eq!(b.drain(), vec![Output::Op(Op::Read(Target::Char(3)))]);
    // A request meanwhile waits.
    b.on_pdu(&[0x0a, 3, 0]);
    assert!(b.drain().is_empty());
    let long: Vec<u8> = (0..40).collect();
    b.on_read(Target::Char(3), Ok(long.clone()));
    let p = pdus(&mut b);
    assert_eq!(p.len(), 2);
    assert_eq!(p[0][0], 0x0b);
    assert_eq!(&p[0][1..], &long[..22]);
    assert_eq!(p[1], vec![0x0b, b'B', b'a', b'n', b'd']);
    // The blob comes from the value already read.
    assert_eq!(one(&mut b, &[0x0c, 13, 0, 22, 0])[1..], long[22..]);
    assert_eq!(one(&mut b, &[0x0c, 13, 0, 40, 0]), vec![0x0d]);
    assert_eq!(
        one(&mut b, &[0x0c, 13, 0, 41, 0]),
        vec![0x01, 0x0c, 13, 0, err::INVALID_OFFSET]
    );
    // Errors from the device pass through; a characteristic that is not
    // readable is refused here.
    b.on_pdu(&[0x0a, 17, 0]);
    assert_eq!(b.drain(), vec![Output::Op(Op::Read(Target::Desc(5)))]);
    b.on_read(Target::Desc(5), Err(0x05));
    assert_eq!(pdus(&mut b), vec![vec![0x01, 0x0a, 17, 0, 0x05]]);
    assert_eq!(
        one(&mut b, &[0x0a, 10, 0]),
        vec![0x01, 0x0a, 10, 0, err::READ_NOT_PERMITTED]
    );
    assert_eq!(
        one(&mut b, &[0x0a, 99, 0]),
        vec![0x01, 0x0a, 99, 0, err::INVALID_HANDLE]
    );
    // Read by type of a device value.
    b.on_pdu(&[0x08, 14, 0, 0xff, 0xff, 0x19, 0x2a]);
    assert_eq!(b.drain(), vec![Output::Op(Op::Read(Target::Char(4)))]);
    b.on_read(Target::Char(4), Ok(vec![87]));
    assert_eq!(pdus(&mut b), vec![vec![0x09, 3, 16, 0, 87]]);
}

#[test]
fn writes() {
    let mut b = Bearer::new(db(), 23);
    b.on_pdu(&[0x12, 13, 0, 1, 2]);
    assert_eq!(
        b.drain(),
        vec![Output::Op(Op::Write {
            target: Target::Char(3),
            value: vec![1, 2],
            with_response: true
        })]
    );
    b.on_write(Target::Char(3), Ok(()));
    assert_eq!(pdus(&mut b), vec![vec![0x13]]);
    b.on_pdu(&[0x52, 13, 0, 9]);
    assert_eq!(
        b.drain(),
        vec![Output::Op(Op::Write {
            target: Target::Char(3),
            value: vec![9],
            with_response: false
        })]
    );
    assert_eq!(
        one(&mut b, &[0x12, 3, 0, 1]),
        vec![0x01, 0x12, 3, 0, err::WRITE_NOT_PERMITTED]
    );
    assert_eq!(
        one(&mut b, &[0x12, 16, 0, 1]),
        vec![0x01, 0x12, 16, 0, err::WRITE_NOT_PERMITTED]
    );
    // A long write: prepared parts, one GATT write on execute.
    assert_eq!(
        one(&mut b, &[0x16, 13, 0, 0, 0, 1, 2, 3]),
        vec![0x17, 13, 0, 0, 0, 1, 2, 3]
    );
    assert_eq!(
        one(&mut b, &[0x16, 13, 0, 3, 0, 4]),
        vec![0x17, 13, 0, 3, 0, 4]
    );
    b.on_pdu(&[0x18, 1]);
    assert_eq!(
        b.drain(),
        vec![Output::Op(Op::Write {
            target: Target::Char(3),
            value: vec![1, 2, 3, 4],
            with_response: true
        })]
    );
    b.on_write(Target::Char(3), Ok(()));
    assert_eq!(pdus(&mut b), vec![vec![0x19]]);
    assert_eq!(one(&mut b, &[0x18, 0]), vec![0x19]);
}

#[test]
fn notifications_and_indications() {
    let mut b = Bearer::new(db(), 23);
    // Unsubscribed values are dropped.
    b.on_value(1, &[1, 2]);
    assert!(b.drain().is_empty());
    b.on_pdu(&[0x12, 11, 0, 1, 0]);
    assert_eq!(
        b.drain(),
        vec![Output::Op(Op::SetNotify {
            char: 1,
            enable: true
        })]
    );
    b.on_notify_state(1, Ok(()));
    assert_eq!(pdus(&mut b), vec![vec![0x13]]);
    assert_eq!(one(&mut b, &[0x0a, 11, 0]), vec![0x0b, 1, 0]);
    b.on_value(1, &[0x06, 72]);
    assert_eq!(pdus(&mut b), vec![vec![0x1b, 10, 0, 0x06, 72]]);

    // Indications wait for the confirmation.
    b.on_pdu(&[0x12, 18, 0, 2, 0]);
    assert_eq!(
        b.drain(),
        vec![Output::Op(Op::SetNotify {
            char: 4,
            enable: true
        })]
    );
    b.on_notify_state(4, Ok(()));
    assert_eq!(pdus(&mut b), vec![vec![0x13]]);
    b.on_value(4, &[50]);
    b.on_value(4, &[49]);
    assert_eq!(pdus(&mut b), vec![vec![0x1d, 16, 0, 50]]);
    b.on_pdu(&[0x1e]);
    assert_eq!(pdus(&mut b), vec![vec![0x1d, 16, 0, 49]]);

    // Unsubscribing tells the device.
    b.on_pdu(&[0x12, 11, 0, 0, 0]);
    assert_eq!(
        b.drain(),
        vec![Output::Op(Op::SetNotify {
            char: 1,
            enable: false
        })]
    );
    b.on_notify_state(1, Err(0x0e));
    assert_eq!(pdus(&mut b), vec![vec![0x01, 0x12, 11, 0, 0x0e]]);
}

#[test]
fn service_changed() {
    let mut b = Bearer::new(db(), 23);
    assert_eq!(one(&mut b, &[0x12, 7, 0, 2, 0]), vec![0x13]);
    b.replace_db(Db::build("Band", &[]));
    assert_eq!(pdus(&mut b), vec![vec![0x1d, 6, 0, 1, 0, 18, 0]]);
}

#[test]
fn malformed_and_unsupported() {
    let mut b = Bearer::new(db(), 23);
    assert_eq!(
        one(&mut b, &[0x0a, 3]),
        vec![0x01, 0x0a, 0, 0, err::INVALID_PDU]
    );
    assert_eq!(
        one(&mut b, &[0x0e, 3, 0, 4, 0]),
        vec![0x01, 0x0e, 0, 0, err::REQUEST_NOT_SUPPORTED]
    );
    b.on_pdu(&[0xd2, 3, 0]);
    assert!(b.drain().is_empty());
}
