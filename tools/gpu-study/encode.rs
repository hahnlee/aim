// Generated entry points share the pinned host table's indices. Pointer
// arguments become presence bits. Only their payloads cross the socket.
#![allow(unused_parens)]
use super::*;

#[derive(Default)]
struct Message {
    bytes: Vec<u8>,
    outputs: Vec<(usize, usize)>,
    transfer: Option<usize>,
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
            Payload::offsets | Payload::input => self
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
                        let data = unsafe { std::slice::from_raw_parts(ptr as *const u8, n) };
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
                let mut data = vec![0; n];
                l.receive(&mut data);
                unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), dst as *mut u8, n) };
            }
            u64::from_le_bytes(reply)
        })
    }
}

macro_rules! payload {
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
            $(let $p = payload!(msg, $p, $kind, $len);)*
            <$ret>::from_bits64(msg.invoke($id, &[$($a.bits()),*], size_of::<$ret>() != 0))
        }
    )*}
}
include!("registry.rs");
