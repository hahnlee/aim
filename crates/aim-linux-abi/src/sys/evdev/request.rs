//! The device's `ioctl`s.

use super::*;

/// `bits_to_user`: at most `size` bytes of the bitmap up to `max`; returns
/// the bytes copied.
fn put_bits(bits: &[u8], max: u16, size: usize, arg: u64) -> i64 {
    let n = bitmap_bytes(max).min(bits.len()).min(size);
    // SAFETY: guest buffer of `size` bytes.
    user_try!(unsafe {
        crate::sys::user_memory::copy_bytes(bits.as_ptr() as *const u8, arg as *mut u8, n)
    });
    n as i64
}

fn put<T: Copy>(arg: u64, v: T) -> i64 {
    if arg == 0 {
        return neg(EFAULT);
    }
    // SAFETY: guest buffer the ioctl names.
    user_try!(unsafe { crate::sys::user_memory::write_value(arg, &v) });
    0
}

// ioctl encoding (asm-generic).
pub(super) const IOC_WRITE: u64 = 1;

pub(super) const IOC_READ: u64 = 2;

pub(super) const EVIOCGVERSION: u64 = 0x8004_4501;

pub(super) const EVIOCGID: u64 = 0x8008_4502;

pub(super) const EVIOCGREP: u64 = 0x8008_4503;

pub(super) const EVIOCSREP: u64 = 0x4008_4503;

pub(super) const EVIOCGKEYCODE: u64 = 0x8008_4504;

pub(super) const EVIOCGKEYCODE_V2: u64 = 0x8028_4504;

pub(super) const EVIOCSKEYCODE: u64 = 0x4008_4504;

pub(super) const EVIOCSKEYCODE_V2: u64 = 0x4028_4504;

pub(super) const EVIOCGEFFECTS: u64 = 0x8004_4584;

pub(super) const EVIOCRMFF: u64 = 0x4004_4581;

pub(super) const EVIOCGRAB: u64 = 0x4004_4590;

pub(super) const EVIOCREVOKE: u64 = 0x4004_4591;

pub(super) const EVIOCGMASK: u64 = 0x8010_4592;

pub(super) const EVIOCSMASK: u64 = 0x4010_4593;

pub(super) const EVIOCSCLOCKID: u64 = 0x4004_45a0;

/// `struct input_keymap_entry`'s `INPUT_KEYMAP_BY_INDEX`.
const KEYMAP_BY_INDEX: u8 = 1;

/// `sizeof(struct input_keymap_entry)`.
pub(super) const KEYMAP_ENTRY: usize = 40;

/// A `struct input_keymap_entry` at `arg` as a request
/// (`input_scancode_to_scalar`: a scan code is 1, 2 or 4 bytes).
fn key_entry(arg: u64) -> Result<KeyEntry, i64> {
    // SAFETY: guest struct of KEYMAP_ENTRY bytes.
    let ke = user_read!(arg, [u8; KEYMAP_ENTRY]);
    let (flags, len) = (ke[0], ke[1] as usize);
    if len > 32 {
        return Err(neg(EINVAL));
    }
    let mut e = KeyEntry {
        keycode: u32::from_ne_bytes(ke[4..8].try_into().unwrap()),
        ..Default::default()
    };
    if flags & KEYMAP_BY_INDEX != 0 {
        e.by_index = 1;
        e.index = u16::from_ne_bytes([ke[2], ke[3]]) as u32;
        return Ok(e);
    }
    let sc = &ke[8..8 + len];
    e.scancode = match len {
        1 => sc[0] as u32,
        2 => u16::from_ne_bytes([sc[0], sc[1]]) as u32,
        4 => u32::from_ne_bytes(sc.try_into().unwrap()),
        _ => return Err(neg(EINVAL)),
    };
    Ok(e)
}

/// `struct input_mask` at `arg`: type, size and pointer of the codes.
fn input_mask(arg: u64) -> Result<(u32, usize, u64), i32> {
    // SAFETY: guest struct of 16 bytes.
    let m = user_read!(arg, [u32; 4]);
    Ok((m[0], m[1] as usize, m[2] as u64 | (m[3] as u64) << 32))
}

