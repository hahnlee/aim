// Generated entry points share the pinned host table's indices. Pointer
// arguments become presence bits. Only their payloads cross the socket.
#![allow(unused_parens)]
use super::*;

#[derive(Default)]
struct Message {
    bytes: Vec<u8>,
    outputs: Vec<(usize, usize)>,
    transfer: Option<usize>,
    multi: Option<(usize, usize, u32, usize)>,
}

impl Message {
    fn string(&mut self, ptr: usize, length: i64) {
        let n = if length < 0 {
            unsafe { CStr::from_ptr(ptr as _).to_bytes().len() }
        } else {
            length as usize
        };
        assert!(n <= LIMIT);
        self.bytes.extend((n as u32).to_le_bytes());
        self.bytes
            .extend_from_slice(unsafe { std::slice::from_raw_parts(ptr as *const u8, n) });
    }

    fn buffer(&mut self, ptr: usize, kind: Payload, size: i64) -> usize {
        if ptr == 0 {
            return 0;
        }
        let n = size.max(0) as usize;
        assert!(n <= LIMIT);
        match kind {
            Payload::input => self
                .bytes
                .extend_from_slice(unsafe { std::slice::from_raw_parts(ptr as *const u8, n) }),
            Payload::output => self.outputs.push((ptr, n)),
            Payload::string => self.string(ptr, size),
            Payload::strings => {
                for &p in unsafe { std::slice::from_raw_parts(ptr as *const usize, n) } {
                    self.string(p, -1);
                }
            }
            Payload::attrs => {
                for i in 0.. {
                    assert!(i < 4096);
                    let item = unsafe { std::slice::from_raw_parts((ptr + i * n) as *const u8, n) };
                    self.bytes.extend_from_slice(item);
                    if i % 2 == 0 && item[..4] == 0x3038i32.to_le_bytes() {
                        break;
                    }
                }
            }
        }
        1
    }

    fn invoke(mut self, index: u32, args: &[u64], result: bool) -> u64 {
        with_link(|l| {
            // Queue a complete request before the batching threshold can flush it.
            let mut words = Vec::with_capacity(1 + 2 * args.len());
            words.push(index);
            for a in args {
                words.extend([*a as u32, (*a >> 32) as u32]);
            }
            l.submit(REGISTRY, &words, &self.bytes);
            if let Some((indices, counts, ty, draws)) = self.multi {
                // Only the renderer knows whether the current VAO has an
                // element buffer. Never treat an offset as a guest pointer.
                if l.word() != 0 {
                    let offsets = unsafe {
                        std::slice::from_raw_parts(buffer_addr(indices) as *const u8, draws * 8)
                    };
                    l.socket.write_all(offsets).unwrap();
                } else {
                    let mut writer = std::io::BufWriter::new(&mut l.socket);
                    for i in 0..draws {
                        let count = unsafe { *(counts as *const i32).add(i) };
                        let n = count.max(0) as usize * index_width(ty);
                        assert!(n <= LIMIT);
                        if n != 0 {
                            let ptr = unsafe { *(indices as *const *const u8).add(i) };
                            writer
                                .write_all(unsafe {
                                    std::slice::from_raw_parts(ptr.map_addr(buffer_addr), n)
                                })
                                .unwrap();
                        }
                    }
                    writer.flush().unwrap();
                }
            }
            if let Some(ptr) = self.transfer {
                let mut response = [0; 8];
                l.receive(&mut response);
                let length = i64::from_le_bytes(response);
                if length == i64::MIN {
                    l.socket.write_all(&ptr.to_le_bytes()).unwrap();
                } else {
                    let n = length.unsigned_abs() as usize;
                    assert!(n <= LIMIT);
                    if length < 0 {
                        self.outputs.push((ptr, n));
                    } else if n > 0 {
                        let data =
                            unsafe { std::slice::from_raw_parts(buffer_addr(ptr) as *const u8, n) };
                        l.socket.write_all(data).unwrap();
                    }
                }
            }
            if !result && self.outputs.is_empty() {
                return 0;
            }
            let mut reply = [0; 8];
            l.receive(&mut reply);
            for (dst, n) in self.outputs {
                l.copy_to(dst as *mut u8, n);
            }
            u64::from_le_bytes(reply)
        })
    }
}

macro_rules! payload {
    ($msg:ident, $p:ident, multi, $args:expr) => {{
        let (counts, ty, draws) = $args;
        let present = $p != 0 && counts != 0;
        if present {
            $msg.multi = Some(($p, counts as usize, ty as u32, draws.max(0) as usize));
        }
        present as usize
    }};
    ($msg:ident, $p:ident, transfer, $len:expr) => {{
        if $p != 0 {
            $msg.transfer = Some($p);
        }
        ($p != 0) as usize
    }};
    ($msg:ident, $p:ident, $kind:ident, $len:expr) => {
        $msg.buffer($p, Payload::$kind, $len)
    };
}
macro_rules! registry {
    ($($id:literal $name:ident($($a:ident:$ty:ident),*) -> $ret:ident
       [$($h:ident:$table:ident $(($target:ident))?),*] [$($p:ident:$kind:ident($len:expr)),*] $($prepare:ident($($arg:expr),*))?;)*) => {$(
        #[unsafe(no_mangle)]
        #[allow(unused_mut)]
        pub(super) extern "C" fn $name($($a:$ty),*) -> $ret {
            $(arrays::$prepare($($arg),*);)?
            let mut msg = Message::default();
            let ($($p,)*) = ($(payload!(msg, $p, $kind, $len),)*);
            <$ret>::from_bits64(msg.invoke($id, &[$($a.bits()),*], size_of::<$ret>() != 0))
        }
    )*}
}
include!("registry.rs");
