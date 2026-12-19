// Client pointers live in the originating process. At draw time send the
// enabled arrays' current contents, including any interleaved stride.
use super::*;
use std::collections::HashSet;

#[derive(Clone, Copy)]
struct Source {
    ptr: usize,
    size: u32,
    ty: u32,
    normalized: u8,
    stride: u32,
    buffer: u32,
}

#[derive(Default)]
pub(super) struct Arrays {
    vao: u32,
    enabled: HashSet<(u32, u32)>,
    sources: HashMap<(u32, u32), Source>,
    elements: HashMap<u32, u32>,
}
impl Arrays {
    pub fn bind_elements(&mut self, buffer: u32) {
        self.elements.insert(self.vao, buffer);
    }
    pub fn delete(&mut self, id: u32) {
        if self.elements.get(&self.vao) == Some(&id) {
            self.bind_elements(0);
        }
    }
    pub fn delete_vao(&mut self, id: u32) {
        if id == 0 {
            return;
        }
        self.elements.remove(&id);
        self.sources.retain(|&(v, _), _| v != id);
        self.enabled.retain(|&(v, _)| v != id);
        if self.vao == id {
            self.vao = 0;
        }
    }
    fn pointer(&self, index: u32) -> usize {
        self.sources.get(&(self.vao, index)).map_or(0, |s| s.ptr)
    }
}

fn bind(array: u32) {
    with_link(|l| {
        l.state().arrays.vao = array;
        l.submit(VAO, &[array], &[]);
    })
}
#[unsafe(no_mangle)]
extern "C" fn glBindVertexArray(array: u32) {
    bind(array)
}
#[unsafe(no_mangle)]
extern "C" fn glBindVertexArrayOES(array: u32) {
    bind(array)
}

fn enable(index: u32, value: bool) {
    with_link(|l| {
        {
            let a = &mut l.state().arrays;
            if value {
                a.enabled.insert((a.vao, index));
            } else {
                a.enabled.remove(&(a.vao, index));
            }
        }
        l.submit(ARRAY_STATE, &[index, value as u32], &[]);
    })
}
#[unsafe(no_mangle)]
extern "C" fn glEnableVertexAttribArray(i: u32) {
    enable(i, true)
}
#[unsafe(no_mangle)]
extern "C" fn glDisableVertexAttribArray(i: u32) {
    enable(i, false)
}
#[unsafe(no_mangle)]
extern "C" fn glEnableClientState(i: u32) {
    enable(i, true)
}
#[unsafe(no_mangle)]
extern "C" fn glDisableClientState(i: u32) {
    enable(i, false)
}

fn source(i: u32, size: u32, ty: u32, normalized: u8, stride: u32, ptr: usize) {
    with_link(|l| {
        let buffer = l.state().array;
        let src = Source {
            ptr,
            size,
            ty,
            normalized,
            stride,
            buffer,
        };
        {
            let arrays = &mut l.state().arrays;
            arrays.sources.insert((arrays.vao, i), src);
        }
        if buffer != 0 {
            l.submit(
                ARRAY_SOURCE,
                &[i, size, ty, normalized as u32, stride, buffer],
                &ptr.to_le_bytes(),
            );
        }
    })
}

#[unsafe(no_mangle)]
extern "C" fn glVertexAttribPointer(i: u32, n: u32, t: u32, norm: u8, s: u32, p: usize) {
    source(i, n, t, norm, s, p)
}
#[unsafe(no_mangle)]
extern "C" fn glVertexPointer(n: u32, t: u32, s: u32, p: usize) {
    source(0x8074, n, t, 0, s, p)
}
#[unsafe(no_mangle)]
extern "C" fn glNormalPointer(t: u32, s: u32, p: usize) {
    source(0x8075, 3, t, 0, s, p)
}
#[unsafe(no_mangle)]
extern "C" fn glColorPointer(n: u32, t: u32, s: u32, p: usize) {
    source(0x8076, n, t, 0, s, p)
}
#[unsafe(no_mangle)]
extern "C" fn glTexCoordPointer(n: u32, t: u32, s: u32, p: usize) {
    source(0x8078, n, t, 0, s, p)
}
#[unsafe(no_mangle)]
extern "C" fn glPointSizePointerOES(t: u32, s: u32, p: usize) {
    source(0x8b9c, 1, t, 0, s, p)
}
#[unsafe(no_mangle)]
extern "C" fn glWeightPointerOES(n: u32, t: u32, s: u32, p: usize) {
    source(0x86ad, n, t, 0, s, p)
}
#[unsafe(no_mangle)]
extern "C" fn glMatrixIndexPointerOES(n: u32, t: u32, s: u32, p: usize) {
    source(0x8844, n, t, 0, s, p)
}

