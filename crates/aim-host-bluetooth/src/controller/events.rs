//! What CoreBluetooth reports, as HCI events.

use super::*;

impl Controller {
    pub(super) fn connection_failed(&mut self, i: &Initiating, st: u8) {
        let addr = match i.peers {
            Peers::One(a) => a,
            Peers::AcceptList => Addr::default(),
        };
        self.connection_complete(i, st, 0, addr);
    }

    fn addr_of(&self, peer: PeerId) -> Addr {
        self.peers
            .iter()
            .find(|(_, p)| **p == peer)
            .map(|(a, _)| *a)
            .unwrap_or_default()
    }

    fn link_of(&mut self, peer: PeerId) -> Option<u16> {
        self.s
            .links
            .iter()
            .find(|(_, l)| l.peer == peer)
            .map(|(h, _)| *h)
    }

    /// An event from the backend.
    pub fn on_event(&mut self, e: Event) {
        match e {
            Event::Power(on) => {
                if !on {
                    let handles: Vec<u16> = self.s.links.keys().copied().collect();
                    for h in handles {
                        self.link_down(h, status::CONNECTION_TIMEOUT);
                    }
                }
            }
            Event::Advertisement {
                peer,
                addr,
                rssi,
                adv,
            } => self.advertisement(peer, addr, rssi, &adv),
            Event::Connected { peer, name, mtu } => {
                let answered = self
                    .s
                    .initiating
                    .as_mut()
                    .is_some_and(|i| i.discovering.is_none() && i.connecting.remove(&peer));
                if !answered {
                    self.backend.disconnect(peer);
                    return;
                }
                let i = self.s.initiating.as_mut().unwrap();
                i.discovering = Some((peer, name, mtu));
                let others: Vec<PeerId> = i.connecting.drain().collect();
                for p in others {
                    self.backend.disconnect(p);
                }
                self.backend.discover(peer);
                self.update_scan();
            }
            Event::ConnectFailed { peer } => self.initiation_lost(peer),
            Event::Disconnected { peer, reason } => match self.link_of(peer) {
                Some(h) => self.link_down(h, reason),
                None => self.initiation_lost(peer),
            },
            Event::Discovered { peer, services } => self.discovered(peer, services),
            Event::Read {
                peer,
                target,
                result,
            } => self.with_bearer(peer, |b| b.on_read(target, result)),
            Event::Written {
                peer,
                target,
                result,
            } => self.with_bearer(peer, |b| b.on_write(target, result)),
            Event::NotifyState { peer, char, result } => {
                self.with_bearer(peer, |b| b.on_notify_state(char, result))
            }
            Event::Value { peer, char, value } => {
                self.with_bearer(peer, |b| b.on_value(char, &value))
            }
        }
    }

    pub(super) fn advertisement(
        &mut self,
        peer: PeerId,
        addr: Addr,
        rssi: i8,
        adv: &Advertisement,
    ) {
        self.peers.insert(addr, peer);
        self.rssi.insert(peer, rssi);
        let accept = self.s.accept_list.contains(&addr);
        if let Some(i) = self.s.initiating.as_mut()
            && i.discovering.is_none()
            && adv.connectable
            && !i.connecting.contains(&peer)
            && match i.peers {
                Peers::One(a) => a == addr,
                Peers::AcceptList => accept,
            }
        {
            i.connecting.insert(peer);
            self.backend.connect(peer);
            self.update_scan();
        }
        if !self.s.scan.enabled
            || !self.s.scan.listening((self.now)())
            || self.s.scan.filter_duplicates && !self.s.scan.seen.insert(addr)
        {
            return;
        }
        if self.s.scan.extended {
            self.extended_report(addr, rssi, adv);
        } else {
            self.legacy_reports(addr, rssi, adv);
        }
    }

    fn legacy_reports(&mut self, addr: Addr, rssi: i8, adv: &Advertisement) {
        const ADV_IND: u8 = 0x00;
        const ADV_NONCONN_IND: u8 = 0x03;
        const SCAN_RSP: u8 = 0x04;
        let (data, scan_response) = adv.legacy();
        let kind = if adv.connectable {
            ADV_IND
        } else {
            ADV_NONCONN_IND
        };
        for (kind, data) in [(kind, data), (SCAN_RSP, scan_response)] {
            if kind == SCAN_RSP && data.is_empty() {
                continue;
            }
            let mut r = vec![1, kind, ADDRESS_RANDOM];
            r.extend_from_slice(&addr.0);
            r.push(data.len() as u8);
            r.extend_from_slice(&data);
            r.push(rssi as u8);
            self.le_meta(le::ADVERTISING_REPORT, &r);
        }
    }

