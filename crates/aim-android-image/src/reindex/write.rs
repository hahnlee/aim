//! Writing the merged dex file.

use super::*;

/// Where the items are in a written dex: each old item's offset by its old
/// offset, and the new string data and type lists.
#[derive(Default, PartialEq)]
pub(super) struct Offsets {
    pub(super) old: HashMap<u32, u32>,
    pub(super) strings: Vec<u32>,
    type_lists: Vec<u32>,
}

impl Offsets {
    fn of(&self, old: u32) -> u32 {
        if old == 0 {
            return 0;
        }
        self.old.get(&old).copied().unwrap_or(0)
    }
}

pub(super) struct Writer<'a, 'p> {
    pub(super) old: &'a Old<'a>,
    pub(super) plan: &'p Plan,
    prev: &'p Offsets,
    pub(super) out: Vec<u8>,
    pub(super) next: Offsets,
}

impl<'a, 'p> Writer<'a, 'p> {
    /// Writes the dex with the offsets of the previous pass; returns it
    /// and the offsets it has.
    pub(super) fn write(
        old: &'a Old<'a>,
        plan: &'p Plan,
        prev: &'p Offsets,
    ) -> Result<(Vec<u8>, Offsets)> {
        let mut w = Writer {
            old,
            plan,
            prev,
            out: vec![0; HEADER_SIZE],
            next: Offsets::default(),
        };
        let d = old.data;
        let mut map = vec![(0u16, 1u32, 0u32)];

        let strings_off = w.out.len();
        let mut new_string = 0;
        for i in 0..old.strings.1 + plan.new_strings.len() {
            let off = if plan
                .strings
                .at
                .get(new_string)
                .copied()
                .map(|a| a as usize + new_string)
                == Some(i)
            {
                new_string += 1;
                prev.strings.get(new_string - 1).copied().unwrap_or(0)
            } else {
                prev.of(old.string(i - new_string)?.1)
            };
            w.u32(off);
        }
        map.push((
            STRING_ID,
            (old.strings.1 + plan.new_strings.len()) as u32,
            strings_off as u32,
        ));

        let types_off = w.out.len();
        let types = merge(
            (0..old.types.1).map(|i| old.type_string(i).map(|s| plan.strings.map(s))),
            &plan.types,
            plan.new_types.iter().map(|&s| Ok(s)),
        )?;
        for s in &types {
            w.u32(*s);
        }
        map.push((TYPE_ID, types.len() as u32, types_off as u32));

        let protos_off = w.out.len();
        let mut new_list = 0;
        let protos = merge(
            (0..old.protos.1).map(|i| {
                let (shorty, ret, _, params) = old.proto(i)?;
                Ok((
                    plan.strings.map(shorty),
                    plan.types.map(ret),
                    prev.of(params),
                ))
            }),
            &plan.protos,
            plan.new_protos.iter().map(|(shorty, ret, params, shared)| {
                let params = match shared {
                    _ if params.is_empty() => 0,
                    Some(off) => prev.of(*off),
                    None => {
                        new_list += 1;
                        prev.type_lists.get(new_list - 1).copied().unwrap_or(0)
                    }
                };
                Ok((*shorty, *ret, params))
            }),
        )?;
        for (shorty, ret, params) in &protos {
            w.u32(*shorty);
            w.u32(*ret);
            w.u32(*params);
        }
        map.push((PROTO_ID, protos.len() as u32, protos_off as u32));

        let fields_off = w.out.len();
        for i in 0..old.fields.1 {
            let at = old.fields.0 + 8 * i;
            w.u16(plan.types.map(u32::from(u16_at(d, at)?)) as u16);
            w.u16(plan.types.map(u32::from(u16_at(d, at + 2)?)) as u16);
            w.u32(plan.strings.map(u32_at(d, at + 4)?));
        }
        map.push((FIELD_ID, old.fields.1 as u32, fields_off as u32));

        let methods_off = w.out.len();
        let methods = merge(
            (0..old.methods.1).map(|i| {
                let (class, proto, name) = old.method(i)?;
                Ok((
                    plan.types.map(class),
                    plan.protos.map(proto),
                    plan.strings.map(name),
                ))
            }),
            &plan.methods,
            plan.new_methods.iter().map(|&m| Ok(m)),
        )?;
        for (class, proto, name) in &methods {
            w.u16(*class as u16);
            w.u16(*proto as u16);
            w.u32(*name);
        }
        map.push((METHOD_ID, methods.len() as u32, methods_off as u32));

        let classes_off = w.out.len();
        for i in 0..old.classes.1 {
            let at = old.classes.0 + 32 * i;
            let f = |k: usize| u32_at(d, at + 4 * k);
            w.u32(plan.types.map(f(0)?));
            w.u32(f(1)?);
            w.u32(plan.types.map(f(2)?));
            w.u32(prev.of(f(3)?));
            w.u32(plan.strings.map(f(4)?));
            for k in 5..8 {
                w.u32(prev.of(f(k)?));
            }
        }
        map.push((CLASS_DEF, old.classes.1 as u32, classes_off as u32));

        let data_off = w.out.len();
        let data_sections: Vec<(u16, u32, u32)> = old.sections[7..old.sections.len() - 1].to_vec();
        for (kind, count, offset) in data_sections {
            let aligned = matches!(
                kind,
                TYPE_LIST | ANNOTATION_SET_REF_LIST | ANNOTATION_SET | CODE | ANNOTATIONS_DIRECTORY
            );
            if aligned {
                w.align();
            }
            let start = w.out.len() as u32;
            let mut at = offset as usize;
            for _ in 0..count {
                if aligned {
                    at = align4(at);
                    w.align();
                }
                w.next.old.insert(at as u32, w.out.len() as u32);
                at = w.item(kind, at)?;
            }
            let mut added = 0;
            if kind == STRING_DATA {
                for s in &plan.new_strings {
                    w.next.strings.push(w.out.len() as u32);
                    w.out.extend(string_data(s));
                    added += 1;
                }
            } else if kind == TYPE_LIST {
                for list in &plan.new_type_lists {
                    w.align();
                    w.next.type_lists.push(w.out.len() as u32);
                    w.u32(list.len() as u32);
                    for &t in list {
                        w.u16(t as u16);
                    }
                    added += 1;
                }
            }
            map.push((kind, count + added, start));
        }

        w.align();
        let map_off = w.out.len();
        map.push((MAP_LIST, 1, map_off as u32));
        w.u32(map.len() as u32);
        for &(kind, count, offset) in &map {
            w.u16(kind);
            w.u16(0);
            w.u32(count);
            w.u32(offset);
        }

        let mut out = w.out;
        let size = out.len();
        let mut header = Vec::with_capacity(HEADER_SIZE);
        header.extend_from_slice(&d[..8]);
        header.resize(32, 0);
        let counts =
            |count: usize, off: usize| [count as u32, if count == 0 { 0 } else { off as u32 }];
        for v in [
            size as u32,
            HEADER_SIZE as u32,
            0x1234_5678,
            0,
            0,
            map_off as u32,
        ]
        .into_iter()
        .chain(counts(old.strings.1 + plan.new_strings.len(), strings_off))
        .chain(counts(types.len(), types_off))
        .chain(counts(protos.len(), protos_off))
        .chain(counts(old.fields.1, fields_off))
        .chain(counts(methods.len(), methods_off))
        .chain(counts(old.classes.1, classes_off))
        .chain([(size - data_off) as u32, data_off as u32])
        {
            header.extend(v.to_le_bytes());
        }
        out[..HEADER_SIZE].copy_from_slice(&header);
        dex::fix_checksums(&mut out);
        Ok((out, w.next))
    }

