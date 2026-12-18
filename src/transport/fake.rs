//! A simulated M2D#V1#1 logger that answers like the real one (see
//! PROTOCOL.md), for tests that need no hardware.

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::rc::Rc;

use hidapi::HidError;

use super::Hid;
use super::INPUT_REPORT_ID;
use super::Logger;
use super::OUTPUT_REPORT_ID;
use super::OUTPUT_REPORT_LEN;
use super::SET_OK;
use crate::text::Encoding;

/// Data bytes in one input report, after its ID byte.
pub(super) const INPUT_DATA_LEN: usize = 23;
const MODEL: &str = "M2D#V1#1";
const SERIAL: &str = "M5010282";
const CLOCK_GET: &str = "AT+GETTIME:";
const CLOCK_SET: &str = "AT+SETTIMEZONE:";
const ZONE_MARKER: &str = "TZ:";
/// Clock as written by a set, zone with leading zeros.
const INITIAL_CLOCK: &str = "20261218022935TZ:0000";

/// How the logger frames a query reply.
#[derive(Clone, Copy, Debug)]
enum Echo {
    /// Whole command, value, ';': `AT+GETSN:M5010282;`.
    Full,
    /// Whole command and value, no ';': `AT+GETBATVOL:3`.
    Unterminated,
    /// Command after its first ':', then value: `UNIT:1`.
    Partial,
    /// Value alone: `M2D#V1#1`.
    Whole,
}

/// One stored value and the commands that read and write it.
#[derive(Debug)]
struct Register {
    get: &'static str,
    /// Set command prefix; empty if read-only.
    set: &'static str,
    echo: Echo,
    /// Applies a set without replying.
    silent: bool,
    initial: &'static str,
}

const fn read_only(get: &'static str, echo: Echo, initial: &'static str) -> Register {
    Register {
        get,
        set: "",
        echo,
        silent: false,
        initial,
    }
}

const fn register(
    get: &'static str,
    set: &'static str,
    echo: Echo,
    initial: &'static str,
) -> Register {
    Register {
        get,
        set,
        echo,
        silent: false,
        initial,
    }
}

const fn silent(register: Register) -> Register {
    Register {
        silent: true,
        ..register
    }
}

/// Everything M2D#V1#1 answers, as shipped.  Humidity and other models'
/// commands are absent, so they get no reply.
const REGISTERS: [Register; 28] = [
    read_only("AT+GETDEVTYPE:", Echo::Whole, MODEL),
    read_only("AT+GETSN:", Echo::Full, SERIAL),
    read_only("AT+GETMODE:", Echo::Full, "2"),
    read_only("AT+GETBATVOL:", Echo::Unterminated, "3"),
    read_only("AT+GETMULTID:EXPTIME:", Echo::Partial, "1798732800"),
    read_only("AT+GETMULTID:BootMode:", Echo::Partial, "0"),
    read_only("AT+GETMULTID:BootTime:", Echo::Partial, "0"),
    register("AT+GETTEMPPERIOD:", "AT+SETTEMPPERIOD:", Echo::Full, "600"),
    silent(register(
        "AT+GETDSTARTTIME:",
        "AT+SETDSTARTTIME:",
        Echo::Full,
        "0",
    )),
    register(
        "AT+GETMULTID:UNIT:",
        "AT+SETMULTID:UNIT:",
        Echo::Partial,
        "0",
    ),
    silent(register(
        "AT+GETHIGHTEMP:",
        "AT+SETHIGHTEMP:",
        Echo::Full,
        "80",
    )),
    register("AT+GETLOWTEMP:", "AT+SETLOWTEMP:", Echo::Full, "20"),
    register("AT+GETHIGHT2:", "AT+SETHIGHT2:", Echo::Full, "0"),
    register("AT+GETLOWT2:", "AT+SETLOWT2:", Echo::Full, "0"),
    register("AT+GETHIGHT3:", "AT+SETHIGHT3:", Echo::Full, "0"),
    register("AT+GETLOWT3:", "AT+SETLOWT3:", Echo::Full, "0"),
    register(
        "AT+KEYSTOPENABLEGET:",
        "AT+KEYSTOPENABLESET:",
        Echo::Full,
        "1",
    ),
    register(
        "AT+GETMULTID:MULTON:",
        "AT+SETMULTID:MULTON:",
        Echo::Full,
        "0",
    ),
    register(
        "AT+GETMULTID:SLEEPTIME:",
        "AT+SETMULTID:SLEEPTIME:",
        Echo::Partial,
        "15",
    ),
    register("AT+GETPDFLAN:", "AT+SETPDFLAN:", Echo::Full, "1"),
    register(
        "AT+GETMULTID:SID:",
        "AT+SETMULTID:SID:",
        Echo::Unterminated,
        "  ",
    ),
    register("AT+GETMULTID:SD1:", "AT+SETMULTID:SD1:", Echo::Full, "  "),
    register("AT+GETMULTID:SD2:", "AT+SETMULTID:SD2:", Echo::Full, "  "),
    register("AT+GETMULTID:SD3:", "AT+SETMULTID:SD3:", Echo::Full, "  "),
    register("AT+GETMULTID:SD4:", "AT+SETMULTID:SD4:", Echo::Full, "  "),
    register("AT+GETMULTID:SD5:", "AT+SETMULTID:SD5:", Echo::Full, "  "),
    register("AT+GETMULTID:SD6:", "AT+SETMULTID:SD6:", Echo::Full, "  "),
    register("AT+GETMULTID:SD7:", "AT+SETMULTID:SD7:", Echo::Full, "  "),
];

