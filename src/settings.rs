use std::collections::HashMap;

use chrono::Utc;
use serde_json::Value as Json;
use serde_json::json;

use crate::text::Encoding;
use crate::text::clean_shipment_text;
use crate::text::gb2312_len;
use crate::text::pad_text;
use crate::text::split_gb2312;
use crate::transport::Logger;
use crate::transport::SetReply;
use crate::transport::TransportError;
use crate::units::Clock;
use crate::units::InvalidValue;
use crate::units::Seconds;
use crate::units::TempUnit;
use crate::units::Tenths;
use crate::units::UtcOffset;
use crate::units::display_epoch;

const SHIPMENT_ID_MAX_BYTES: usize = 40;
/// Shipment description is stored in slots SD1..SD7.
const NOTE_SLOTS: usize = 7;
const NOTE_SLOT_BYTES: usize = 39;
/// Clock read back after a write must be within this many seconds.
const CLOCK_TOLERANCE_SECONDS: f64 = 5.0;
/// Model-string prefix pattern for humidity models: 'M', a digit, 'H'.
const HUMIDITY_MODEL_LETTER: u8 = b'H';
const MODEL: &str = "model";
const UNIT: &str = "unit";
const TIMEZONE: &str = "timezone";

/// Logger states reported by AT+GETMODE.
const STATES: [(i64, &str); 7] = [
    (0, "initial"),
    (1, "factory"),
    (2, "silent (not started)"),
    (3, "start delay"),
    (4, "recording"),
    (5, "stopped"),
    (6, "paused"),
];
const ON_OFF: &[(i64, &str)] = &[(0, "off"), (1, "on")];
const UNITS: &[(i64, &str)] = &[(0, "C"), (1, "F")];
const PDF_LANGUAGES: &[(i64, &str)] = &[(0, "chinese"), (1, "english")];
/// Boolean words accepted for on/off settings, with their wire values.
const BOOLEAN_WORDS: [(&str, i64); 6] = [
    ("on", 1),
    ("yes", 1),
    ("true", 1),
    ("off", 0),
    ("no", 0),
    ("false", 0),
];
/// Typed and shown for an alarm that is off.
const OFF: &str = "off";
/// Between the low and high limit of a typed or shown alarm.
const RANGE_SEPARATOR: &str = "..";
/// Shown between the low and high limit.
const RANGE_SHOWN: &str = " .. ";
/// Alarm temperature limits the vendor app allows on any model.
const TEMPERATURE_SCALE: Scale = Scale::Temperature {
    min: Tenths(-400),
    max: Tenths(800),
};
const HUMIDITY_SCALE: Scale = Scale::Humidity { min: 0, max: 100 };
const HUMIDITY_UNIT: &str = "%RH";

/// How a read-only value is shown.
#[derive(Debug)]
enum InfoStyle {
    Plain,
    /// Logger state number, with its meaning.
    State,
    /// Unix timestamp.
    Epoch,
}

/// How a setting's value is interpreted, validated and shown.
#[derive(Debug)]
enum Kind {
    Info(InfoStyle),
    /// Whole number within a range, shown with `unit`.
    Integer {
        min: i64,
        max: i64,
        unit: &'static str,
    },
    /// Duration in seconds; `note` is appended to the hint.
    Duration {
        min: Seconds,
        max: Seconds,
        note: &'static str,
    },
    /// One of a fixed set of (wire value, label) pairs.
    Choice(&'static [(i64, &'static str)]),
    /// Low and high limit, written as two commands; both 0 is off.
    Alarm(Alarm),
    /// One GB2312 string.
    ShipmentId,
    /// GB2312 text split across numbered slots; `get` and `set` are the
    /// command prefixes before the slot number.
    ShipmentNote,
    /// Clock and time zone, always written together.
    Clock,
}

/// Units and range of an alarm's limits.
#[derive(Debug)]
enum Scale {
    /// Tenths of a degree C.
    Temperature { min: Tenths, max: Tenths },
    /// Percent relative humidity.
    Humidity { min: i32, max: i32 },
}

impl Scale {
    fn hint(&self) -> String {
        match self {
            Self::Temperature { .. } => format!(
                "{OFF}, or LOW{RANGE_SEPARATOR}HIGH; a bare number is in the chosen unit, \
                 e.g. 2{RANGE_SEPARATOR}8, 35.6F{RANGE_SEPARATOR}46.4F, -25{RANGE_SEPARATOR}-18"
            ),
            Self::Humidity { min, max } => format!(
                "{OFF}, or LOW{RANGE_SEPARATOR}HIGH {HUMIDITY_UNIT} within {min} to {max}, \
                 e.g. 20{RANGE_SEPARATOR}80"
            ),
        }
    }

    /// One limit as typed, in wire units.
    fn parse_limit(&self, text: &str, unit: TempUnit) -> Result<i32, InvalidValue> {
        match self {
            Self::Temperature { min, max } => {
                let tenths = Tenths::parse(text, unit)?;
                if !(*min..=*max).contains(&tenths) {
                    return Err(InvalidValue::new(format!(
                        "limits must be {} to {}",
                        min.show(unit),
                        max.show(unit)
                    )));
                }
                Ok(tenths.0)
            }
            Self::Humidity { min, max } => {
                let n: i32 = text
                    .trim()
                    .parse()
                    .map_err(|_| InvalidValue::new("expected whole numbers"))?;
                if !(*min..=*max).contains(&n) {
                    return Err(InvalidValue::new(format!(
                        "limits must be {min} to {max} {HUMIDITY_UNIT}"
                    )));
                }
                Ok(n)
            }
        }
    }

    /// "off" or "LOW..HIGH"; low must be below high.
    fn parse(&self, text: &str, unit: TempUnit) -> Result<Option<Limits>, InvalidValue> {
        if text.trim().eq_ignore_ascii_case(OFF) {
            return Ok(None);
        }
        let (low, high) = text.split_once(RANGE_SEPARATOR).ok_or_else(|| {
            InvalidValue::new(format!("expected {OFF} or LOW{RANGE_SEPARATOR}HIGH"))
        })?;
        let (low, high) = (self.parse_limit(low, unit)?, self.parse_limit(high, unit)?);
        if low >= high {
            return Err(InvalidValue::new("low limit must be below high limit"));
        }
        Ok(Some(Limits { low, high }))
    }

    /// `limits` in `unit`: for reading ("2.0 .. 8.0 C") or, without
    /// `shown`, for editing ("2.0..8.0").
    fn show(&self, limits: Limits, unit: TempUnit, shown: bool) -> String {
        let separator = if shown { RANGE_SHOWN } else { RANGE_SEPARATOR };
        let (low, high, symbol) = match self {
            Self::Temperature { .. } => {
                let [low, high] = [limits.low, limits.high].map(|n| Tenths(n).degrees(unit));
                (format!("{low:.1}"), format!("{high:.1}"), unit.symbol())
            }
            Self::Humidity { .. } => (
                limits.low.to_string(),
                limits.high.to_string(),
                HUMIDITY_UNIT,
            ),
        };
        if shown {
            format!("{low}{separator}{high} {symbol}")
        } else {
            format!("{low}{separator}{high}")
        }
    }
}