    pub(super) fn u16(&mut self, v: u16) {
        self.out.extend(v.to_le_bytes());
    }

    pub(super) fn u32(&mut self, v: u32) {
        self.out.extend(v.to_le_bytes());
    }

    pub(super) fn uleb(&mut self, v: u32) {
        put_uleb(&mut self.out, v);
    }

    fn align(&mut self) {
        self.out.resize(align4(self.out.len()), 0);
    }

    /// Copies the leb128 at `at` as it is.
    fn copy_leb(&mut self, at: &mut usize) -> Result<()> {
        let start = *at;
        uleb(self.old.data, at)?;
        self.out.extend_from_slice(&self.old.data[start..*at]);
        Ok(())
    }

    pub(super) fn string(&self, i: u32) -> u32 {
        self.plan.strings.map(i)
    }

    fn type_(&self, i: u32) -> u32 {
        self.plan.types.map(i)
    }

    pub(super) fn method(&self, i: u32) -> u32 {
        self.plan.methods.map(i)
    }

    /// A `uleb128p1` index remapped by `map`.
    fn p1(&mut self, at: &mut usize, map: fn(&Self, u32) -> u32) -> Result<()> {
        let v = uleb(self.old.data, at)?;
        let v = if v == 0 { 0 } else { map(self, v - 1) + 1 };
        self.uleb(v);
        Ok(())
    }

