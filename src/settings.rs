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
use crate::units::Tenths;
use crate::units::UtcOffset;
use crate::units::display_epoch;

const SHIPMENT_ID_MAX_BYTES: usize = 40;
/// Shipment description is stored in slots SD1..SD7.
const NOTE_SLOTS: usize = 7;
const NOTE_SLOT_BYTES: usize = 39;
/// Clock read back after a write must be within this many seconds.
const CLOCK_TOLERANCE_SECONDS: f64 = 5.0;
/// Display unit setting value meaning Fahrenheit.
const UNIT_FAHRENHEIT: i64 = 1;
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
/// (high, low, noun) setting pairs where high must exceed low.
const LIMIT_PAIRS: [(&str, &str, &str); 2] = [
    ("high-temp", "low-temp", "temperature"),
    ("high-humidity", "low-humidity", "humidity"),
];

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
    Temperature {
        min: Tenths,
        max: Tenths,
    },
    /// One GB2312 string.
    ShipmentId,
    /// GB2312 text split across numbered slots; `get` and `set` are the
    /// command prefixes before the slot number.
    ShipmentNote,
    /// Clock and time zone, always written together.
    Clock,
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
    Temperature(Tenths),
    Text(String),
    Clock(Clock),
    /// Staged clock write: the zone to use; time comes from this computer.
    Offset(UtcOffset),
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

const fn temperature(
    name: &'static str,
    label: &'static str,
    get: &'static str,
    set: &'static str,
) -> Setting {
    setting(
        name,
        label,
        get,
        set,
        Kind::Temperature {
            min: Tenths(-400),
            max: Tenths(800),
        },
    )
}

const fn humidity(
    name: &'static str,
    label: &'static str,
    get: &'static str,
    set: &'static str,
) -> Setting {
    Setting {
        models: Models::Humidity,
        ..setting(
            name,
            label,
            get,
            set,
            Kind::Integer {
                min: 0,
                max: 100,
                unit: "%RH",
            },
        )
    }
}

/// Marks a set the firmware applies without replying OK (seen on M2D#V1#1).
const fn silent(setting: Setting) -> Setting {
    Setting {
        set_reply: SetReply::OkOrSilent,
        ..setting
    }
}