/// The simulated logger's memory and the traffic it has seen.
#[derive(Debug)]
struct Device {
    /// Stored values by get command, as sent (padding included).
    values: HashMap<&'static str, String>,
    /// Clock and zone as last set: `YYYYMMDDHHMMSSTZ:<zone>`.
    clock: String,
    /// Output reports received, whole.
    reports: Vec<Vec<u8>>,
    /// Commands received, decoded.
    commands: Vec<String>,
    /// Input reports waiting to be read.
    pending: VecDeque<Vec<u8>>,
    /// Replies that replace the normal one, by command.
    replies: HashMap<String, String>,
    /// Another program's reply, mixed into this many coming replies.
    crosstalk: Option<(String, usize)>,
}

/// Handle on a simulated logger; clones share it.
#[derive(Clone, Debug)]
pub(crate) struct Fake(Rc<RefCell<Device>>);

impl Fake {
    /// A logger as shipped, and a `Logger` connected to it.
    pub(crate) fn connect() -> (Self, Logger) {
        let device = Device {
            values: REGISTERS
                .iter()
                .map(|register| (register.get, register.initial.to_owned()))
                .collect(),
            clock: INITIAL_CLOCK.to_owned(),
            reports: Vec::new(),
            commands: Vec::new(),
            pending: VecDeque::new(),
            replies: HashMap::new(),
            crosstalk: None,
        };
        let fake = Self(Rc::new(RefCell::new(device)));
        let logger = Logger {
            device: Box::new(fake.clone()),
            _lock: None,
        };
        (fake, logger)
    }

    /// Commands received so far, decoded.
    pub(crate) fn commands(&self) -> Vec<String> {
        self.0.borrow().commands.clone()
    }

    /// Forgets the commands and reports received so far.
    pub(crate) fn clear(&self) {
        let mut device = self.0.borrow_mut();
        device.commands.clear();
        device.reports.clear();
    }

    /// Output reports received so far, whole.
    pub(crate) fn reports(&self) -> Vec<Vec<u8>> {
        self.0.borrow().reports.clone()
    }

    /// The value stored for `get`, as sent.
    pub(crate) fn value(&self, get: &str) -> String {
        self.0.borrow().values[get].clone()
    }

    pub(crate) fn set_value(&self, get: &'static str, value: &str) {
        self.0.borrow_mut().values.insert(get, value.to_owned());
    }

    /// Clock and zone as last set.
    pub(crate) fn clock(&self) -> String {
        self.0.borrow().clock.clone()
    }

    /// Makes the logger answer `command` with `reply` instead.
    pub(crate) fn reply(&self, command: &str, reply: &str) {
        self.0
            .borrow_mut()
            .replies
            .insert(command.to_owned(), reply.to_owned());
    }