    /// Writes the item of `kind` at `at`; returns where it ends.
    pub(super) fn item(&mut self, kind: u16, at: usize) -> Result<usize> {
        let d = self.old.data;
        let mut at = at;
        match kind {
            STRING_DATA => {
                let start = at;
                uleb(d, &mut at)?;
                at += d[at..]
                    .iter()
                    .position(|b| *b == 0)
                    .ok_or("dex: unterminated string")?
                    + 1;
                self.out.extend_from_slice(&d[start..at]);
            }
            TYPE_LIST => {
                let n = u32_at(d, at)?;
                self.u32(n);
                for k in 0..n as usize {
                    let t = self.type_(u32::from(u16_at(d, at + 4 + 2 * k)?));
                    self.u16(t as u16);
                }
                at += 4 + 2 * n as usize;
            }
            ANNOTATION_SET_REF_LIST | ANNOTATION_SET => {
                let n = u32_at(d, at)?;
                self.u32(n);
                for k in 0..n as usize {
                    let off = self.prev.of(u32_at(d, at + 4 + 4 * k)?);
                    self.u32(off);
                }
                at += 4 + 4 * n as usize;
            }
            CLASS_DATA => {
                let counts: Vec<u32> = (0..4).map(|_| uleb(d, &mut at)).collect::<Result<_>>()?;
                for &c in &counts {
                    self.uleb(c);
                }
                for _ in 0..counts[0] + counts[1] {
                    self.copy_leb(&mut at)?;
                    self.copy_leb(&mut at)?;
                }
                for &count in &counts[2..] {
                    let (mut old, mut new) = (0u32, 0u32);
                    for _ in 0..count {
                        old += uleb(d, &mut at)?;
                        let mapped = self.method(old);
                        self.uleb(mapped - new);
                        new = mapped;
                        self.copy_leb(&mut at)?;
                        let code = uleb(d, &mut at)?;
                        let code = self.prev.of(code);
                        self.uleb(code);
                    }
                }
            }
            CODE => at = self.code(at)?,
            DEBUG_INFO => {
                self.copy_leb(&mut at)?;
                let params = uleb(d, &mut at)?;
                self.uleb(params);
                for _ in 0..params {
                    self.p1(&mut at, Self::string)?;
                }
                loop {
                    let op = d[at];
                    at += 1;
                    self.out.push(op);
                    match op {
                        0x00 => break,
                        0x01 | 0x02 | 0x05 | 0x06 => self.copy_leb(&mut at)?,
                        0x03 | 0x04 => {
                            self.copy_leb(&mut at)?;
                            self.p1(&mut at, Self::string)?;
                            self.p1(&mut at, Self::type_)?;
                            if op == 0x04 {
                                self.p1(&mut at, Self::string)?;
                            }
                        }
                        0x09 => self.p1(&mut at, Self::string)?,
                        _ => {}
                    }
                }
            }
            ANNOTATION => {
                self.out.push(d[at]);
                at += 1;
                self.annotation(&mut at)?;
            }
            ENCODED_ARRAY => self.array(&mut at)?,
            ANNOTATIONS_DIRECTORY => {
                let class = self.prev.of(u32_at(d, at)?);
                self.u32(class);
                let (fields, methods, params) =
                    (u32_at(d, at + 4)?, u32_at(d, at + 8)?, u32_at(d, at + 12)?);
                self.u32(fields);
                self.u32(methods);
                self.u32(params);
                at += 16;
                for k in 0..fields + methods + params {
                    let index = u32_at(d, at)?;
                    let index = if k < fields {
                        index
                    } else {
                        self.method(index)
                    };
                    self.u32(index);
                    let off = self.prev.of(u32_at(d, at + 4)?);
                    self.u32(off);
                    at += 8;
                }
            }
            _ => return Err(format!("dex: no writer for section {kind:#x}")),
        }
        Ok(at)
    }

