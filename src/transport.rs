use std::env;
use std::ffi::CStr;
use std::ffi::CString;
use std::fs::File;
use std::fs::TryLockError;

use hidapi::HidApi;
use hidapi::HidDevice;
use hidapi::HidError;
use thiserror::Error;

use crate::text::Encoding;
use crate::text::Unencodable;

/// USB vendor and product IDs the vendor app accepts.
const USB_IDS: [(u16, u16); 2] = [(0x28E9, 0x0277), (0x464D, 0x0402)];
const OUTPUT_REPORT_ID: u8 = 0x01;
const INPUT_REPORT_ID: u8 = 0x02;
/// Output report: ID byte plus 61 data bytes.
const OUTPUT_REPORT_LEN: usize = 62;
const MAX_COMMAND_BYTES: usize = OUTPUT_REPORT_LEN - 1;
/// Room for one input report including its ID byte.
const INPUT_BUFFER_LEN: usize = 64;
/// How long to wait for the first report of a reply.
const REPLY_TIMEOUT_MS: i32 = 1500;
/// Silence after a report that ends a multi-report reply.
const REPLY_GAP_MS: i32 = 200;
const SET_OK: &str = "OK";
const QUERY_TERMINATOR: char = ';';
const DEVICE_ENV: &str = "FRIGGA_DEVICE";
const SERIAL_QUERY: &str = "AT+GETSN:";
/// Every command starts with this; seeing it inside a reply value means
/// another program's reply got mixed in.
const COMMAND_PREFIX: &str = "AT+";
/// Tries per command when replies get mixed; the vendor app also tries 3 times.
const ATTEMPTS: usize = 3;

/// Why talking to the logger failed.
#[derive(Debug, Error)]
pub(crate) enum TransportError {
    #[error("no Frigga logger found (is it plugged in?)")]
    NotFound,
    #[error("no attached logger has path or serial {0:?}")]
    NoMatch(String),
    #[error("cannot open the logger: {0} (on Linux, install udev/70-frigga.rules)")]
    Open(HidError),
    #[error("logger {0} is in use by another frigga")]
    InUse(String),
    #[error(transparent)]
    Unencodable(#[from] Unencodable),
    #[error("command too long for one report: {0:?}")]
    TooLong(String),
    #[error("lost contact with the logger: {0}")]
    Io(#[from] HidError),
    #[error("{command} -> {reply}")]
    Rejected { command: String, reply: String },
    #[error("unexpected reply to {command}: {reply:?}")]
    UnexpectedReply { command: String, reply: String },
    #[error("replies to {command} keep mixing with another program's (last: {reply:?}); close it")]
    Crosstalk { command: String, reply: String },
}

/// What a set command answers when it succeeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetReply {
    Ok,
    /// Firmware applies the set but may not reply at all; callers must
    /// read back to confirm.
    OkOrSilent,
}

/// The HID calls a `Logger` makes; tests substitute a fake logger.
trait Hid {
    /// Sends one output report, ID byte first.
    fn write(&self, report: &[u8]) -> Result<usize, HidError>;
    /// Reads one input report into `buffer`; 0 if none arrives within
    /// `timeout_ms`.
    fn read_timeout(&self, buffer: &mut [u8], timeout_ms: i32) -> Result<usize, HidError>;
}

impl Hid for HidDevice {
    fn write(&self, report: &[u8]) -> Result<usize, HidError> {
        HidDevice::write(self, report)
    }

    fn read_timeout(&self, buffer: &mut [u8], timeout_ms: i32) -> Result<usize, HidError> {
        HidDevice::read_timeout(self, buffer, timeout_ms)
    }
}

/// An open connection to one logger's HID interface.
pub(crate) struct Logger {
    device: Box<dyn Hid>,
    /// Exclusive lock on the device node, held while open, where the
    /// platform has one (Linux).
    _lock: Option<File>,
}

impl Logger {
    /// Opens the logger named by `device` (else $FRIGGA_DEVICE): a platform
    /// HID path or a logger serial number.  With neither, opens the first
    /// attached logger.
    pub(crate) fn open(device: Option<&str>) -> Result<Self, TransportError> {
        let api = HidApi::new().map_err(TransportError::Open)?;
        let paths: Vec<CString> = api
            .device_list()
            .filter(|info| USB_IDS.contains(&(info.vendor_id(), info.product_id())))
            .map(|info| info.path().to_owned())
            .collect();
        let Some(wanted) = device
            .map(str::to_owned)
            .or_else(|| env::var(DEVICE_ENV).ok())
        else {
            let path = paths.first().ok_or(TransportError::NotFound)?;
            return Self::open_path(&api, path);
        };
        if let Some(path) = paths
            .iter()
            .find(|path| path.to_bytes() == wanted.as_bytes())
        {
            return Self::open_path(&api, path);
        }
        let mut busy = None;
        for path in &paths {
            let logger = match Self::open_path(&api, path) {
                Err(error @ TransportError::InUse(_)) => {
                    busy = Some(error);
                    continue;
                }
                other => other?,
            };
            if logger.query(SERIAL_QUERY, Encoding::Ascii)?.as_deref() == Some(wanted.as_str()) {
                return Ok(logger);
            }
        }
        Err(busy.unwrap_or(TransportError::NoMatch(wanted)))
    }