#[unsafe(no_mangle)]
extern "C" fn glGetVertexAttribPointerv(index: u32, key: u32, p: *mut usize) {
    let value = with_link(|l| l.state().arrays.pointer(index));
    if key == 0x8645 {
        unsafe { p.write(value) }
    }
}
#[unsafe(no_mangle)]
extern "C" fn glGetVertexAttribPointervRobustANGLE(
    index: u32,
    key: u32,
    n: i32,
    len: *mut i32,
    p: *mut usize,
) {
    if n > 0 {
        glGetVertexAttribPointerv(index, key, p);
    }
    if !len.is_null() {
        unsafe { len.write((n > 0) as i32) }
    }
}
#[unsafe(no_mangle)]
extern "C" fn glGetPointerv(key: u32, p: *mut usize) {
    let index = match key {
        0x808e..=0x8090 | 0x8092 => key - 0x1a,
        0x8849 => 0x8844,
        0x86ac => 0x86ad,
        0x898c => 0x8b9c,
        _ => key,
    };
    let value = with_link(|l| l.state().arrays.pointer(index));
    unsafe { p.write(value) }
}
#[unsafe(no_mangle)]
extern "C" fn glGetPointervANGLE(key: u32, p: *mut usize) {
    glGetPointerv(key, p)
}
#[unsafe(no_mangle)]
extern "C" fn glGetPointervKHR(key: u32, p: *mut usize) {
    glGetPointerv(key, p)
}

pub(super) fn prepare(l: &mut Link, first: usize, count: usize) {
    if count == 0 {
        return;
    }
    let context = l.context.clone().unwrap();
    let state = context.lock().unwrap();
    let a = &state.arrays;
    for &(vao, i) in &a.enabled {
        if vao != a.vao {
            continue;
        }
        let Some(s) = a.sources.get(&(vao, i)) else {
            continue;
        };
        if s.buffer != 0 || s.ptr == 0 {
            continue;
        }
        let width = match s.ty {
            0x1400 | 0x1401 => s.size,
            0x1402 | 0x1403 | 0x140b | 0x8d61 => s.size * 2,
            0x8368 | 0x8d9f => 4,
            _ => s.size * 4,
        } as usize;
        let stride = if s.stride == 0 {
            width
        } else {
            s.stride as usize
        };
        let offset = first * stride;
        let n = (count - 1) * stride + width;
        assert!(offset + n <= LIMIT);
        let data = unsafe { std::slice::from_raw_parts((s.ptr as *const u8).add(offset), n) };
        l.submit(
            ARRAY_SOURCE,
            &[
                i,
                s.size,
                s.ty,
                s.normalized as u32,
                s.stride,
                0,
                offset as u32,
                n as u32,
            ],
            data,
        );
    }
}
#[unsafe(no_mangle)]
extern "C" fn glDrawArrays(mode: u32, first: i32, n: i32) {
    with_link(|l| {
        if first >= 0 && n > 0 {
            prepare(l, first as usize, n as usize);
        }
        l.submit(DRAW_BUFFER, &[mode, first as u32, n as u32], &[]);
    })
}

pub(super) fn sequential(first: i32, count: i32) {
    if first >= 0 && count > 0 {
        with_link(|l| prepare(l, first as usize, count as usize));
    }
}

pub(super) fn indexed(ptr: usize, count: i32, ty: u32, base: i32) {
    if count <= 0 {
        return;
    }
    let (client, bound) = with_link(|l| {
        let a = &l.state().arrays;
        let client = a
            .enabled
            .iter()
            .any(|k| k.0 == a.vao && a.sources.get(k).is_some_and(|s| s.buffer == 0));
        (client, a.elements.get(&a.vao).copied().unwrap_or(0) != 0)
    });
    if !client {
        return;
    }
    let width = index_width(ty);
    if width == 0 {
        return;
    }
    let size = count as usize * width;
    if size > LIMIT {
        return;
    }
    let data = if bound {
        proxy::glMapBufferRange(0x8893, ptr, size, 1) as *const u8
    } else {
        ptr as *const u8
    };
    if data.is_null() {
        return;
    }
    let indices = unsafe { std::slice::from_raw_parts(data, size) };
    let (mut min, mut max) = (i64::MAX, -1i64);
    for value in indices.chunks_exact(width) {
        let mut bytes = [0; 4];
        bytes[..width].copy_from_slice(value);
        let index = u32::from_le_bytes(bytes) as i64 + base as i64;
        min = min.min(index);
        max = max.max(index);
    }
    if bound {
        proxy::glUnmapBuffer(0x8893);
    }
    if min >= 0 && min <= max {
        with_link(|l| prepare(l, min as usize, (max - min + 1) as usize));
    }
}

pub(super) fn multi_indexed(indices: usize, counts: usize, ty: u32, draws: i32, bases: usize) {
    if indices == 0 || counts == 0 {
        return;
    }
    for i in 0..draws.max(0) as usize {
        unsafe {
            let count = *(counts as *const i32).add(i);
            if count > 0 {
                let base = if bases == 0 {
                    0
                } else {
                    *(bases as *const i32).add(i)
                };
                indexed(*(indices as *const usize).add(i), count, ty, base);
            }
        }
    }
}

pub(super) fn multi_sequential(first: usize, counts: usize, draws: i32) {
    if first == 0 || counts == 0 {
        return;
    }
    for i in 0..draws.max(0) as usize {
        unsafe {
            sequential(
                *(first as *const i32).add(i),
                *(counts as *const i32).add(i),
            )
        }
    }
}