    fn code(&mut self, at: usize) -> Result<usize> {
        let d = self.old.data;
        self.out.extend_from_slice(&d[at..at + 6]);
        let tries = u16_at(d, at + 6)? as usize;
        self.u16(tries as u16);
        let debug = self.prev.of(u32_at(d, at + 8)?);
        self.u32(debug);
        let n = u32_at(d, at + 12)? as usize;
        self.u32(n as u32);
        let insns_at = at + 16;
        let insns: Vec<u16> = (0..n)
            .map(|k| u16_at(d, insns_at + 2 * k))
            .collect::<Result<_>>()?;
        let mut units = insns.clone();
        let mut pc = 0;
        while pc < n {
            let op = insns[pc] & 0xff;
            let wide = |u: &[u16]| u32::from(u[pc + 1]) | u32::from(u[pc + 2]) << 16;
            match op {
                0x1a => {
                    let s = self.string(u32::from(insns[pc + 1]));
                    if s > 0xffff {
                        return Err(format!(
                            "dex: a const-string at {:#x} would need const-string/jumbo",
                            insns_at + 2 * pc
                        ));
                    }
                    units[pc + 1] = s as u16;
                }
                0x1b => {
                    let s = self.string(wide(&insns));
                    units[pc + 1] = s as u16;
                    units[pc + 2] = (s >> 16) as u16;
                }
                0x1c | 0x1f | 0x20 | 0x22 | 0x23 | 0x24 | 0x25 => {
                    units[pc + 1] = self.type_(u32::from(insns[pc + 1])) as u16;
                }
                0x6e..=0x72 | 0x74..=0x78 => {
                    units[pc + 1] = self.method(u32::from(insns[pc + 1])) as u16;
                }
                0xfa | 0xfb => {
                    units[pc + 1] = self.method(u32::from(insns[pc + 1])) as u16;
                    units[pc + 3] = self.plan.protos.map(u32::from(insns[pc + 3])) as u16;
                }
                0xff => units[pc + 1] = self.plan.protos.map(u32::from(insns[pc + 1])) as u16,
                0xfc..=0xfe => return Err("dex: call sites and method handles".into()),
                _ => {}
            }
            pc += instruction_units(&insns, pc)?;
        }
        for u in units {
            self.u16(u);
        }
        let mut at = insns_at + 2 * n;
        if tries == 0 {
            return Ok(at);
        }
        if n % 2 == 1 {
            self.u16(0);
            at += 2;
        }
        let tries_at = at;
        let list_at = tries_at + 8 * tries;
        // The handlers first, to know where each moved within the list.
        let mut list = Vec::new();
        let mut moved = HashMap::new();
        let mut h = list_at;
        let count = uleb(d, &mut h)?;
        put_uleb(&mut list, count);
        for _ in 0..count {
            moved.insert(h - list_at, list.len());
            let start = h;
            let size = sleb(d, &mut h)?;
            list.extend_from_slice(&d[start..h]);
            for _ in 0..size.unsigned_abs() {
                put_uleb(&mut list, self.type_(uleb(d, &mut h)?));
                let start = h;
                uleb(d, &mut h)?;
                list.extend_from_slice(&d[start..h]);
            }
            if size <= 0 {
                let start = h;
                uleb(d, &mut h)?;
                list.extend_from_slice(&d[start..h]);
            }
        }
        for t in 0..tries {
            let at = tries_at + 8 * t;
            self.out.extend_from_slice(&d[at..at + 6]);
            let off = *moved
                .get(&(u16_at(d, at + 6)? as usize))
                .ok_or("dex: a try names no handler")?;
            self.u16(u16::try_from(off).map_err(|_| "dex: handlers past 64 KiB")?);
        }
        self.out.extend(list);
        Ok(h)
    }

    fn annotation(&mut self, at: &mut usize) -> Result<()> {
        let d = self.old.data;
        let t = self.type_(uleb(d, at)?);
        self.uleb(t);
        let n = uleb(d, at)?;
        self.uleb(n);
        for _ in 0..n {
            let name = self.string(uleb(d, at)?);
            self.uleb(name);
            self.value(at)?;
        }
        Ok(())
    }

    fn array(&mut self, at: &mut usize) -> Result<()> {
        let n = uleb(self.old.data, at)?;
        self.uleb(n);
        for _ in 0..n {
            self.value(at)?;
        }
        Ok(())
    }

    pub(super) fn value(&mut self, at: &mut usize) -> Result<()> {
        let d = self.old.data;
        let head = *d.get(*at).ok_or("dex: truncated value")?;
        *at += 1;
        let (kind, len) = (head & 0x1f, usize::from(head >> 5) + 1);
        let map: Option<fn(&Self, u32) -> u32> = match kind {
            0x15 => Some(|w, i| w.plan.protos.map(i)),
            0x17 => Some(Self::string),
            0x18 => Some(Self::type_),
            0x1a => Some(Self::method),
            _ => None,
        };
        match kind {
            0x00 | 0x02..=0x04 | 0x06 | 0x10 | 0x11 | 0x19 | 0x1b => {
                self.out.push(head);
                self.out
                    .extend_from_slice(d.get(*at..*at + len).ok_or("dex: truncated value")?);
                *at += len;
            }
            0x15 | 0x17 | 0x18 | 0x1a => {
                let bytes = d.get(*at..*at + len).ok_or("dex: truncated value")?;
                *at += len;
                let index = bytes.iter().rev().fold(0u32, |v, b| v << 8 | u32::from(*b));
                let index = map.unwrap()(self, index);
                let width = (4 - index.leading_zeros() as usize / 8).max(1);
                self.out.push(kind | ((width - 1) as u8) << 5);
                self.out.extend_from_slice(&index.to_le_bytes()[..width]);
            }
            0x1c => {
                self.out.push(head);
                self.array(at)?;
            }
            0x1d => {
                self.out.push(head);
                self.annotation(at)?;
            }
            0x1e | 0x1f => self.out.push(head),
            _ => return Err(format!("dex: value type {kind:#x}")),
        }
        Ok(())
    }
}