    fn open_path(api: &HidApi, path: &CString) -> Result<Self, TransportError> {
        let lock = lock(path)?;
        let device = api.open_path(path).map_err(TransportError::Open)?;
        Ok(Self {
            device: Box::new(device),
            _lock: lock,
        })
    }

    /// Reads reports until `first_ms` passes with none, or `gap_ms` passes
    /// after the last one; returns their payloads joined.
    fn read_reply(&self, first_ms: i32, gap_ms: i32) -> Result<Vec<u8>, HidError> {
        let mut reply = Vec::new();
        let mut buffer = [0; INPUT_BUFFER_LEN];
        let mut timeout = first_ms;
        loop {
            let len = self.device.read_timeout(&mut buffer, timeout)?;
            if len == 0 {
                return Ok(reply);
            }
            let report = &buffer[..len];
            reply.extend_from_slice(report.strip_prefix(&[INPUT_REPORT_ID]).unwrap_or(report));
            timeout = gap_ms;
        }
    }

    /// Sends one command; returns the reply text, empty if the logger stays
    /// silent (its answer to unsupported commands).
    pub(crate) fn command(
        &self,
        command: &str,
        encoding: Encoding,
    ) -> Result<String, TransportError> {
        let data = encoding.encode(command)?;
        if data.len() > MAX_COMMAND_BYTES {
            return Err(TransportError::TooLong(command.to_owned()));
        }
        let mut report = [0; OUTPUT_REPORT_LEN];
        report[0] = OUTPUT_REPORT_ID;
        report[1..=data.len()].copy_from_slice(&data);
        self.read_reply(0, 0)?;
        self.device.write(&report)?;
        let raw: Vec<u8> = self
            .read_reply(REPLY_TIMEOUT_MS, REPLY_GAP_MS)?
            .into_iter()
            .filter(|b| *b != 0 && *b != INPUT_REPORT_ID)
            .collect();
        Ok(encoding.decode(&raw).trim().to_owned())
    }

    /// Like `command`, but resends while `mixed` says the reply is, or has
    /// mixed in, another command's.
    fn exchange(
        &self,
        command: &str,
        encoding: Encoding,
        mixed: fn(&str, &str) -> bool,
    ) -> Result<String, TransportError> {
        let mut reply = String::new();
        for _ in 0..ATTEMPTS {
            reply = self.command(command, encoding)?;
            if !mixed(command, &reply) {
                return Ok(reply);
            }
        }
        Err(TransportError::Crosstalk {
            command: command.to_owned(),
            reply,
        })
    }

    /// Sends a query; returns its value with the echoed command and
    /// trailing ';' removed, or None if the logger does not answer.
    pub(crate) fn query(
        &self,
        command: &str,
        encoding: Encoding,
    ) -> Result<Option<String>, TransportError> {
        let reply = self.exchange(command, encoding, query_mixed)?;
        Ok((!reply.is_empty()).then(|| query_value(command, &reply)))
    }