/// Get and set commands for one limit of an alarm.
#[derive(Debug)]
struct Limit {
    get: &'static str,
    set: &'static str,
    set_reply: SetReply,
}

/// The commands and units of one alarm.  The logger has no on/off switch:
/// both limits 0 is off, as the vendor's report treats it.
#[derive(Debug)]
struct Alarm {
    low: Limit,
    high: Limit,
    scale: Scale,
}

/// Which loggers answer a setting.
#[derive(Debug, PartialEq, Eq)]
enum Models {
    All,
    Humidity,
}

/// One entry in the settings table.
#[derive(Debug)]
pub(crate) struct Setting {
    /// Name used on the command line and in JSON.
    pub(crate) name: &'static str,
    pub(crate) label: &'static str,
    get: &'static str,
    /// Set command prefix; empty for read-only settings.
    set: &'static str,
    set_reply: SetReply,
    kind: Kind,
    models: Models,
}

/// A setting's value, as read from the logger or typed by the user.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Value {
    Info(String),
    Integer(i64),
    Duration(Seconds),
    Choice(i64),
    /// Alarm limits in the logger's units; None is off.
    Alarm(Option<Limits>),
    Text(String),
    Clock(Clock),
    /// Staged clock write: the zone to use; time comes from this computer.
    Offset(UtcOffset),
}

/// An alarm's low and high limit, in its scale's wire units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Limits {
    low: i32,
    high: i32,
}

impl Limits {
    /// Limits as the logger reports them; both 0 is off.
    fn from_wire(low: i32, high: i32) -> Option<Self> {
        (low, high).ne(&(0, 0)).then_some(Self { low, high })
    }
}

/// Values read from the logger, by setting name. A missing entry means the
/// logger does not answer that setting (or it was not read).
#[derive(Clone, Debug, Default)]
pub(crate) struct State(HashMap<&'static str, Value>);

/// Values to write, by setting name.
pub(crate) type Changes = HashMap<&'static str, Value>;

/// Result of writing one setting.
pub(crate) struct Outcome {
    pub(crate) setting: &'static Setting,
    pub(crate) ok: bool,
    pub(crate) message: String,
}

const fn info(
    name: &'static str,
    label: &'static str,
    get: &'static str,
    style: InfoStyle,
) -> Setting {
    Setting {
        name,
        label,
        get,
        set: "",
        set_reply: SetReply::Ok,
        kind: Kind::Info(style),
        models: Models::All,
    }
}

const fn setting(
    name: &'static str,
    label: &'static str,
    get: &'static str,
    set: &'static str,
    kind: Kind,
) -> Setting {
    Setting {
        name,
        label,
        get,
        set,
        set_reply: SetReply::Ok,
        kind,
        models: Models::All,
    }
}

const fn limit(get: &'static str, set: &'static str) -> Limit {
    Limit {
        get,
        set,
        set_reply: SetReply::Ok,
    }
}

const fn alarm(name: &'static str, label: &'static str, low: Limit, high: Limit) -> Setting {
    setting(
        name,
        label,
        "",
        "",
        Kind::Alarm(Alarm {
            low,
            high,
            scale: TEMPERATURE_SCALE,
        }),
    )
}

/// Marks a set the firmware applies without replying OK (seen on M2D#V1#1).
const fn silent(setting: Setting) -> Setting {
    Setting {
        set_reply: SetReply::OkOrSilent,
        ..setting
    }
}

/// `silent` for one limit of an alarm.
const fn silent_limit(limit: Limit) -> Limit {
    Limit {
        set_reply: SetReply::OkOrSilent,
        ..limit
    }
}

/// Every known setting, in the order shown and written.
pub(crate) static SETTINGS: [Setting; 21] = [
    info(MODEL, "Model", "AT+GETDEVTYPE:", InfoStyle::Plain),
    info("serial", "Serial number", "AT+GETSN:", InfoStyle::Plain),
    info("state", "State", "AT+GETMODE:", InfoStyle::State),
    info(
        "battery",
        "Battery level",
        "AT+GETBATVOL:",
        InfoStyle::Plain,
    ),
    info(
        "expiry",
        "Expiry",
        "AT+GETMULTID:EXPTIME:",
        InfoStyle::Epoch,
    ),
    info(
        "start-mode",
        "Start mode",
        "AT+GETMULTID:BootMode:",
        InfoStyle::Plain,
    ),
    info(
        "start-time",
        "Timed start",
        "AT+GETMULTID:BootTime:",
        InfoStyle::Plain,
    ),
    setting(
        TIMEZONE,
        "Clock / time zone",
        "AT+GETTIME:",
        "AT+SETTIMEZONE:",
        Kind::Clock,
    ),
    setting(
        "interval",
        "Log interval",
        "AT+GETTEMPPERIOD:",
        "AT+SETTEMPPERIOD:",
        Kind::Duration {
            min: Seconds(60),
            max: Seconds(86_400),
            note: "; vendor app offers 1, 2, 5, 10, 30, 60 min",
        },
    ),
    silent(setting(
        "start-delay",
        "Start delay",
        "AT+GETDSTARTTIME:",
        "AT+SETDSTARTTIME:",
        Kind::Duration {
            min: Seconds(0),
            max: Seconds(864_000),
            note: "",
        },
    )),
    setting(
        UNIT,
        "Display unit",
        "AT+GETMULTID:UNIT:",
        "AT+SETMULTID:UNIT:",
        Kind::Choice(UNITS),
    ),
    alarm(
        "alarm",
        "Temp alarm",
        limit("AT+GETLOWTEMP:", "AT+SETLOWTEMP:"),
        silent_limit(limit("AT+GETHIGHTEMP:", "AT+SETHIGHTEMP:")),
    ),
    alarm(
        "alarm2",
        "Temp alarm 2",
        limit("AT+GETLOWT2:", "AT+SETLOWT2:"),
        limit("AT+GETHIGHT2:", "AT+SETHIGHT2:"),
    ),
    alarm(
        "alarm3",
        "Temp alarm 3",
        limit("AT+GETLOWT3:", "AT+SETLOWT3:"),
        limit("AT+GETHIGHT3:", "AT+SETHIGHT3:"),
    ),
    Setting {
        models: Models::Humidity,
        ..setting(
            "humidity-alarm",
            "Humidity alarm",
            "",
            "",
            Kind::Alarm(Alarm {
                low: limit("AT+GETLOWHUMI:", "AT+SETLOWHUMI:"),
                high: limit("AT+GETHIGHHUMI:", "AT+SETHIGHHUMI:"),
                scale: HUMIDITY_SCALE,
            }),
        )
    },
    setting(
        "button-stop",
        "Stop by button",
        "AT+KEYSTOPENABLEGET:",
        "AT+KEYSTOPENABLESET:",
        Kind::Choice(ON_OFF),
    ),
    setting(
        "repeat-start",
        "Repeat start",
        "AT+GETMULTID:MULTON:",
        "AT+SETMULTID:MULTON:",
        Kind::Choice(ON_OFF),
    ),
    setting(
        "display-time",
        "Display on time",
        "AT+GETMULTID:SLEEPTIME:",
        "AT+SETMULTID:SLEEPTIME:",
        Kind::Integer {
            min: 5,
            max: 60,
            unit: "s",
        },
    ),
    setting(
        "pdf-language",
        "PDF language",
        "AT+GETPDFLAN:",
        "AT+SETPDFLAN:",
        Kind::Choice(PDF_LANGUAGES),
    ),
    setting(
        "shipment-id",
        "Shipment ID",
        "AT+GETMULTID:SID:",
        "AT+SETMULTID:SID:",
        Kind::ShipmentId,
    ),
    setting(
        "shipment-note",
        "Shipment description",
        "AT+GETMULTID:SD",
        "AT+SETMULTID:SD",
        Kind::ShipmentNote,
    ),
];

pub(crate) fn find(name: &str) -> Option<&'static Setting> {
    SETTINGS.iter().find(|setting| setting.name == name)
}

