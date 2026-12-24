use super::*;

fn ask(modem: &mut Modem, line: &str) -> String {
    String::from_utf8(modem.receive(format!("{line}\r").as_bytes())).unwrap()
}

/// The HAL opens its port with these and aborts unless each ends in `OK`.
#[test]
fn accepts_the_hal_init_sequence() {
    let mut modem = Modem::default();
    for command in [
        "ATE0Q0V1",
        "AT+CMEE=1",
        "AT+CREG=2",
        "AT+CGREG=2",
        "AT+CEREG=2",
        "AT+CCWA=1",
        "AT+CMOD=0",
        "AT+CMUT=0",
        "AT+CSSN=0,1",
        "AT+COLP=0",
        r#"AT+CSCS="HEX""#,
        "AT+CUSD=1",
        "AT+CGEREP=1,0",
        "AT+CMGF=0",
    ] {
        assert_eq!(ask(&mut modem, command), "OK\r", "{command}");
    }
    assert_eq!(ask(&mut modem, "AT+CFUN?"), "+CFUN: 0\rOK\r");
}

#[test]
fn has_no_sim() {
    let mut modem = Modem::default();
    for command in [
        "AT+CPIN?",
        "AT+CICCID",
        "AT+CIMI",
        "AT+CRSM=176,12258,0,0,10",
        r#"AT+CSIM=10,"0070000001""#,
        r#"AT^MBAU="00""#,
        r#"AT+CLCK="SC",2,"",7"#,
        "AT+CCWA=1,2,1",
        "AT+CLIR: 0",
    ] {
        assert_eq!(ask(&mut modem, command), "+CME ERROR: 10\r", "{command}");
    }
}

#[test]
fn reaches_no_network() {
    let mut modem = Modem::default();
    assert_eq!(ask(&mut modem, "AT+CFUN=1"), "OK\r");
    assert_eq!(ask(&mut modem, "AT+CFUN?"), "+CFUN: 1\rOK\r");
    for command in [
        "AT+COPS=3,0;+COPS?;+COPS=3,1;+COPS?;+COPS=3,2;+COPS?",
        r#"AT+COPS=1,2,"00101""#,
        "ATD5551234;",
        "ATD112@,#;",
    ] {
        assert_eq!(ask(&mut modem, command), "+CME ERROR: 30\r", "{command}");
    }
    assert_eq!(ask(&mut modem, "AT+COPS?"), "+COPS: 0,0,0\rOK\r");
    assert_eq!(ask(&mut modem, "AT+CLCC"), "OK\r");
}

/// It prefers among what it has, whatever else the phone allows.
#[test]
fn prefers_technologies_it_has() {
    let mut modem = Modem::default();
    assert_eq!(ask(&mut modem, "AT+CTEC=?"), "+CTEC: 0,1,5\rOK\r");
    assert_eq!(ask(&mut modem, "AT+CTEC?"), "+CTEC: 32,23\rOK\r");
    // NR, LTE and GSM; then NR alone.
    let set = r#"AT+CTEC=64,"61""#;
    assert_eq!(ask(&mut modem, set), "+CTEC: 32,21\rOK\r");
    let set = r#"AT+CTEC=64,"40""#;
    assert_eq!(ask(&mut modem, set), "+CTEC: 32,21\rOK\r");
}

#[test]
fn keeps_settings() {
    let mut modem = Modem::default();
    assert_eq!(ask(&mut modem, "AT+CSCB?"), "+CSCB: 0,\"\",\"\"\rOK\r");
    assert_eq!(ask(&mut modem, r#"AT+CSCB=0,"50","0-255""#), "OK\r");
    assert_eq!(
        ask(&mut modem, "AT+CSCB?"),
        "+CSCB: 0,\"50\",\"0-255\"\rOK\r"
    );
}

/// A read of the port may end inside a command or hold several.
#[test]
fn splits_the_byte_stream_into_commands() {
    let mut modem = Modem::default();
    assert_eq!(modem.receive(b"AT+CF"), b"");
    assert_eq!(modem.receive(b"UN=1\rAT+CFUN?\rAT"), b"OK\r+CFUN: 1\rOK\r");
    assert_eq!(modem.receive(b"+NONE\r"), b"+CME ERROR: 4\r");
}