    /// Sends a set command; fails unless the reply is what `expected` allows.
    pub(crate) fn send(
        &self,
        command: &str,
        encoding: Encoding,
        expected: SetReply,
    ) -> Result<(), TransportError> {
        let reply = self.exchange(command, encoding, |_, reply| reply.contains(COMMAND_PREFIX))?;
        if reply == SET_OK || (expected == SetReply::OkOrSilent && reply.is_empty()) {
            return Ok(());
        }
        Err(TransportError::Rejected {
            command: command.to_owned(),
            reply: if reply.is_empty() {
                "no reply".to_owned()
            } else {
                reply
            },
        })
    }
}

/// True if a query reply is, or has mixed in, another command's reply: it
/// echoes a different command, or its value holds a command.
fn query_mixed(command: &str, reply: &str) -> bool {
    (reply.starts_with(COMMAND_PREFIX) && !reply.starts_with(command))
        || query_value(command, reply).contains(COMMAND_PREFIX)
}

/// The value in a query reply: without the echoed command (or, when the
/// echo is partial, everything through the first ':') and one trailing ';'.
fn query_value(command: &str, reply: &str) -> String {
    let value = match reply.strip_prefix(command) {
        Some(rest) => rest,
        None => reply.split_once(':').map_or(reply, |(_, rest)| rest),
    };
    value
        .strip_suffix(QUERY_TERMINATOR)
        .unwrap_or(value)
        .to_owned()
}

/// Takes an exclusive lock on the device node so two copies of this
/// program cannot mix their replies.  None where the path is not a file
/// that can be locked (macOS, Windows).
fn lock(path: &CStr) -> Result<Option<File>, TransportError> {
    let Ok(path) = path.to_str() else {
        return Ok(None);
    };
    let Ok(file) = File::open(path) else {
        return Ok(None);
    };
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Err(TransportError::InUse(path.to_owned())),
        Err(TryLockError::Error(_)) => Ok(None),
    }
}

#[cfg(test)]
pub(crate) mod fake;

#[cfg(test)]
mod tests {
    use super::INPUT_REPORT_ID;
    use super::OUTPUT_REPORT_ID;
    use super::OUTPUT_REPORT_LEN;
    use super::SetReply;
    use super::TransportError;
    use super::fake::Fake;
    use super::fake::INPUT_DATA_LEN;
    use super::query_mixed;
    use super::query_value;
    use crate::text::Encoding;

    /// Another program's reply, as seen mixed into ours.
    const FOREIGN: &str = "AT+GETHIGHT2:0";

    #[test]
    fn query_values() {
        assert_eq!(query_value("AT+GETSN:", "AT+GETSN:M5010282;"), "M5010282");
        assert_eq!(query_value("AT+GETMULTID:UNIT:", "UNIT:1"), "1");
        assert_eq!(query_value("AT+GETDEVTYPE:", "M2D#V1#1"), "M2D#V1#1");
        assert!(query_mixed(
            "AT+GETSN:",
            "AT+GETSN:M5010282;AT+GETHIGHT2:0;"
        ));
        assert!(query_mixed("AT+GETHIGHHUMI:", "AT+GETHIGHT2:0;"));
        assert!(!query_mixed("AT+GETMULTID:UNIT:", "UNIT:1"));
        assert!(!query_mixed("AT+GETSN:", "AT+GETSN:M5010282;"));
    }

    #[test]
    fn framing() {
        let (fake, logger) = Fake::connect();
        logger.command("AT+GETSN:", Encoding::Ascii).unwrap();
        logger
            .command("AT+SETMULTID:SID:\u{51b7}", Encoding::Gb2312)
            .unwrap();
        let reports = fake.reports();
        let mut expected = vec![0; OUTPUT_REPORT_LEN];
        expected[0] = OUTPUT_REPORT_ID;
        expected[1..10].copy_from_slice(b"AT+GETSN:");
        assert_eq!(reports[0], expected);
        let sid = b"AT+SETMULTID:SID:";
        assert_eq!(&reports[1][1..=sid.len()], sid);
        assert_eq!(&reports[1][sid.len() + 1..sid.len() + 3], [0xC0, 0xE4]);
        assert!(reports[1][sid.len() + 3..].iter().all(|b| *b == 0));
        let longest = "X".repeat(OUTPUT_REPORT_LEN - 1);
        logger.command(&longest, Encoding::Ascii).unwrap();
        assert!(matches!(
            logger.command(&format!("{longest}X"), Encoding::Ascii),
            Err(TransportError::TooLong(_))
        ));
        assert!(matches!(
            logger.command("AT+GETSN:\u{51b7}", Encoding::Ascii),
            Err(TransportError::Unencodable(_))
        ));
        assert_eq!(fake.reports().len(), 3);
    }

    #[test]
    fn joins_reply_reports() {
        let (fake, logger) = Fake::connect();
        let note = "n".repeat(30) + "\u{51b7}\u{94fe}" + "12345";
        fake.set_value("AT+GETMULTID:SD1:", &note);
        let reply = logger
            .command("AT+GETMULTID:SD1:", Encoding::Gb2312)
            .unwrap();
        assert!(reply.len() > 2 * INPUT_DATA_LEN);
        assert_eq!(reply, format!("AT+GETMULTID:SD1:{note};"));
        assert_eq!(
            logger
                .query("AT+GETMULTID:SD1:", Encoding::Gb2312)
                .unwrap()
                .as_deref(),
            Some(note.as_str())
        );
    }

