//! The AT commands (3GPP TS 27.007, 27.005, and the goldfish modem's own)
//! that the ranchu radio HAL sends, answered as a modem with no SIM inserted
//! and no network in reach.
//!
//! The HAL dictates the framing: a reply is `<line>\rOK\r`, `OK\r` or
//! `+CME ERROR: <n>\r`. It waits three seconds for a reply of the kind it
//! expects, and without one it closes the port under its own reader and
//! hangs. So a command the phone sends without a SIM has an answer, even
//! where the HAL takes no error for one.

/// TS 27.007 9.2: the `+CME ERROR` codes.
const NOT_SUPPORTED: u8 = 4;
const SIM_NOT_INSERTED: u8 = 10;
const NO_NETWORK_SERVICE: u8 = 30;

/// The radio technologies the modem lists, as bits of the HAL's
/// `ModemTechnology`: GSM, WCDMA and LTE.
const TECHNOLOGIES: u32 = 0b10_0011;

/// An information line, or none, before `OK`; or a `+CME ERROR` code.
type Reply = Result<Option<String>, u8>;

const OK: Reply = Ok(None);

pub struct Modem {
    /// The start of a command whose carriage return has not arrived.
    pending: Vec<u8>,
    /// `+CFUN`: the radio is on. It is off until the phone turns it on.
    on: bool,
    /// `+CTEC`: the preferred technologies, never empty.
    technologies: u32,
    /// `+CSCB`: the cell broadcasts to accept.
    broadcasts: String,
    /// `+CSCA`: the SMS centre and its type of address.
    sms_center: String,
    /// `+WRMP`: the CDMA roaming preference.
    roaming: String,
}

impl Default for Modem {
    fn default() -> Self {
        Self {
            pending: Vec::new(),
            on: false,
            technologies: TECHNOLOGIES,
            broadcasts: r#"0,"","""#.into(),
            // 129: an address of unknown type.
            sms_center: ",129".into(),
            roaming: "0".into(),
        }
    }
}

impl Modem {
    /// Take bytes from the port and return the replies to the commands they
    /// complete.
    pub fn receive(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.pending.extend_from_slice(bytes);
        let mut replies = String::new();
        while let Some(end) = self.pending.iter().position(|&b| b == b'\r') {
            let line: Vec<u8> = self.pending.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line[..end]);
            replies += &self.line(line.trim());
        }
        replies.into_bytes()
    }

    /// Run one command line. Extended commands follow each other after `;`,
    /// and the first error ends the line (ITU-T V.250 5.2.1, 5.7.2).
    fn line(&mut self, line: &str) -> String {
        let Some(body) = line.strip_prefix("AT") else {
            return String::new(); // V.250 5.2.1: no prefix, no command
        };
        let mut reply = String::new();
        let commands: Vec<&str> = if body.starts_with('+') {
            body.split(";+").collect()
        } else {
            vec![body]
        };
        for command in commands {
            match self.command(command.trim_start_matches('+')) {
                Ok(None) => {}
                Ok(Some(info)) => {
                    reply += &info;
                    reply.push('\r');
                }
                Err(code) => return format!("{reply}+CME ERROR: {code}\r"),
            }
        }
        reply + "OK\r"
    }

    fn command(&mut self, command: &str) -> Reply {
        let at = command.find(['=', '?', ':']).unwrap_or(command.len());
        let (name, rest) = command.split_at(at);
        let set = rest.strip_prefix('=').filter(|args| *args != "?");
        match (name, rest) {
            // How replies and indications look. The HAL asks for the only
            // way this modem has, and no indication ever comes.
            ("E0Q0V1", _) => OK,
            (
                "CMEE" | "CREG" | "CGREG" | "CEREG" | "CMOD" | "CMUT" | "CSSN" | "COLP" | "CSCS"
                | "CGEREP" | "CMGF",
                _,
            ) if set.is_some() => OK,
            ("CCWA", "=1") | ("CUSD", "=1" | "=2") => OK,

            ("CFUN", "?") => Ok(Some(format!("+CFUN: {}", u8::from(self.on)))),
            ("CFUN", "=0" | "=1") => {
                self.on = rest == "=1";
                OK
            }
            // An unprogrammed IMEI and software version: no identity to
            // report, but the HAL takes 17 digits and no error.
            ("CGSN", "=2") => Ok(Some("0".repeat(17))),

            ("CTEC", "=?") => Ok(Some(format!(
                "+CTEC: {}",
                (0..u32::BITS)
                    .filter(|bit| TECHNOLOGIES >> bit & 1 != 0)
                    .map(|bit| bit.to_string())
                    .collect::<Vec<_>>()
                    .join(",")
            ))),
            ("CTEC", "?") => Ok(Some(self.preferred())),
            ("CTEC", _) => {
                let wanted = set
                    .and_then(|args| args.split_once(','))
                    .and_then(|(_, mask)| u32::from_str_radix(mask.trim_matches('"'), 16).ok());
                match wanted.map(|mask| mask & TECHNOLOGIES) {
                    None => return Err(NOT_SUPPORTED),
                    // It keeps its choice over technologies it lacks.
                    Some(0) => {}
                    Some(mask) => self.technologies = mask,
                }
                Ok(Some(self.preferred()))
            }

            // Automatic selection with nothing selected, as the HAL reads it.
            ("COPS", "?") => Ok(Some("+COPS: 0,0,0".into())),
            ("COPS", "=0") => OK,
            // A selection, or the format of the current operator's name.
            ("COPS", _) => Err(NO_NETWORK_SERVICE),

            // No calls. Emergency calls need a cell too.
            ("CLCC", "") | ("WSOS", "=0") | ("H", _) => OK,
            _ if name.starts_with('D') => Err(NO_NETWORK_SERVICE),

            // A CDMA subscription would be the SIM's (0).
            ("CCSS", "?") => Ok(Some("+CCSS: 0".into())),
            ("CCSS", "=0") => OK,
            ("WRMP", _) => stored("WRMP", &mut self.roaming, rest),
            ("CSCB", _) => stored("CSCB", &mut self.broadcasts, rest),
            ("CSCA", _) => stored("CSCA", &mut self.sms_center, rest),

            // The SIM, its messages and applications, and the services of
            // the subscription it would hold.
            (
                "CPIN" | "CPINR" | "CICCID" | "CIMI" | "CPWD" | "CLCK" | "CRSM" | "CSIM" | "CGLA"
                | "CCHO" | "CCHC" | "CUSATD" | "CUSATE" | "CUSATT" | "^MBAU" | "CMGS" | "CMGW"
                | "CMGD" | "CGDCONT" | "CGCONTRDP" | "CLIP" | "CLIR" | "CCFCU" | "CCWA" | "CUSD",
                _,
            ) => Err(SIM_NOT_INSERTED),

            _ => Err(NOT_SUPPORTED),
        }
    }

    /// `+CTEC: <the newest preferred technology's bit>,<all of them>`.
    fn preferred(&self) -> String {
        format!(
            "+CTEC: {},{:X}",
            1u32 << self.technologies.ilog2(),
            self.technologies
        )
    }
}

/// A setting the modem keeps and does not act on.
fn stored(name: &str, value: &mut String, rest: &str) -> Reply {
    match rest.strip_prefix('=') {
        Some(new) => {
            *value = new.into();
            OK
        }
        None => Ok(Some(format!("+{name}: {value}"))),
    }
}

#[cfg(test)]
mod tests;