pub(crate) fn timezone() -> &'static Setting {
    find(TIMEZONE).expect("timezone is in the settings table")
}

impl Setting {
    pub(crate) fn writable(&self) -> bool {
        !matches!(self.kind, Kind::Info(_))
    }

    pub(crate) fn is_clock(&self) -> bool {
        matches!(self.kind, Kind::Clock)
    }

    /// For enumerated settings, the values to cycle through.
    pub(crate) fn choices(&self) -> Option<&'static [(i64, &'static str)]> {
        match self.kind {
            Kind::Choice(choices) => Some(choices),
            _ => None,
        }
    }

    /// What values are accepted; empty for read-only settings.
    pub(crate) fn hint(&self) -> String {
        match &self.kind {
            Kind::Info(_) => String::new(),
            Kind::Integer { min, max, unit } => {
                format!("{min} to {max} {unit}").trim_end().to_owned()
            }
            Kind::Duration { min, max, note } => {
                format!("{min} to {max}, e.g. 600, 10m, 1h30m{note}")
            }
            Kind::Choice(choices) => choices
                .iter()
                .map(|(_, label)| *label)
                .collect::<Vec<_>>()
                .join(" | "),
            Kind::Alarm(alarm) => alarm.scale.hint(),
            Kind::ShipmentId => {
                format!("up to {SHIPMENT_ID_MAX_BYTES} bytes of text; empty to clear")
            }
            Kind::ShipmentNote => {
                format!(
                    "up to about {} bytes of text; empty to clear",
                    NOTE_SLOTS * NOTE_SLOT_BYTES
                )
            }
            Kind::Clock => {
                "UTC offset, e.g. -08:00, +0530, utc, local; also sets the clock from this computer"
                    .to_owned()
            }
        }
    }

    /// Text to start editing `value` from, in the user's temperature unit.
    pub(crate) fn edit_text(&self, value: &Value, unit: TempUnit) -> String {
        match (value, &self.kind) {
            (Value::Clock(Clock { offset, .. }) | Value::Offset(offset), _) => {
                offset.to_string().trim_start_matches("UTC").to_owned()
            }
            (Value::Duration(seconds), _) => seconds.to_string(),
            (Value::Alarm(None), _) => OFF.to_owned(),
            (Value::Alarm(Some(limits)), Kind::Alarm(alarm)) => {
                alarm.scale.show(*limits, unit, false)
            }
            (Value::Integer(n) | Value::Choice(n), _) => n.to_string(),
            (Value::Text(text) | Value::Info(text), _) => text.clone(),
            (Value::Alarm(Some(_)), _) => unreachable!("alarm values belong to alarm settings"),
        }
    }

    fn supported(&self, model: Option<&str>) -> bool {
        match self.models {
            Models::All => true,
            Models::Humidity => model.is_some_and(|model| {
                let bytes = model.as_bytes();
                bytes.len() >= 3
                    && bytes[0] == b'M'
                    && bytes[1].is_ascii_digit()
                    && bytes[2] == HUMIDITY_MODEL_LETTER
            }),
        }
    }

    fn unexpected(&self, command: &str, reply: &str) -> TransportError {
        TransportError::UnexpectedReply {
            command: command.to_owned(),
            reply: reply.to_owned(),
        }
    }

    /// Reads the setting; None if the logger does not answer it.
    pub(crate) fn read(&self, logger: &Logger) -> Result<Option<Value>, TransportError> {
        let integer = |reply: &str| {
            reply
                .trim()
                .parse::<i64>()
                .map_err(|_| self.unexpected(self.get, reply))
        };
        let value = match &self.kind {
            Kind::Clock => {
                let reply = logger.command(self.get, Encoding::Ascii)?;
                return Ok(Clock::parse_reply(&reply, Utc::now().naive_utc()).map(Value::Clock));
            }
            Kind::ShipmentNote => {
                let mut text = String::new();
                for slot in 1..=NOTE_SLOTS {
                    match logger.query(&format!("{}{slot}:", self.get), Encoding::Gb2312)? {
                        Some(part) => text.push_str(&part),
                        None => return Ok(None),
                    }
                }
                return Ok(Some(Value::Text(text.trim_end().to_owned())));
            }
            Kind::ShipmentId => {
                let reply = logger.query(self.get, Encoding::Gb2312)?;
                return Ok(reply.map(|text| Value::Text(text.trim_end().to_owned())));
            }
            Kind::Alarm(alarm) => {
                let read = |limit: &Limit| -> Result<Option<i32>, TransportError> {
                    logger
                        .query(limit.get, Encoding::Ascii)?
                        .map(|reply| {
                            reply
                                .trim()
                                .parse()
                                .map_err(|_| self.unexpected(limit.get, &reply))
                        })
                        .transpose()
                };
                let (Some(low), Some(high)) = (read(&alarm.low)?, read(&alarm.high)?) else {
                    return Ok(None);
                };
                return Ok(Some(Value::Alarm(Limits::from_wire(low, high))));
            }
            _ => match logger.query(self.get, Encoding::Ascii)? {
                Some(reply) => reply,
                None => return Ok(None),
            },
        };
        let value = match &self.kind {
            Kind::Info(_) => Value::Info(value),
            Kind::Integer { .. } => Value::Integer(integer(&value)?),
            Kind::Choice(_) => Value::Choice(integer(&value)?),
            Kind::Duration { .. } => Value::Duration(Seconds(
                value
                    .trim()
                    .parse()
                    .map_err(|_| self.unexpected(self.get, &value))?,
            )),
            Kind::ShipmentId | Kind::ShipmentNote | Kind::Clock | Kind::Alarm(_) => {
                unreachable!("handled above")
            }
        };
        Ok(Some(value))
    }

    pub(crate) fn write(&self, logger: &Logger, value: &Value) -> Result<(), TransportError> {
        let send = |argument: &str, encoding: Encoding| {
            logger.send(&format!("{}{argument}", self.set), encoding, self.set_reply)
        };
        match value {
            Value::Integer(n) | Value::Choice(n) => send(&n.to_string(), Encoding::Ascii),
            Value::Duration(seconds) => send(&seconds.0.to_string(), Encoding::Ascii),
            Value::Alarm(limits) => {
                let Kind::Alarm(alarm) = &self.kind else {
                    unreachable!("alarm values belong to alarm settings")
                };
                let limits = limits.unwrap_or(Limits { low: 0, high: 0 });
                for (limit, value) in [(&alarm.low, limits.low), (&alarm.high, limits.high)] {
                    logger.send(
                        &format!("{}{value}", limit.set),
                        Encoding::Ascii,
                        limit.set_reply,
                    )?;
                }
                Ok(())
            }
            Value::Clock(Clock { offset, .. }) | Value::Offset(offset) => {
                send(&Clock::wire_now(*offset), Encoding::Ascii)
            }
            Value::Text(text) if matches!(self.kind, Kind::ShipmentNote) => {
                let chunks = split_gb2312(text, NOTE_SLOT_BYTES)?;
                for slot in 1..=NOTE_SLOTS {
                    let chunk = chunks.get(slot - 1).map_or("", String::as_str);
                    send(&format!("{slot}:{}", pad_text(chunk)), Encoding::Gb2312)?;
                }
                Ok(())
            }
            Value::Text(text) => send(&pad_text(text), Encoding::Gb2312),
            Value::Info(_) => unreachable!("read-only settings are never written"),
        }
    }

    /// Parses typed text; `unit` is what a bare temperature means.
    pub(crate) fn parse(&self, text: &str, unit: TempUnit) -> Result<Value, InvalidValue> {
        match &self.kind {
            Kind::Info(_) => Err(InvalidValue::new(format!("{} is read-only", self.name))),
            Kind::Integer { min, max, .. } => {
                let n: i64 = text
                    .trim()
                    .parse()
                    .map_err(|_| InvalidValue::new("expected a whole number"))?;
                if !(*min..=*max).contains(&n) {
                    return Err(InvalidValue::new(format!("must be {}", self.hint())));
                }
                Ok(Value::Integer(n))
            }
            Kind::Duration { min, max, .. } => {
                let seconds = Seconds::parse(text)?;
                if !(*min..=*max).contains(&seconds) {
                    return Err(InvalidValue::new(format!("must be {min} to {max}")));
                }
                Ok(Value::Duration(seconds))
            }
            Kind::Choice(choices) => {
                let text = text.trim().to_lowercase();
                let by_label = choices
                    .iter()
                    .find(|(raw, label)| text == label.to_lowercase() || text == raw.to_string());
                let by_word = || {
                    let word = BOOLEAN_WORDS.iter().find(|(word, _)| *word == text)?;
                    choices
                        .iter()
                        .find(|(raw, label)| *raw == word.1 && matches!(*label, "on" | "off"))
                };
                by_label
                    .or_else(by_word)
                    .map(|(raw, _)| Value::Choice(*raw))
                    .ok_or_else(|| InvalidValue::new(format!("expected one of: {}", self.hint())))
            }
            Kind::Alarm(alarm) => alarm.scale.parse(text, unit).map(Value::Alarm),
            Kind::ShipmentId | Kind::ShipmentNote => {
                let text = clean_shipment_text(text).trim_end().to_owned();
                let not_gb2312 = |character: char| {
                    InvalidValue::new(format!(
                        "character {character:?} is not in GB2312, which is all the logger stores"
                    ))
                };
                let too_long = if matches!(self.kind, Kind::ShipmentNote) {
                    let chunks = split_gb2312(&text, NOTE_SLOT_BYTES)
                        .map_err(|e| not_gb2312(e.character))?;
                    (chunks.len() > NOTE_SLOTS).then_some(NOTE_SLOTS * NOTE_SLOT_BYTES)
                } else {
                    let len = gb2312_len(&text).map_err(|e| not_gb2312(e.character))?;
                    (len > SHIPMENT_ID_MAX_BYTES).then_some(SHIPMENT_ID_MAX_BYTES)
                };
                match too_long {
                    Some(limit) => Err(InvalidValue::new(format!(
                        "too long: at most {limit} bytes"
                    ))),
                    None => Ok(Value::Text(text)),
                }
            }
            Kind::Clock => UtcOffset::parse(text).map(Value::Offset),
        }
    }

    /// `value` for people; temperatures in `unit`.
    pub(crate) fn display(&self, value: &Value, unit: TempUnit) -> String {
        match (value, &self.kind) {
            (Value::Info(text), Kind::Info(InfoStyle::State)) => {
                let meaning = text.trim().parse::<i64>().ok().map(|n| {
                    STATES
                        .iter()
                        .find(|(state, _)| *state == n)
                        .map_or("unknown", |(_, meaning)| meaning)
                });
                meaning.map_or_else(|| text.clone(), |meaning| format!("{text}: {meaning}"))
            }
            (Value::Info(text), Kind::Info(InfoStyle::Epoch)) => display_epoch(text),
            (Value::Info(text), _) => text.clone(),
            (Value::Integer(n), Kind::Integer { unit, .. }) if !unit.is_empty() => {
                format!("{n} {unit}")
            }
            (Value::Integer(n), _) => n.to_string(),
            (Value::Duration(seconds), _) => format!("{seconds} ({} s)", seconds.0),
            (Value::Choice(n), Kind::Choice(choices)) => {
                choices.iter().find(|(raw, _)| raw == n).map_or_else(
                    || format!("unknown ({n})"),
                    |(_, label)| (*label).to_owned(),
                )
            }
            (Value::Choice(n), _) => n.to_string(),
            (Value::Alarm(None), _) => OFF.to_owned(),
            (Value::Alarm(Some(limits)), Kind::Alarm(alarm)) => {
                alarm.scale.show(*limits, unit, true)
            }
            (Value::Alarm(Some(_)), _) => unreachable!("alarm values belong to alarm settings"),
            (Value::Text(text), _) if text.is_empty() => "(empty)".to_owned(),
            (Value::Text(text), _) => text.clone(),
            (Value::Clock(clock), _) => clock.display(),
            (Value::Offset(offset), _) => format!("set from this computer, {offset}"),
        }
    }

    /// True if `a` and `b` are the same as far as the logger is concerned.
    pub(crate) fn same(&self, a: &Value, b: &Value) -> bool {
        match (a, b) {
            // Note slots are space-padded, so ignore padding at the seams.
            (Value::Text(a), Value::Text(b)) if matches!(self.kind, Kind::ShipmentNote) => {
                a.replace(' ', "") == b.replace(' ', "")
            }
            (Value::Clock(a), Value::Clock(b)) => {
                a.offset == b.offset
                    && (a.when - b.when).as_seconds_f64().abs() < CLOCK_TOLERANCE_SECONDS
            }
            _ => a == b,
        }
    }

    /// True if what the logger reports after a write matches what was written.
    fn written(&self, wanted: &Value, actual: &Value) -> bool {
        match (wanted, actual) {
            (Value::Offset(offset), Value::Clock(clock))
            | (Value::Clock(Clock { offset, .. }), Value::Clock(clock)) => {
                clock.offset == *offset && clock.drift().abs() < CLOCK_TOLERANCE_SECONDS
            }
            _ => self.same(actual, wanted),
        }
    }
}