    /// Mixes `foreign` into the replies to the next `count` commands, as
    /// when another program talks to the logger at the same time.
    pub(crate) fn crosstalk(&self, foreign: &str, count: usize) {
        self.0.borrow_mut().crosstalk = Some((foreign.to_owned(), count));
    }

    /// Queues a reply nobody asked for, as left over from an earlier command.
    pub(crate) fn stale(&self, reply: &str) {
        self.0.borrow_mut().queue(reply);
    }
}

impl Device {
    /// Splits `reply` into input reports and queues them.
    fn queue(&mut self, reply: &str) {
        let bytes = Encoding::Gb2312
            .encode(reply)
            .expect("fake replies are GB2312");
        for chunk in bytes.chunks(INPUT_DATA_LEN) {
            let mut report = vec![0; INPUT_DATA_LEN + 1];
            report[0] = INPUT_REPORT_ID;
            report[1..=chunk.len()].copy_from_slice(chunk);
            self.pending.push_back(report);
        }
    }

    /// The logger's reply to `command`; None where it stays silent.
    fn answer(&mut self, command: &str) -> Option<String> {
        if let Some(reply) = self.replies.get(command) {
            return Some(reply.clone());
        }
        if command == CLOCK_GET {
            return Some(reported_clock(&self.clock));
        }
        if let Some(clock) = command.strip_prefix(CLOCK_SET) {
            self.clock = clock.to_owned();
            return Some(SET_OK.to_owned());
        }
        if let Some(register) = REGISTERS.iter().find(|register| register.get == command) {
            let value = &self.values[register.get];
            return Some(match register.echo {
                Echo::Full => format!("{command}{value};"),
                Echo::Unterminated => format!("{command}{value}"),
                Echo::Partial => {
                    let (_, rest) = command.split_once(':').expect("commands have a ':'");
                    format!("{rest}{value}")
                }
                Echo::Whole => value.clone(),
            });
        }
        let (register, value) = REGISTERS.iter().find_map(|register| {
            let value = command
                .strip_prefix(register.set)
                .filter(|_| !register.set.is_empty())?;
            Some((register, value))
        })?;
        self.values.insert(register.get, value.to_owned());
        (!register.silent).then(|| SET_OK.to_owned())
    }
}

/// `clock` as GETTIME reports it: the zone without leading zeros.
fn reported_clock(clock: &str) -> String {
    let (time, zone) = clock.split_once(ZONE_MARKER).expect("clock has a zone");
    let (sign, digits) = match zone.strip_prefix('-') {
        Some(digits) => ("-", digits),
        None => ("", zone),
    };
    let digits = digits.trim_start_matches('0');
    let digits = if digits.is_empty() { "0" } else { digits };
    format!("{time}{ZONE_MARKER}{sign}{digits}")
}

impl Hid for Fake {
    fn write(&self, report: &[u8]) -> Result<usize, HidError> {
        assert_eq!(report.len(), OUTPUT_REPORT_LEN, "output report length");
        assert_eq!(report[0], OUTPUT_REPORT_ID, "output report ID");
        let end = report.iter().rposition(|b| *b != 0).map_or(1, |i| i + 1);
        let command = Encoding::Gb2312.decode(&report[1..end]);
        let mut device = self.0.borrow_mut();
        device.reports.push(report.to_vec());
        device.commands.push(command.clone());
        let reply = device.answer(&command);
        let foreign = match device.crosstalk.take() {
            Some((foreign, count)) if count > 0 => {
                device.crosstalk = Some((foreign.clone(), count - 1));
                Some(foreign)
            }
            _ => None,
        };
        let reply = match (reply, foreign) {
            (Some(reply), Some(foreign)) => Some(reply + &foreign),
            (reply, foreign) => reply.or(foreign),
        };
        if let Some(reply) = reply {
            device.queue(&reply);
        }
        Ok(report.len())
    }

    /// Returns at once: 0 bytes when nothing is queued, so tests do not
    /// wait out the real timeouts.
    fn read_timeout(&self, buffer: &mut [u8], _timeout_ms: i32) -> Result<usize, HidError> {
        let Some(report) = self.0.borrow_mut().pending.pop_front() else {
            return Ok(0);
        };
        buffer[..report.len()].copy_from_slice(&report);
        Ok(report.len())
    }
}
