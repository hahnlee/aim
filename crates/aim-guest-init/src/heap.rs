//! The app heap limits (`dalvik.vm.heap*`), which a device's vendor sets
//! for its memory: here the Mac's, so the vendor build.prop leaves them
//! out. The first two profiles are AOSP's for 4 and 6 GB phones
//! (frameworks/native/build/phone-xhdpi-{4096,6144}-dalvik-heap.mk), its
//! largest; the third goes on from them. Concurrent copying reserves twice
//! `heapsize` in one piece of ART's 4 GiB reference window, beside the boot
//! image: 1 GiB does not fit, however much memory the Mac has.

/// The properties of a profile, in the order of its values.
const NAMES: [&str; 6] = [
    "dalvik.vm.heapstartsize",
    "dalvik.vm.heapgrowthlimit",
    "dalvik.vm.heapsize",
    "dalvik.vm.heaptargetutilization",
    "dalvik.vm.heapminfree",
    "dalvik.vm.heapmaxfree",
];

/// The properties for a Mac with `memory` bytes.
pub fn of(memory: u64) -> impl Iterator<Item = (&'static str, &'static str)> {
    let values = match memory >> 30 {
        0..16 => ["8m", "192m", "512m", "0.6", "8m", "16m"],
        16..32 => ["16m", "256m", "512m", "0.5", "8m", "32m"],
        _ => ["16m", "384m", "768m", "0.5", "16m", "64m"],
    };
    NAMES.into_iter().zip(values)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_follow_the_macs_memory() {
        let max_free = |gib: u64| of(gib << 30).last().unwrap();
        assert_eq!(max_free(8), ("dalvik.vm.heapmaxfree", "16m"));
        assert_eq!(max_free(16), ("dalvik.vm.heapmaxfree", "32m"));
        assert_eq!(max_free(24), max_free(16));
        assert_eq!(max_free(32), ("dalvik.vm.heapmaxfree", "64m"));
        assert_eq!(max_free(128), max_free(32));
    }
}