impl State {
    pub(crate) fn get(&self, name: &str) -> Option<&Value> {
        self.0.get(name)
    }

    pub(crate) fn info_text(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Value::Info(text) => Some(text),
            _ => None,
        }
    }

    /// Reads `names` (all settings if None), plus the model, which decides
    /// what the logger answers.
    pub(crate) fn read(logger: &Logger, names: Option<&[&str]>) -> Result<Self, TransportError> {
        let mut state = Self::default();
        for setting in &SETTINGS {
            let wanted = names.is_none_or(|names| names.contains(&setting.name));
            if !wanted && setting.name != MODEL {
                continue;
            }
            if !setting.supported(state.info_text(MODEL)) {
                continue;
            }
            if let Some(value) = setting.read(logger)? {
                state.0.insert(setting.name, value);
            }
        }
        Ok(state)
    }

    /// Writes `changes` in table order and reads each back; updates this
    /// state with what the logger now holds.  Messages show temperatures
    /// in `unit`.
    pub(crate) fn apply(
        &mut self,
        logger: &Logger,
        changes: &Changes,
        unit: TempUnit,
    ) -> Vec<Outcome> {
        let mut outcomes = Vec::new();
        for setting in &SETTINGS {
            let Some(wanted) = changes.get(setting.name) else {
                continue;
            };
            let actual = setting
                .write(logger, wanted)
                .and_then(|()| setting.read(logger));
            outcomes.push(match actual {
                Err(error) => Outcome {
                    setting,
                    ok: false,
                    message: error.to_string(),
                },
                Ok(actual) => {
                    match &actual {
                        Some(value) => self.0.insert(setting.name, value.clone()),
                        None => self.0.remove(setting.name),
                    };
                    let ok = actual
                        .as_ref()
                        .is_some_and(|actual| setting.written(wanted, actual));
                    let shown = actual.as_ref().map_or_else(
                        || "no reply".to_owned(),
                        |actual| setting.display(actual, unit),
                    );
                    let message = if ok {
                        shown
                    } else {
                        format!(
                            "wrote {} but logger reports {shown}",
                            setting.display(&staged_form(wanted), unit)
                        )
                    };
                    Outcome {
                        setting,
                        ok,
                        message,
                    }
                }
            });
        }
        outcomes
    }

    /// JSON object of the values read for `names` (in that order), or of
    /// every value read (in table order).
    pub(crate) fn to_json(&self, names: Option<&[&str]>) -> Json {
        let all: Vec<&str> = SETTINGS.iter().map(|setting| setting.name).collect();
        let object = names
            .unwrap_or(&all)
            .iter()
            .filter_map(|name| Some(((*name).to_owned(), json_value(self.get(name)?))))
            .collect();
        Json::Object(object)
    }
}