/// Every known setting, in the order shown and written.
pub(crate) static SETTINGS: [Setting; 25] = [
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
    silent(temperature(
        "high-temp",
        "High temp alarm",
        "AT+GETHIGHTEMP:",
        "AT+SETHIGHTEMP:",
    )),
    temperature(
        "low-temp",
        "Low temp alarm",
        "AT+GETLOWTEMP:",
        "AT+SETLOWTEMP:",
    ),
    temperature(
        "high-temp2",
        "High temp alarm 2",
        "AT+GETHIGHT2:",
        "AT+SETHIGHT2:",
    ),
    temperature(
        "low-temp2",
        "Low temp alarm 2",
        "AT+GETLOWT2:",
        "AT+SETLOWT2:",
    ),
    temperature(
        "high-temp3",
        "High temp alarm 3",
        "AT+GETHIGHT3:",
        "AT+SETHIGHT3:",
    ),
    temperature(
        "low-temp3",
        "Low temp alarm 3",
        "AT+GETLOWT3:",
        "AT+SETLOWT3:",
    ),
    humidity(
        "high-humidity",
        "High humidity alarm",
        "AT+GETHIGHHUMI:",
        "AT+SETHIGHHUMI:",
    ),
    humidity(
        "low-humidity",
        "Low humidity alarm",
        "AT+GETLOWHUMI:",
        "AT+SETLOWHUMI:",
    ),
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
            Kind::Temperature { .. } => {
                "degrees; bare number is C, e.g. 8, -18.5, 46.4F".to_owned()
            }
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
            Kind::Temperature { .. } => Value::Temperature(Tenths(
                value
                    .trim()
                    .parse()
                    .map_err(|_| self.unexpected(self.get, &value))?,
            )),
            Kind::ShipmentId | Kind::ShipmentNote | Kind::Clock => unreachable!("handled above"),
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
            Value::Temperature(tenths) => send(&tenths.0.to_string(), Encoding::Ascii),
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

    pub(crate) fn parse(&self, text: &str) -> Result<Value, InvalidValue> {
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
            Kind::Temperature { min, max } => {
                let tenths = Tenths::parse(text)?;
                if !(*min..=*max).contains(&tenths) {
                    return Err(InvalidValue::new(format!(
                        "must be {:.0} to {:.0} C",
                        min.celsius(),
                        max.celsius()
                    )));
                }
                Ok(Value::Temperature(tenths))
            }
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

    pub(crate) fn display(&self, value: &Value, state: &State) -> String {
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
            (Value::Temperature(tenths), _) => tenths.display(state.fahrenheit()),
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

    fn fahrenheit(&self) -> bool {
        self.get(UNIT) == Some(&Value::Choice(UNIT_FAHRENHEIT))
    }

    pub(crate) fn info_text(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Value::Info(text) => Some(text),
            _ => None,
        }
    }

    /// This state with `changes` applied, except clock writes, which do not
    /// change what is shown until written.
    pub(crate) fn merged(&self, changes: &Changes) -> Self {
        let mut merged = self.clone();
        for (name, value) in changes {
            if *name != TIMEZONE {
                merged.0.insert(name, value.clone());
            }
        }
        merged
    }

    /// Reads `names` (all settings if None), plus the model and display unit,
    /// which other settings depend on.
    pub(crate) fn read(logger: &Logger, names: Option<&[&str]>) -> Result<Self, TransportError> {
        let mut state = Self::default();
        for setting in &SETTINGS {
            let wanted = names.is_none_or(|names| names.contains(&setting.name));
            if !wanted && setting.name != MODEL && setting.name != UNIT {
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

    /// Cross-field checks the vendor app enforces.
    pub(crate) fn check_limits(&self) -> Result<(), InvalidValue> {
        let number = |name| match self.get(name) {
            Some(Value::Temperature(tenths)) => Some(i64::from(tenths.0)),
            Some(Value::Integer(n)) => Some(*n),
            _ => None,
        };
        for (high, low, noun) in LIMIT_PAIRS {
            if let (Some(high), Some(low)) = (number(high), number(low))
                && high <= low
            {
                return Err(InvalidValue::new(format!(
                    "high {noun} alarm must be above the low {noun} alarm"
                )));
            }
        }
        Ok(())
    }

    /// Writes `changes` in table order and reads each back; updates this
    /// state with what the logger now holds.
    pub(crate) fn apply(&mut self, logger: &Logger, changes: &Changes) -> Vec<Outcome> {
        let mut outcomes = Vec::new();
        for setting in &SETTINGS {
            let Some(wanted) = changes.get(setting.name) else {
                continue;
            };
            let actual = setting
                .write(logger, wanted)
                .and_then(|()| setting.read(logger));
            let outcome = match actual {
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
                        |actual| setting.display(actual, self),
                    );
                    let message = if ok {
                        shown
                    } else {
                        format!(
                            "wrote {} but logger reports {shown}",
                            setting.display(&staged_form(wanted), self)
                        )
                    };
                    Outcome {
                        setting,
                        ok,
                        message,
                    }
                }
            };
            outcomes.push(outcome);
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
        Value::Temperature(tenths) => json!(tenths.0),
        Value::Clock(clock) => json!({
            "time": clock.when.format("%Y-%m-%dT%H:%M:%S").to_string(),
            "utc_offset": clock.offset.to_string(),
        }),
        Value::Offset(offset) => json!(offset.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::Changes;
    use super::State;
    use super::Value;
    use super::find;
    use crate::units::Seconds;
    use crate::units::Tenths;

    #[test]
    fn parses_like_frigga_py() {
        let parse = |name: &str, text: &str| find(name).unwrap().parse(text);
        assert_eq!(
            parse("interval", "10m").unwrap(),
            Value::Duration(Seconds(600))
        );
        assert!(parse("interval", "30s").is_err());
        assert_eq!(parse("unit", "f").unwrap(), Value::Choice(1));
        assert_eq!(parse("button-stop", "yes").unwrap(), Value::Choice(1));
        assert!(parse("unit", "yes").is_err());
        assert_eq!(parse("pdf-language", "English").unwrap(), Value::Choice(1));
        assert_eq!(
            parse("high-temp", "86F").unwrap(),
            Value::Temperature(Tenths(300))
        );
        assert!(parse("high-temp", "100").is_err());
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
    }

    #[test]
    fn limits() {
        let changes: Changes = [
            ("high-temp", Value::Temperature(Tenths(10))),
            ("low-temp", Value::Temperature(Tenths(10))),
        ]
        .into_iter()
        .collect();
        assert!(State::default().merged(&changes).check_limits().is_err());
        let changes: Changes = [("high-temp", Value::Temperature(Tenths(11)))]
            .into_iter()
            .collect();
        let base = State::default().merged(
            &[("low-temp", Value::Temperature(Tenths(10)))]
                .into_iter()
                .collect(),
        );
        assert!(base.merged(&changes).check_limits().is_ok());
    }
}
