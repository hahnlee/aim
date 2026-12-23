//! Interface counters.

use super::*;

/// `/proc/net/dev`, as `dev_seq_show`/`dev_seq_printf_stats` in Linux's
/// net/core/net-procfs.c. These are the backing host devices' totals,
/// including host traffic; guest-only eBPF interface accounting is in `net::traffic`.
pub fn proc_dev() -> Result<Vec<u8>, Errno> {
    let links = links();
    let uplink = uplink::current().map_or(0, |u| u.index);
    let lo = uplink::host_index("lo0");
    let mut out = String::from(concat!(
        "Inter-|   Receive                                                |  Transmit\n",
        " face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed\n",
    ));
    for l in links {
        let index = if l.loopback() { lo } else { uplink };
        let counters = host_counters(index)?;
        out.push_str(&dev_line(&l.name, counters));
    }
    Ok(out.into_bytes())
}

/// NET_RT_IFLIST2 supplies Darwin's 64-bit interface counters. A device
/// without a backing interface has none; other sysctl errors reach the reader.
pub(super) fn host_counters(index: u32) -> Result<[u64; 16], Errno> {
    if index == 0 {
        return Ok([0; 16]);
    }
    let mut mib = [
        libc::CTL_NET,
        libc::PF_ROUTE,
        0,
        0,
        libc::NET_RT_IFLIST2,
        index as i32,
    ];
    let mut table = Vec::new();
    loop {
        let mut len = 0;
        // SAFETY: sizing call, with no output buffer.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                6,
                std::ptr::null_mut(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } < 0
        {
            let error = crate::errno::last();
            return if error == ENXIO || error == crate::errno::ENOENT {
                Ok([0; 16])
            } else {
                Err(error)
            };
        }
        table.resize(len, 0u8);
        // SAFETY: sysctl writes at most len bytes into our table.
        if unsafe {
            libc::sysctl(
                mib.as_mut_ptr(),
                6,
                table.as_mut_ptr().cast(),
                &mut len,
                std::ptr::null_mut(),
                0,
            )
        } == 0
        {
            table.truncate(len);
            return counters_from_iflist(&table, index);
        }
        let error = crate::errno::last();
        if error != crate::errno::ENOMEM {
            return if error == ENXIO || error == crate::errno::ENOENT {
                Ok([0; 16])
            } else {
                Err(error)
            };
        }
        // Addresses may have been added between sizing and reading.
    }
}

pub(super) fn counters_from_iflist(mut table: &[u8], index: u32) -> Result<[u64; 16], Errno> {
    while !table.is_empty() {
        let prefix = table.get(..4).ok_or(crate::errno::EIO)?;
        let len = u16::from_ne_bytes([prefix[0], prefix[1]]) as usize;
        if len < 4 || len > table.len() {
            return Err(crate::errno::EIO);
        }
        if prefix[2] as i32 == libc::RTM_VERSION && prefix[3] as i32 == libc::RTM_IFINFO2 {
            if len < std::mem::size_of::<libc::if_msghdr2>() {
                return Err(crate::errno::EIO);
            }
            // SAFETY: the whole header is inside this routing message.
            let h = unsafe { table.as_ptr().cast::<libc::if_msghdr2>().read_unaligned() };
            if h.ifm_index as u32 == index {
                return Ok(dev_counters(&h));
            }
        }
        table = &table[len..];
    }
    Ok([0; 16])
}

pub(super) fn dev_counters(data: &libc::if_msghdr2) -> [u64; 16] {
    let d = data.ifm_data;
    [
        d.ifi_ibytes,
        d.ifi_ipackets,
        d.ifi_ierrors,
        d.ifi_iqdrops,
        0,
        0,
        0,
        d.ifi_imcasts,
        d.ifi_obytes,
        d.ifi_opackets,
        d.ifi_oerrors,
        data.ifm_snd_drops as u32 as u64,
        0,
        d.ifi_collisions,
        0,
        0,
    ]
}

pub(super) fn dev_line(name: &str, c: [u64; 16]) -> String {
    format!(
        "{name:>6}: {:7} {:7} {:4} {:4} {:4} {:5} {:10} {:9} {:8} {:7} {:4} {:4} {:4} {:5} {:7} {:10}\n",
        c[0],
        c[1],
        c[2],
        c[3],
        c[4],
        c[5],
        c[6],
        c[7],
        c[8],
        c[9],
        c[10],
        c[11],
        c[12],
        c[13],
        c[14],
        c[15],
    )
}