    #[test]
    fn reply_shapes() {
        let (fake, logger) = Fake::connect();
        let query = |command| logger.query(command, Encoding::Ascii).unwrap();
        assert_eq!(query("AT+GETSN:").as_deref(), Some("M5010282"));
        fake.set_value("AT+GETMULTID:UNIT:", "1");
        assert_eq!(query("AT+GETMULTID:UNIT:").as_deref(), Some("1"));
        assert_eq!(query("AT+GETDEVTYPE:").as_deref(), Some("M2D#V1#1"));
        assert_eq!(
            logger.command("AT+GETTIME:", Encoding::Ascii).unwrap(),
            "20261218022935TZ:0"
        );
    }

    #[test]
    fn unsupported_is_none() {
        let (_fake, logger) = Fake::connect();
        assert_eq!(
            logger.query("AT+GETHIGHHUMI:", Encoding::Ascii).unwrap(),
            None
        );
        assert_eq!(logger.command("AT+NOSUCH:", Encoding::Ascii).unwrap(), "");
    }

    #[test]
    fn drops_stale_reply() {
        let (fake, logger) = Fake::connect();
        fake.stale("AT+GETLOWT3:0;");
        assert_eq!(
            logger
                .query("AT+GETSN:", Encoding::Ascii)
                .unwrap()
                .as_deref(),
            Some("M5010282")
        );
    }

    #[test]
    fn set_replies() {
        let (fake, logger) = Fake::connect();
        logger
            .send("AT+SETTEMPPERIOD:300", Encoding::Ascii, SetReply::Ok)
            .unwrap();
        assert_eq!(fake.value("AT+GETTEMPPERIOD:"), "300");
        logger
            .send("AT+SETHIGHTEMP:100", Encoding::Ascii, SetReply::OkOrSilent)
            .unwrap();
        assert_eq!(fake.value("AT+GETHIGHTEMP:"), "100");
        logger
            .send("AT+SETDSTARTTIME:60", Encoding::Ascii, SetReply::OkOrSilent)
            .unwrap();
        assert_eq!(fake.value("AT+GETDSTARTTIME:"), "60");
        let error = logger
            .send("AT+SETHIGHTEMP:90", Encoding::Ascii, SetReply::Ok)
            .unwrap_err();
        assert!(
            matches!(&error, TransportError::Rejected { reply, .. } if reply == "no reply"),
            "{error}"
        );
        fake.reply("AT+SETLOWTEMP:10", "ERROR");
        let error = logger
            .send("AT+SETLOWTEMP:10", Encoding::Ascii, SetReply::OkOrSilent)
            .unwrap_err();
        assert!(
            matches!(&error, TransportError::Rejected { reply, .. } if reply == "ERROR"),
            "{error}"
        );
    }

    #[test]
    fn crosstalk_retried() {
        let (fake, logger) = Fake::connect();
        fake.crosstalk(FOREIGN, 2);
        assert_eq!(
            logger
                .query("AT+GETSN:", Encoding::Ascii)
                .unwrap()
                .as_deref(),
            Some("M5010282")
        );
        assert_eq!(fake.commands(), vec!["AT+GETSN:"; 3]);
        fake.clear();
        fake.crosstalk(FOREIGN, 2);
        logger
            .send("AT+SETHIGHTEMP:100", Encoding::Ascii, SetReply::OkOrSilent)
            .unwrap();
        assert_eq!(fake.commands().len(), 3);
    }

    #[test]
    fn crosstalk_gives_up() {
        let (fake, logger) = Fake::connect();
        fake.crosstalk(FOREIGN, 3);
        let error = logger.query("AT+GETSN:", Encoding::Ascii).unwrap_err();
        assert!(
            matches!(
                &error,
                TransportError::Crosstalk { command, reply }
                    if command == "AT+GETSN:" && reply == &format!("AT+GETSN:M5010282;{FOREIGN}")
            ),
            "{error}"
        );
        assert_eq!(fake.commands().len(), 3);
        fake.crosstalk(FOREIGN, 3);
        assert!(matches!(
            logger.send("AT+SETLOWTEMP:10", Encoding::Ascii, SetReply::Ok),
            Err(TransportError::Crosstalk { .. })
        ));
        assert_eq!(fake.value("AT+GETLOWTEMP:"), "10");
    }

    #[test]
    fn input_report_id_stripped() {
        let (fake, logger) = Fake::connect();
        fake.set_value("AT+GETMODE:", "4");
        let reply = logger.command("AT+GETMODE:", Encoding::Ascii).unwrap();
        assert!(!reply.as_bytes().contains(&INPUT_REPORT_ID));
        assert_eq!(reply, "AT+GETMODE:4;");
    }
}