/// An evdev ioctl (`'E'`); None when `fd` is not an evdev fd or the
/// request is not one (the generic ones, `FIONBIO` and the like, apply).
pub fn ioctl(fd: i32, cmd: u64, arg: u64) -> Option<i64> {
    if (cmd >> 8) & 0xff != u64::from(b'E') {
        return None;
    }
    let e = evdev_of(fd)?;
    let mut c = e.client.lock().unwrap();
    if c.revoked {
        return Some(neg(ENODEV));
    }
    let d = &e.desc;
    let (dir, size, nr) = (
        cmd >> 30,
        ((cmd >> 16) & 0x3fff) as usize,
        (cmd & 0xff) as u16,
    );
    // Every request but these takes a pointer; a zero-length copy needs
    // none (getevent sizes a bitmap with EVIOCGBIT(ev, 0) on NULL).
    if arg == 0 && size != 0 && ![EVIOCGRAB, EVIOCREVOKE, EVIOCRMFF].contains(&cmd) {
        return Some(neg(EFAULT));
    }
    let r = match cmd {
        EVIOCGVERSION => put(arg, EV_VERSION),
        EVIOCGID => put(arg, d.id),
        // No device repeats keys (no EV_REP): Android does.
        EVIOCGREP | EVIOCSREP => neg(ENOSYS),
        EVIOCGKEYCODE | EVIOCSKEYCODE => {
            // SAFETY: guest unsigned int[2].
            let v = user_read!(arg, [u32; 2]);
            let set = cmd == EVIOCSKEYCODE;
            let req = KeyEntry {
                scancode: v[0],
                keycode: v[1],
                ..Default::default()
            };
            match e.request::<KeyEntry>(OP_KEYCODE, set as u64, wire::bytes(&req)) {
                Ok(got) if !set => put(arg + 4, got.keycode),
                Ok(_) => 0,
                Err(r) => r,
            }
        }
        EVIOCGKEYCODE_V2 | EVIOCSKEYCODE_V2 => {
            let set = cmd == EVIOCSKEYCODE_V2;
            match key_entry(arg)
                .and_then(|req| e.request::<KeyEntry>(OP_KEYCODE, set as u64, wire::bytes(&req)))
            {
                Ok(got) if !set => {
                    // SAFETY: the guest struct read above.
                    {
                        user_write!(arg + 1, u8, 4);
                        user_write!(arg + 2, u16, got.index as u16);
                        user_write!(arg + 4, u32, got.keycode);
                        user_write!(arg + 8, u32, got.scancode);
                    }
                    0
                }
                Ok(_) => 0,
                Err(r) => r,
            }
        }
        EVIOCGEFFECTS => put(arg, 0i32),
        EVIOCRMFF => neg(ENOSYS),
        EVIOCGRAB => {
            drop(c);
            return Some(e.command(OP_GRAB, (arg != 0) as u64, &[]));
        }
        EVIOCREVOKE if arg != 0 => neg(EINVAL),
        EVIOCREVOKE => {
            // The server sees the connection end, which also ends a grab;
            // poll then reports the fd hung up, as Linux does.
            c.revoked = true;
            // SAFETY: shutting down our own socket.
            unsafe { libc::shutdown(fd, libc::SHUT_RDWR) };
            0
        }
        EVIOCGMASK => {
            let (kind, codes_size, codes) = user_try!(input_mask(arg));
            let n = mask_codes(kind);
            let xfer = n.div_ceil(64) * 8;
            let xfer = xfer.min(codes_size);
            if codes == 0 && codes_size != 0 {
                return Some(neg(EFAULT));
            }
            let mask = if n == 0 {
                Ok(Mask::default())
            } else {
                e.request::<Mask>(OP_MASK, kind as u64, &[])
            };
            match mask {
                Ok(m) => {
                    // SAFETY: guest buffer of `codes_size` bytes.
                    {
                        user_try!(unsafe {
                            crate::sys::user_memory::copy_bytes(
                                m.0.as_ptr() as *const u8,
                                codes as *mut u8,
                                xfer,
                            )
                        });
                        user_try!(crate::sys::user_memory::write_exact(
                            codes + xfer as u64,
                            &vec![0; codes_size - xfer]
                        ));
                    }
                    0
                }
                Err(r) => r,
            }
        }
        EVIOCSMASK => {
            let (kind, codes_size, codes) = user_try!(input_mask(arg));
            let n = mask_codes(kind);
            if n == 0 {
                return Some(0);
            }
            if codes == 0 && codes_size != 0 {
                return Some(neg(EFAULT));
            }
            let mut m = Mask::default();
            let len = (n.div_ceil(64) * 8).min(codes_size);
            // SAFETY: guest buffer of `codes_size` bytes.
            user_try!(unsafe {
                crate::sys::user_memory::copy_bytes(
                    codes as *const u8,
                    m.0.as_mut_ptr() as *mut u8,
                    len,
                )
            });
            match e.request::<Mask>(OP_MASK, MASK_SET | kind as u64, wire::bytes(&m)) {
                Ok(_) => {
                    if let Some(masks) = &mut c.masks {
                        masks[kind as usize] = Some(m);
                    }
                    0
                }
                Err(r) => r,
            }
        }
        EVIOCSCLOCKID => {
            // SAFETY: guest int.
            let id = user_read!(arg, i32);
            if ![CLOCK_REALTIME, CLOCK_MONOTONIC, CLOCK_BOOTTIME].contains(&id) {
                return Some(neg(EINVAL));
            }
            e.set_clock(fd, &mut c, id)
        }
        _ if dir == IOC_WRITE && nr == 0x80 => neg(ENOSYS), // EVIOCSFF
        _ if dir == IOC_WRITE && (0xc0..=0xff).contains(&nr) => {
            // EVIOCSABS: the axis for every open file; a short struct has
            // no resolution.
            if !test_bit(&d.bits.ev, EV_ABS) {
                return Some(neg(EINVAL));
            }
            let mut info = AbsInfo::default();
            let n = size.min(size_of::<AbsInfo>());
            // SAFETY: guest buffer of `size` bytes.
            {
                user_try!(unsafe {
                    crate::sys::user_memory::copy_bytes(
                        arg as *const u8,
                        (&mut info as *mut AbsInfo).cast::<u8>() as *mut u8,
                        n,
                    )
                })
            };
            e.command(OP_SET_ABS, (nr & ABS_MAX) as u64, wire::bytes(&info))
        }
        _ if dir != IOC_READ => neg(EINVAL),
        _ => match nr {
            0x06 => {
                // EVIOCGNAME: the string and its NUL, cut to `size`.
                let name = d.name();
                let n = (name.len() + 1).min(size);
                let mut v = name.to_vec();
                v.push(0);
                // SAFETY: guest buffer of `size` bytes.
                user_try!(unsafe {
                    crate::sys::user_memory::copy_bytes(v.as_ptr() as *const u8, arg as *mut u8, n)
                });
                n as i64
            }
            // EVIOCGPHYS, EVIOCGUNIQ: virtual devices have neither.
            0x07 | 0x08 => neg(ENOENT),
            0x09 => put_bits(&d.props, INPUT_PROP_MAX, size, arg),
            0x0a => match e.state(&mut c, EV_ABS) {
                Ok(st) => mt_slots(d, &st, size, arg),
                Err(r) => r,
            },
            0x18..=0x1b => {
                let ev = [EV_KEY, EV_LED, EV_SND, EV_SW][(nr - 0x18) as usize];
                match e.state(&mut c, ev) {
                    Ok(st) => put_bits(
                        st.bits(ev).unwrap_or(&[]),
                        max_code(ev).unwrap_or(0),
                        size,
                        arg,
                    ),
                    Err(r) => r,
                }
            }
            // The keys change with the keymap: the device's now.
            0x21 => match e.live() {
                Ok(live) => put_bits(&live.bits.key, KEY_MAX, size, arg),
                Err(r) => r,
            },
            0x20..=0x3f => {
                let ev = nr & EV_MAX;
                match (d.bits.of(ev), max_code(ev)) {
                    (Some(bits), Some(max)) => put_bits(bits, max, size, arg),
                    _ => neg(EINVAL),
                }
            }
            0x40..=0x7f if !test_bit(&d.bits.ev, EV_ABS) => neg(EINVAL),
            0x40..=0x7f => {
                // The axis as it is now (`EVIOCSABS` changes it), its value
                // the device's (Linux does not flush for it).
                let axis = (nr & ABS_MAX) as usize;
                match e.live() {
                    Ok(live) => {
                        let info = AbsInfo {
                            value: live.state.abs[axis],
                            ..live.absinfo[axis]
                        };
                        let n = size.min(size_of_val(&info));
                        // SAFETY: guest buffer of `size` bytes.
                        {
                            user_try!(unsafe {
                                crate::sys::user_memory::copy_bytes(
                                    (&info as *const AbsInfo).cast::<u8>() as *const u8,
                                    arg as *mut u8,
                                    n,
                                )
                            })
                        };
                        0
                    }
                    Err(r) => r,
                }
            }
            _ => neg(EINVAL),
        },
    };
    Some(r)
}

/// `EVIOCGMTSLOTS`: `{ u32 code; i32 values[] }`, one value per slot.
fn mt_slots(d: &Descriptor, state: &State, size: usize, arg: u64) -> i64 {
    // SAFETY: guest u32.
    let code = user_read!(arg, u32);
    if d.mt_slots == 0 || code > u16::MAX as u32 || !is_mt_axis(code as u16) {
        return neg(EINVAL);
    }
    let room = size.saturating_sub(4) / 4;
    for slot in 0..(d.mt_slots as usize).min(room) {
        let v = state.mt_value(slot, code as u16);
        // SAFETY: guest buffer of `size` bytes, room for `room` values.
        user_write!(arg + 4 + slot as u64 * 4, i32, v);
    }
    0
}

/// The node's stat: the character device `13:(64+N)`, root:input 0660.
pub(super) fn as_device(st: &mut libc::stat, index: u32) {
    st.st_mode = libc::S_IFCHR | 0o660;
    // Darwin's dev_t encoding (major in the top byte); stat converts it.
    st.st_rdev = ((INPUT_MAJOR << 24) | (EVDEV_MINOR_BASE + index)) as i32;
    st.st_uid = 0;
    st.st_gid = AID_INPUT;
    st.st_size = 0;
}