    fn extended_report(&mut self, addr: Addr, rssi: i8, adv: &Advertisement) {
        const CONNECTABLE: u16 = 1 << 0;
        const SCANNABLE: u16 = 1 << 1;
        const LEGACY: u16 = 1 << 4;
        const MORE_DATA: u16 = 0b01 << 5;
        const NO_ADI: u8 = 0xff;
        const TX_POWER_UNKNOWN: u8 = 0x7f;
        let data = adv.data();
        // A device's data that fits a legacy PDU is reported as one (as
        // ADV_IND or ADV_NONCONN_IND, over LE 1M).
        let legacy = data.len() <= 31;
        let mut kind = if legacy { LEGACY } else { 0 };
        if adv.connectable {
            kind |= CONNECTABLE | if legacy { SCANNABLE } else { 0 };
        }
        let chunks: Vec<&[u8]> = if data.is_empty() {
            vec![&[]]
        } else {
            data.chunks(EXTENDED_REPORT_DATA).collect()
        };
        let n = chunks.len();
        for (i, chunk) in chunks.into_iter().enumerate() {
            let status = if i + 1 < n { MORE_DATA } else { 0 };
            let mut r = vec![1];
            r.extend_from_slice(&(kind | status).to_le_bytes());
            r.push(ADDRESS_RANDOM);
            r.extend_from_slice(&addr.0);
            r.push(1); // primary PHY: LE 1M
            r.push(if legacy { 0 } else { 1 }); // secondary PHY
            r.push(NO_ADI);
            r.push(adv.tx_power.map_or(TX_POWER_UNKNOWN, |p| p as u8));
            r.push(rssi as u8);
            r.extend_from_slice(&[0, 0]); // no periodic advertising
            r.push(0); // direct address type
            r.extend_from_slice(&[0; 6]);
            r.push(chunk.len() as u8);
            r.extend_from_slice(chunk);
            self.le_meta(le::EXTENDED_ADVERTISING_REPORT, &r);
        }
    }

    /// `peer` dropped out of an attempt to connect.
    fn initiation_lost(&mut self, peer: PeerId) {
        let Some(i) = self.s.initiating.as_mut() else {
            return;
        };
        let was_discovering = i.discovering.as_ref().is_some_and(|d| d.0 == peer);
        if !i.connecting.remove(&peer) && !was_discovering {
            return;
        }
        // Another device on the accept list may still answer.
        if !was_discovering && matches!(i.peers, Peers::AcceptList) {
            return;
        }
        let i = self.s.initiating.take().unwrap();
        self.connection_failed(&i, status::CONNECTION_FAILED_TO_BE_ESTABLISHED);
        self.update_scan();
    }

    fn discovered(&mut self, peer: PeerId, services: Result<Vec<crate::gatt::Service>, ()>) {
        if let Some(h) = self.link_of(peer) {
            if let Ok(services) = services {
                let link = self.s.links.get_mut(&h).unwrap();
                link.bearer.replace_db(Db::build(&link.name, &services));
                self.flush(h);
            }
            return;
        }
        let Some(i) = self.s.initiating.as_ref() else {
            return;
        };
        if i.discovering.as_ref().is_none_or(|d| d.0 != peer) {
            return;
        }
        let i = self.s.initiating.take().unwrap();
        let Ok(services) = services else {
            self.backend.disconnect(peer);
            self.connection_failed(&i, status::CONNECTION_FAILED_TO_BE_ESTABLISHED);
            self.update_scan();
            return;
        };
        let (_, name, mtu) = i.discovering.clone().unwrap();
        let handle = self.s.next_handle;
        self.s.next_handle = if handle >= 0x0eff {
            FIRST_HANDLE
        } else {
            handle + 1
        };
        self.s.links.insert(
            handle,
            Link {
                peer,
                bearer: Bearer::new(Db::build(&name, &services), mtu),
                name,
                reassembler: Reassembler::default(),
                local_reason: None,
            },
        );
        let addr = self.addr_of(peer);
        self.connection_complete(&i, status::SUCCESS, handle, addr);
        self.update_scan();
    }

    fn link_down(&mut self, handle: u16, reason: u8) {
        let Some(link) = self.s.links.remove(&handle) else {
            return;
        };
        let h = handle.to_le_bytes();
        let reason = link.local_reason.unwrap_or(reason);
        self.masked(ev::DISCONNECTION_COMPLETE, &[0, h[0], h[1], reason]);
    }

    fn with_bearer(&mut self, peer: PeerId, f: impl FnOnce(&mut Bearer)) {
        if let Some(h) = self.link_of(peer) {
            f(&mut self.s.links.get_mut(&h).unwrap().bearer);
            self.flush(h);
        }
    }

    /// Carry out what a link's bearer asks for.
    pub(super) fn flush(&mut self, handle: u16) {
        let Some(link) = self.s.links.get_mut(&handle) else {
            return;
        };
        let peer = link.peer;
        for o in link.bearer.drain() {
            match o {
                Output::Pdu(pdu) => self.send_l2cap(handle, l2cap::CID_ATT, &pdu),
                Output::Op(op) => self.backend.gatt(peer, op),
            }
        }
    }

    pub(super) fn send_l2cap(&mut self, handle: u16, cid: u16, payload: &[u8]) {
        for p in l2cap::fragment(handle, cid, payload, hci::ACL_LENGTH as usize) {
            self.out.push((kind::ACL, p));
        }
    }
}