/// How a pending write is shown: clock writes as the zone only.
pub(crate) fn staged_form(value: &Value) -> Value {
    match value {
        Value::Clock(clock) => Value::Offset(clock.offset),
        other => other.clone(),
    }
}

fn json_value(value: &Value) -> Json {
    match value {
        Value::Info(text) | Value::Text(text) => json!(text),
        Value::Integer(n) | Value::Choice(n) => json!(n),
        Value::Duration(seconds) => json!(seconds.0),
        Value::Alarm(limits) => limits.map_or(
            Json::Null,
            |limits| json!({"low": limits.low, "high": limits.high}),
        ),
        Value::Clock(clock) => json!({
            "time": clock.when.format("%Y-%m-%dT%H:%M:%S").to_string(),
            "utc_offset": clock.offset.to_string(),
        }),
        Value::Offset(offset) => json!(offset.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDateTime;
    use serde_json::json;

    use super::CLOCK_TOLERANCE_SECONDS;
    use super::Changes;
    use super::Limits;
    use super::Outcome;
    use super::State;
    use super::Value;
    use super::find;
    use crate::transport::Logger;
    use crate::transport::fake::Fake;
    use crate::units::Clock;
    use crate::units::Seconds;
    use crate::units::TempUnit;
    use crate::units::UtcOffset;

    /// Model string matching the humidity-model pattern.
    const HUMIDITY_MODEL: &str = "M2H#V1#1";

    /// A fake logger as shipped, its state as read, and no traffic yet.
    fn connect() -> (Fake, Logger, State) {
        let (fake, logger) = Fake::connect();
        let state = State::read(&logger, None).unwrap();
        fake.clear();
        (fake, logger, state)
    }

    /// Applies what the user typed for each setting, as the CLI does, with
    /// bare temperatures in `unit`; returns the outcomes.
    fn apply_in(
        logger: &Logger,
        state: &mut State,
        typed: &[(&str, &str)],
        unit: TempUnit,
    ) -> Vec<Outcome> {
        let changes: Changes = typed
            .iter()
            .map(|(name, text)| {
                let setting = find(name).unwrap();
                (setting.name, setting.parse(text, unit).unwrap())
            })
            .collect();
        state.apply(logger, &changes, unit)
    }

    fn apply(logger: &Logger, state: &mut State, typed: &[(&str, &str)]) -> Vec<Outcome> {
        apply_in(logger, state, typed, TempUnit::Celsius)
    }

    fn assert_ok(outcomes: &[Outcome]) {
        for outcome in outcomes {
            assert!(outcome.ok, "{}: {}", outcome.setting.name, outcome.message);
        }
    }

    /// An alarm that is on, in wire units.
    fn range(low: i32, high: i32) -> Value {
        Value::Alarm(Some(Limits { low, high }))
    }

    fn parse_in(name: &str, text: &str, unit: TempUnit) -> Result<Value, String> {
        find(name)
            .unwrap()
            .parse(text, unit)
            .map_err(|error| error.to_string())
    }

    fn parse(name: &str, text: &str) -> Result<Value, String> {
        parse_in(name, text, TempUnit::Celsius)
    }

    #[test]
    fn parses_like_frigga_py() {
        assert_eq!(
            parse("interval", "10m").unwrap(),
            Value::Duration(Seconds(600))
        );
        assert!(parse("interval", "30s").is_err());
        assert!(parse("interval", "off").is_err());
        assert_eq!(parse("unit", "f").unwrap(), Value::Choice(1));
        assert_eq!(parse("button-stop", "yes").unwrap(), Value::Choice(1));
        assert_eq!(parse("button-stop", "off").unwrap(), Value::Choice(0));
        assert!(parse("unit", "yes").is_err());
        assert_eq!(parse("pdf-language", "English").unwrap(), Value::Choice(1));
        assert!(parse("display-time", "4").is_err());
        assert_eq!(
            parse("shipment-id", "a(b) ").unwrap(),
            Value::Text("a\u{ff08}b\u{ff09}".to_owned())
        );
        assert!(parse("shipment-id", &"x".repeat(41)).is_err());
        assert!(parse("shipment-note", &"x".repeat(273)).is_ok());
        assert!(parse("shipment-note", &"x".repeat(274)).is_err());
        assert!(parse("shipment-id", "\u{20ac}").is_err());
        assert!(parse("model", "x").is_err());
        for name in ["high-temp", "low-temp", "high-temp2", "low-humidity"] {
            assert!(find(name).is_none(), "{name}");
        }
    }

    #[test]
    fn parses_alarm_ranges() {
        for name in ["alarm", "alarm2", "alarm3", "humidity-alarm"] {
            for off in ["off", "OFF", " Off "] {
                assert_eq!(parse(name, off).unwrap(), Value::Alarm(None), "{name}");
            }
        }
        // (typed, low, high), bare numbers in C
        let cases = [
            ("2..8", 20, 80),
            (" 2 .. 8 ", 20, 80),
            ("0.6..5.0", 6, 50),
            ("-25..-18", -250, -180),
            ("-18.5..-2", -185, -20),
            ("35.6F..46.4F", 20, 80),
            ("35.6\u{b0}F..8C", 20, 80),
            ("0..80", 0, 800),
            ("-40..80", -400, 800),
        ];
        for (typed, low, high) in cases {
            assert_eq!(parse("alarm", typed).unwrap(), range(low, high), "{typed}");
        }
        assert_eq!(parse("alarm3", "-5..30").unwrap(), range(-50, 300));
    }

    #[test]
    fn parses_alarm_in_fahrenheit() {
        let parse = |text: &str| parse_in("alarm2", text, TempUnit::Fahrenheit);
        assert_eq!(parse("35.6..46.4").unwrap(), range(20, 80));
        assert_eq!(parse("2C..8C").unwrap(), range(20, 80));
        assert_eq!(parse("35.6..8C").unwrap(), range(20, 80));
        assert_eq!(parse("-40..176").unwrap(), range(-400, 800));
        assert_eq!(parse("off").unwrap(), Value::Alarm(None));
        // A bare 2..8 in F is below -40 C.
        assert_eq!(parse("2..8").unwrap(), range(-167, -133));
        assert_eq!(
            parse("-41..0").unwrap_err(),
            "limits must be -40 F to 176 F"
        );
        assert_eq!(
            parse("0..177").unwrap_err(),
            "limits must be -40 F to 176 F"
        );
    }

    #[test]
    fn rejects_bad_alarm_ranges() {
        let order = "low limit must be below high limit";
        let shape = "expected off or LOW..HIGH";
        let cases = [
            ("8..2", order),
            ("5..5", order),
            ("0..0", order),
            ("46.4F..8", order),
            ("8", shape),
            ("", shape),
            ("on", shape),
            ("2-8", shape),
            ("-41..0", "limits must be -40 C to 80 C"),
            ("0..80.1", "limits must be -40 C to 80 C"),
        ];
        for (typed, message) in cases {
            assert_eq!(parse("alarm", typed).unwrap_err(), message, "{typed:?}");
        }
        for typed in ["abc..8", "2..", "..8", "2..8K", "2...8"] {
            assert!(parse("alarm", typed).is_err(), "{typed:?}");
        }
    }

    #[test]
    fn parses_humidity_alarm() {
        let name = "humidity-alarm";
        assert_eq!(parse(name, "20..80").unwrap(), range(20, 80));
        assert_eq!(parse(name, " 0 .. 100 ").unwrap(), range(0, 100));
        assert_eq!(
            parse_in(name, "20..80", TempUnit::Fahrenheit).unwrap(),
            range(20, 80)
        );
        let range_error = "limits must be 0 to 100 %RH";
        let cases = [
            ("20.5..80", "expected whole numbers"),
            ("20%..80", "expected whole numbers"),
            ("-1..50", range_error),
            ("20..101", range_error),
            ("80..20", "low limit must be below high limit"),
            ("50", "expected off or LOW..HIGH"),
        ];
        for (typed, message) in cases {
            assert_eq!(parse(name, typed).unwrap_err(), message, "{typed:?}");
        }
    }

    #[test]
    fn shows_alarms() {
        let alarm = find("alarm").unwrap();
        let humidity = find("humidity-alarm").unwrap();
        let celsius = TempUnit::Celsius;
        let fahrenheit = TempUnit::Fahrenheit;
        let on = range(6, 50);
        assert_eq!(alarm.display(&on, celsius), "0.6 .. 5.0 C");
        assert_eq!(alarm.display(&on, fahrenheit), "33.1 .. 41.0 F");
        assert_eq!(alarm.edit_text(&on, celsius), "0.6..5.0");
        assert_eq!(alarm.edit_text(&on, fahrenheit), "33.1..41.0");
        assert_eq!(
            alarm.display(&range(-400, 800), fahrenheit),
            "-40.0 .. 176.0 F"
        );
        let off = Value::Alarm(None);
        for unit in [celsius, fahrenheit] {
            assert_eq!(alarm.display(&off, unit), "off");
            assert_eq!(alarm.edit_text(&off, unit), "off");
            assert_eq!(humidity.display(&off, unit), "off");
            assert_eq!(humidity.display(&range(20, 80), unit), "20 .. 80 %RH");
            assert_eq!(humidity.edit_text(&range(20, 80), unit), "20..80");
        }
    }

    #[test]
    fn alarm_edit_text_parses_back() {
        for unit in [TempUnit::Celsius, TempUnit::Fahrenheit] {
            for low in -400..800 {
                let value = range(low, low + 1);
                let text = find("alarm").unwrap().edit_text(&value, unit);
                assert_eq!(parse_in("alarm", &text, unit).unwrap(), value, "{text}");
            }
        }
    }

    #[test]
    fn reads_whole_logger() {
        let (fake, logger) = Fake::connect();
        fake.set_value("AT+GETMULTID:UNIT:", "1");
        fake.set_value("AT+GETLOWT3:", "0");
        fake.set_value("AT+GETHIGHT3:", "50");
        let state = State::read(&logger, None).unwrap();
        let info = |text: &str| Some(Value::Info(text.to_owned()));
        assert_eq!(state.get("model").cloned(), info("M2D#V1#1"));
        assert_eq!(state.get("serial").cloned(), info("M5010282"));
        assert_eq!(state.get("state").cloned(), info("2"));
        assert_eq!(state.get("expiry").cloned(), info("1798732800"));
        assert_eq!(state.get("start-mode").cloned(), info("0"));
        let expected = [
            ("interval", Value::Duration(Seconds(600))),
            ("start-delay", Value::Duration(Seconds(0))),
            ("unit", Value::Choice(1)),
            ("alarm", range(20, 80)),
            ("alarm2", Value::Alarm(None)),
            // Only both limits 0 is off.
            ("alarm3", range(0, 50)),
            ("button-stop", Value::Choice(1)),
            ("repeat-start", Value::Choice(0)),
            ("display-time", Value::Integer(15)),
            ("pdf-language", Value::Choice(1)),
            ("shipment-id", Value::Text(String::new())),
            ("shipment-note", Value::Text(String::new())),
        ];
        for (name, value) in expected {
            assert_eq!(state.get(name), Some(&value), "{name}");
        }
        let Some(Value::Clock(clock)) = state.get("timezone") else {
            panic!("no clock read");
        };
        assert_eq!(clock.offset, UtcOffset(0));
        assert_eq!(
            clock.when,
            NaiveDateTime::parse_from_str("20261218022935", "%Y%m%d%H%M%S").unwrap()
        );
        assert_eq!(state.get("humidity-alarm"), None);
        assert!(
            !fake
                .commands()
                .iter()
                .any(|command| command.contains("HUMI"))
        );
        // The logger's display unit does not change how frigga shows values.
        let alarm = find("alarm").unwrap();
        let value = state.get("alarm").unwrap();
        assert_eq!(alarm.display(value, TempUnit::Celsius), "2.0 .. 8.0 C");
        assert_eq!(alarm.display(value, TempUnit::Fahrenheit), "35.6 .. 46.4 F");
        assert_eq!(
            state.to_json(Some(&["alarm", "alarm2", "alarm3", "humidity-alarm"])),
            json!({
                "alarm": {"low": 20, "high": 80},
                "alarm2": null,
                "alarm3": {"low": 0, "high": 50},
            })
        );
    }

    #[test]
    fn reads_named_settings_with_model() {
        let (fake, logger) = Fake::connect();
        let state = State::read(&logger, Some(&["interval"])).unwrap();
        assert_eq!(fake.commands(), ["AT+GETDEVTYPE:", "AT+GETTEMPPERIOD:"]);
        assert_eq!(state.get("interval"), Some(&Value::Duration(Seconds(600))));
        assert_eq!(state.get("serial"), None);
        fake.clear();
        let state = State::read(&logger, Some(&["alarm2"])).unwrap();
        assert_eq!(
            fake.commands(),
            ["AT+GETDEVTYPE:", "AT+GETLOWT2:", "AT+GETHIGHT2:"]
        );
        assert_eq!(state.get("alarm2"), Some(&Value::Alarm(None)));
    }

    #[test]
    fn reads_humidity_alarm_on_humidity_models() {
        let (fake, logger) = Fake::connect();
        fake.set_value("AT+GETDEVTYPE:", HUMIDITY_MODEL);
        fake.reply("AT+GETLOWHUMI:", "AT+GETLOWHUMI:20;");
        fake.reply("AT+GETHIGHHUMI:", "AT+GETHIGHHUMI:80;");
        let state = State::read(&logger, Some(&["humidity-alarm"])).unwrap();
        assert_eq!(
            fake.commands(),
            ["AT+GETDEVTYPE:", "AT+GETLOWHUMI:", "AT+GETHIGHHUMI:"]
        );
        assert_eq!(state.get("humidity-alarm"), Some(&range(20, 80)));
        // One limit unanswered: the setting is not supported.
        fake.reply("AT+GETHIGHHUMI:", "");
        let state = State::read(&logger, Some(&["humidity-alarm"])).unwrap();
        assert_eq!(state.get("humidity-alarm"), None);
    }

    #[test]
    fn writes_each_setting() {
        // (setting, typed, commands sent, value read back)
        let cases: [(&str, &str, &[&str], Value); 18] = [
            (
                "interval",
                "5m",
                &["AT+SETTEMPPERIOD:300", "AT+GETTEMPPERIOD:"],
                Value::Duration(Seconds(300)),
            ),
            (
                "start-delay",
                "1h",
                &["AT+SETDSTARTTIME:3600", "AT+GETDSTARTTIME:"],
                Value::Duration(Seconds(3600)),
            ),
            (
                "unit",
                "F",
                &["AT+SETMULTID:UNIT:1", "AT+GETMULTID:UNIT:"],
                Value::Choice(1),
            ),
            // The logger does not reply to a high-temp set.
            (
                "alarm",
                "-18.5..50F",
                &[
                    "AT+SETLOWTEMP:-185",
                    "AT+SETHIGHTEMP:100",
                    "AT+GETLOWTEMP:",
                    "AT+GETHIGHTEMP:",
                ],
                range(-185, 100),
            ),
            (
                "alarm",
                "off",
                &[
                    "AT+SETLOWTEMP:0",
                    "AT+SETHIGHTEMP:0",
                    "AT+GETLOWTEMP:",
                    "AT+GETHIGHTEMP:",
                ],
                Value::Alarm(None),
            ),
            (
                "alarm2",
                "-5..30",
                &[
                    "AT+SETLOWT2:-50",
                    "AT+SETHIGHT2:300",
                    "AT+GETLOWT2:",
                    "AT+GETHIGHT2:",
                ],
                range(-50, 300),
            ),
            (
                "alarm2",
                "off",
                &[
                    "AT+SETLOWT2:0",
                    "AT+SETHIGHT2:0",
                    "AT+GETLOWT2:",
                    "AT+GETHIGHT2:",
                ],
                Value::Alarm(None),
            ),
            (
                "alarm3",
                "-40..4.5C",
                &[
                    "AT+SETLOWT3:-400",
                    "AT+SETHIGHT3:45",
                    "AT+GETLOWT3:",
                    "AT+GETHIGHT3:",
                ],
                range(-400, 45),
            ),
            (
                "alarm3",
                "0..80",
                &[
                    "AT+SETLOWT3:0",
                    "AT+SETHIGHT3:800",
                    "AT+GETLOWT3:",
                    "AT+GETHIGHT3:",
                ],
                range(0, 800),
            ),
            (
                "button-stop",
                "off",
                &["AT+KEYSTOPENABLESET:0", "AT+KEYSTOPENABLEGET:"],
                Value::Choice(0),
            ),
            (
                "repeat-start",
                "yes",
                &["AT+SETMULTID:MULTON:1", "AT+GETMULTID:MULTON:"],
                Value::Choice(1),
            ),
            (
                "display-time",
                "30",
                &["AT+SETMULTID:SLEEPTIME:30", "AT+GETMULTID:SLEEPTIME:"],
                Value::Integer(30),
            ),
            (
                "pdf-language",
                "Chinese",
                &["AT+SETPDFLAN:0", "AT+GETPDFLAN:"],
                Value::Choice(0),
            ),
            (
                "pdf-language",
                "1",
                &["AT+SETPDFLAN:1", "AT+GETPDFLAN:"],
                Value::Choice(1),
            ),
            (
                "shipment-id",
                "Box (1) \u{51b7}\u{94fe}",
                &[
                    "AT+SETMULTID:SID:Box \u{ff08}1\u{ff09} \u{51b7}\u{94fe}",
                    "AT+GETMULTID:SID:",
                ],
                Value::Text("Box \u{ff08}1\u{ff09} \u{51b7}\u{94fe}".to_owned()),
            ),
            (
                "shipment-id",
                "x",
                &["AT+SETMULTID:SID:x ", "AT+GETMULTID:SID:"],
                Value::Text("x".to_owned()),
            ),
            (
                "shipment-id",
                "",
                &["AT+SETMULTID:SID:  ", "AT+GETMULTID:SID:"],
                Value::Text(String::new()),
            ),
            (
                "repeat-start",
                "off",
                &["AT+SETMULTID:MULTON:0", "AT+GETMULTID:MULTON:"],
                Value::Choice(0),
            ),
        ];
        for (name, typed, commands, value) in cases {
            let (fake, logger, mut state) = connect();
            let outcomes = apply(&logger, &mut state, &[(name, typed)]);
            assert_ok(&outcomes);
            assert_eq!(fake.commands(), commands, "{name} {typed:?}");
            assert_eq!(state.get(name), Some(&value), "{name} {typed:?}");
        }
    }

    #[test]
    fn writes_alarm_in_fahrenheit() {
        let (fake, logger, mut state) = connect();
        let outcomes = apply_in(
            &logger,
            &mut state,
            &[("alarm", "33.1..41")],
            TempUnit::Fahrenheit,
        );
        assert_ok(&outcomes);
        assert_eq!(outcomes[0].message, "33.1 .. 41.0 F");
        assert_eq!(fake.value("AT+GETLOWTEMP:"), "6");
        assert_eq!(fake.value("AT+GETHIGHTEMP:"), "50");
        assert_eq!(state.get("alarm"), Some(&range(6, 50)));
    }

    #[test]
    fn alarm_outcome_messages() {
        let (fake, logger, mut state) = connect();
        let outcomes = apply(&logger, &mut state, &[("alarm", "off"), ("alarm2", "2..8")]);
        assert_ok(&outcomes);
        let messages: Vec<&str> = outcomes
            .iter()
            .map(|outcome| outcome.message.as_str())
            .collect();
        assert_eq!(messages, ["off", "2.0 .. 8.0 C"]);
        assert_eq!(fake.value("AT+GETLOWTEMP:"), "0");
        assert_eq!(fake.value("AT+GETHIGHTEMP:"), "0");
        assert_eq!(fake.value("AT+GETLOWT2:"), "20");
        assert_eq!(fake.value("AT+GETHIGHT2:"), "80");
    }

    #[test]
    fn writes_humidity_alarm() {
        let (fake, logger) = Fake::connect();
        fake.set_value("AT+GETDEVTYPE:", HUMIDITY_MODEL);
        fake.reply("AT+GETLOWHUMI:", "AT+GETLOWHUMI:20;");
        fake.reply("AT+GETHIGHHUMI:", "AT+GETHIGHHUMI:80;");
        fake.reply("AT+SETLOWHUMI:20", "OK");
        fake.reply("AT+SETHIGHHUMI:80", "OK");
        let mut state = State::read(&logger, Some(&["humidity-alarm"])).unwrap();
        fake.clear();
        let outcomes = apply(&logger, &mut state, &[("humidity-alarm", "20..80")]);
        assert_ok(&outcomes);
        assert_eq!(outcomes[0].message, "20 .. 80 %RH");
        assert_eq!(
            fake.commands(),
            [
                "AT+SETLOWHUMI:20",
                "AT+SETHIGHHUMI:80",
                "AT+GETLOWHUMI:",
                "AT+GETHIGHHUMI:"
            ]
        );
    }

    #[test]
    fn writes_shipment_note_across_slots() {
        let (fake, logger, mut state) = connect();
        let note = "a".repeat(38) + "\u{51b7}" + &"b".repeat(40);
        assert_ok(&apply(&logger, &mut state, &[("shipment-note", &note)]));
        let slots = [
            "a".repeat(38),
            "\u{51b7}".to_owned() + &"b".repeat(37),
            "bbb".to_owned(),
            "  ".to_owned(),
            "  ".to_owned(),
            "  ".to_owned(),
            "  ".to_owned(),
        ];
        let sets = slots
            .iter()
            .enumerate()
            .map(|(i, slot)| format!("AT+SETMULTID:SD{}:{slot}", i + 1));
        let gets = (1..=slots.len()).map(|slot| format!("AT+GETMULTID:SD{slot}:"));
        assert_eq!(fake.commands(), sets.chain(gets).collect::<Vec<_>>());
        assert_eq!(fake.value("AT+GETMULTID:SD7:"), "  ");
        assert_eq!(state.get("shipment-note"), Some(&Value::Text(note)));
    }

    #[test]
    fn writes_clock_and_zone() {
        // (typed, zone sent, offset in minutes)
        let cases = [
            ("-09:30", "-0930", -570),
            ("+05:30", "0530", 330),
            ("utc", "0000", 0),
            ("-8", "-0800", -480),
        ];
        for (typed, zone, minutes) in cases {
            let (fake, logger, mut state) = connect();
            assert_ok(&apply(&logger, &mut state, &[("timezone", typed)]));
            let commands = fake.commands();
            assert_eq!(commands[1], "AT+GETTIME:");
            let sent = commands[0].strip_prefix("AT+SETTIMEZONE:").unwrap();
            assert!(sent.ends_with(&format!("TZ:{zone}")), "{sent}");
            assert_eq!(fake.clock(), sent);
            let Some(Value::Clock(clock)) = state.get("timezone") else {
                panic!("no clock read back for {typed}");
            };
            assert_eq!(clock.offset, UtcOffset(minutes));
            let wall = Clock::parse_reply(sent, clock.read_at).unwrap();
            assert!(
                wall.drift().abs() < CLOCK_TOLERANCE_SECONDS,
                "{typed}: {}",
                wall.drift()
            );
        }
    }

    #[test]
    fn failed_writes_reported() {
        let (fake, logger, mut state) = connect();
        fake.reply("AT+SETTEMPPERIOD:300", "ERROR");
        let outcomes = apply(&logger, &mut state, &[("interval", "5m")]);
        assert!(!outcomes[0].ok);
        assert_eq!(outcomes[0].message, "AT+SETTEMPPERIOD:300 -> ERROR");
        assert_eq!(state.get("interval"), Some(&Value::Duration(Seconds(600))));
        fake.reply("AT+SETMULTID:SLEEPTIME:30", "OK");
        let outcomes = apply(&logger, &mut state, &[("display-time", "30")]);
        assert!(!outcomes[0].ok);
        assert_eq!(outcomes[0].message, "wrote 30 s but logger reports 15 s");
    }

    #[test]
    fn failed_alarm_writes_reported() {
        // A rejected low limit stops the high limit from being sent.
        let (fake, logger, mut state) = connect();
        fake.reply("AT+SETLOWTEMP:-185", "ERROR");
        let outcomes = apply(&logger, &mut state, &[("alarm", "-18.5..10")]);
        assert!(!outcomes[0].ok);
        assert_eq!(outcomes[0].message, "AT+SETLOWTEMP:-185 -> ERROR");
        assert_eq!(fake.commands(), ["AT+SETLOWTEMP:-185"]);
        assert_eq!(state.get("alarm"), Some(&range(20, 80)));

        // Only the high-temp set may be silent.
        let (fake, logger, mut state) = connect();
        fake.reply("AT+SETHIGHT2:300", "");
        let outcomes = apply(&logger, &mut state, &[("alarm2", "-5..30")]);
        assert!(!outcomes[0].ok);
        assert_eq!(outcomes[0].message, "AT+SETHIGHT2:300 -> no reply");
        assert_eq!(fake.commands(), ["AT+SETLOWT2:-50", "AT+SETHIGHT2:300"]);

        // Read-back mismatch, shown in the chosen unit.
        for (unit, message) in [
            (
                TempUnit::Celsius,
                "wrote 2.0 .. 9.0 C but logger reports 2.0 .. 8.0 C",
            ),
            (
                TempUnit::Fahrenheit,
                "wrote 35.6 .. 48.2 F but logger reports 35.6 .. 46.4 F",
            ),
        ] {
            let (fake, logger, mut state) = connect();
            fake.reply("AT+GETHIGHTEMP:", "AT+GETHIGHTEMP:80;");
            let typed = if unit == TempUnit::Celsius {
                "2..9"
            } else {
                "35.6..48.2"
            };
            let outcomes = apply_in(&logger, &mut state, &[("alarm", typed)], unit);
            assert!(!outcomes[0].ok);
            assert_eq!(outcomes[0].message, message);
            assert_eq!(state.get("alarm"), Some(&range(20, 80)));
        }
    }
}
