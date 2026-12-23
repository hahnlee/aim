//! The devices' sysfs nodes.

use super::*;

/// The input core and evdev devices under `/sys`, including the class
/// and character-device links. Our absolute links resolve as Linux's
/// relative ones do.
pub fn sys_node(rest: &str) -> Option<Node> {
    let devs = present();
    let dirs = |names: Vec<String>, ty| {
        Node::Dir(names.into_iter().map(|n| Entry::new(1, ty, n)).collect())
    };
    let input = |i: u32| format!("/sys/devices/virtual/input/input{i}");
    let minor = |i: u32| EVDEV_MINOR_BASE + i;
    Some(match rest {
        "dev" => dirs(vec!["char".into()], dir::DT_DIR),
        "dev/char" => dirs(
            devs.iter()
                .map(|&i| format!("{INPUT_MAJOR}:{}", minor(i)))
                .collect(),
            dir::DT_LNK,
        ),
        "class" => dirs(vec!["input".into()], dir::DT_DIR),
        "class/input" => dirs(
            devs.iter()
                .flat_map(|&i| [format!("event{i}"), format!("input{i}")])
                .collect(),
            dir::DT_LNK,
        ),
        "devices/virtual" => dirs(vec!["input".into()], dir::DT_DIR),
        "devices/virtual/input" => dirs(
            devs.iter().map(|&i| format!("input{i}")).collect(),
            dir::DT_DIR,
        ),
        _ => {
            if let Some(m) = rest.strip_prefix("dev/char/13:") {
                let i = m.parse::<u32>().ok()?.checked_sub(EVDEV_MINOR_BASE)?;
                return devs
                    .contains(&i)
                    .then(|| Node::Link(format!("{}/event{i}", input(i))));
            }
            if let Some(n) = rest.strip_prefix("class/input/") {
                let (i, dev) = match n.strip_prefix("event") {
                    Some(i) => (i, true),
                    None => (n.strip_prefix("input")?, false),
                };
                let i = i.parse::<u32>().ok().filter(|i| devs.contains(i))?;
                return Some(Node::Link(if dev {
                    format!("{}/event{i}", input(i))
                } else {
                    input(i)
                }));
            }
            let n = rest.strip_prefix("devices/virtual/input/input")?;
            let (i, tail) = n.split_once('/').unwrap_or((n, ""));
            let i = i.parse::<u32>().ok().filter(|i| devs.contains(i))?;
            match tail {
                "" => Node::Dir(vec![
                    Entry::new(1, dir::DT_DIR, format!("event{i}")),
                    Entry::new(1, dir::DT_REG, "uevent"),
                ]),
                "uevent" => Node::File(
                    uevent_device(&format!("/devices/virtual/input/input{i}"))?.attribute(),
                ),
                t if t == format!("event{i}") => {
                    dirs(vec!["dev".into(), "uevent".into()], dir::DT_REG)
                }
                t if t == format!("event{i}/dev") => {
                    Node::File(format!("{INPUT_MAJOR}:{}\n", minor(i)).into_bytes())
                }
                t if t == format!("event{i}/uevent") => {
                    let devpath = format!("/{}", rest.strip_suffix("/uevent")?);
                    Node::File(uevent_device(&devpath)?.attribute())
                }
                _ => return None,
            }
        }
    })
}

/// The input core or evdev device described by this sysfs path.
pub fn uevent_device(devpath: &str) -> Option<crate::sys::uevent::Device> {
    let n = devpath.strip_prefix("/devices/virtual/input/input")?;
    let (i, event) = n.split_once('/').unwrap_or((n, ""));
    let i = i.parse::<u32>().ok().filter(|i| present().contains(i))?;
    match event {
        "" => Some(input_device(&describe(vfs::input_dir()?, i)?)),
        event if event == format!("event{i}") => Some(event_device(i)),
        _ => None,
    }
}

pub(super) fn event_device(i: u32) -> crate::sys::uevent::Device {
    crate::sys::uevent::Device {
        devpath: format!("/devices/virtual/input/input{i}/event{i}"),
        subsystem: "input".into(),
        env: vec![
            format!("MAJOR={INPUT_MAJOR}"),
            format!("MINOR={}", EVDEV_MINOR_BASE + i),
            format!("DEVNAME=input/event{i}"),
        ],
    }
}

/// arm64 input bitmaps are most-significant unsigned long first, with
/// leading zero words omitted and one unpadded hex number per word.
pub(super) fn bitmap(bits: &[u8]) -> String {
    let words = bits
        .chunks_exact(8)
        .map(|b| u64::from_le_bytes(b.try_into().unwrap()));
    let words: Vec<_> = words
        .rev()
        .skip_while(|&w| w == 0)
        .map(|w| format!("{w:x}"))
        .collect();
    if words.is_empty() {
        "0".into()
    } else {
        words.join(" ")
    }
}

/// Linux v6.12 drivers/input/input.c's input_dev_uevent ABI. The server
/// supplies no physical path or unique id, so PHYS and UNIQ are absent.
pub(super) fn input_device(d: &Descriptor) -> crate::sys::uevent::Device {
    let [bus, vendor, product, version] = d.id;
    let mut env = vec![
        format!("PRODUCT={bus:x}/{vendor:x}/{product:x}/{version:x}"),
        format!("NAME=\"{}\"", String::from_utf8_lossy(d.name())),
        format!("PROP={}", bitmap(&d.props)),
        format!("EV={}", bitmap(&d.bits.ev)),
    ];
    for (ev, name) in [
        (EV_KEY, "KEY"),
        (EV_REL, "REL"),
        (EV_ABS, "ABS"),
        (EV_MSC, "MSC"),
        (EV_LED, "LED"),
        (EV_SND, "SND"),
        (EV_FF, "FF"),
        (EV_SW, "SW"),
    ] {
        if test_bit(&d.bits.ev, ev) {
            env.push(format!("{name}={}", bitmap(d.bits.of(ev).unwrap())));
        }
    }
    let mut alias = format!("input:b{bus:04X}v{vendor:04X}p{product:04X}e{version:04X}-");
    // KEY_MIN_INTERESTING excludes the ordinary keyboard keys from modalias.
    for (tag, bits, first, max) in [
        ('e', d.bits.ev.as_slice(), 0, EV_MAX),
        ('k', d.bits.key.as_slice(), 0x71, KEY_MAX),
        ('r', d.bits.rel.as_slice(), 0, REL_MAX),
        ('a', d.bits.abs.as_slice(), 0, ABS_MAX),
        ('m', d.bits.msc.as_slice(), 0, MSC_MAX),
        ('l', d.bits.led.as_slice(), 0, LED_MAX),
        ('s', d.bits.snd.as_slice(), 0, SND_MAX),
        ('f', d.bits.ff.as_slice(), 0, FF_MAX),
        ('w', d.bits.sw.as_slice(), 0, SW_MAX),
    ] {
        alias.push(tag);
        for bit in first..max {
            if test_bit(bits, bit) {
                use std::fmt::Write;
                write!(alias, "{bit:X},").unwrap();
            }
        }
    }
    env.push(format!("MODALIAS={alias}"));
    crate::sys::uevent::Device {
        devpath: format!("/devices/virtual/input/input{}", d.index),
        subsystem: "input".into(),
        env,
    }
}
