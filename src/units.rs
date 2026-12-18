use std::fmt;

use chrono::DateTime;
use chrono::Duration;
use chrono::Local;
use chrono::NaiveDateTime;
use chrono::Offset;
use chrono::Utc;
use thiserror::Error;

const SECONDS_PER_MINUTE: i64 = 60;
const MINUTES_PER_HOUR: i32 = 60;
const MAX_OFFSET_MINUTES: i32 = 14 * MINUTES_PER_HOUR;
const MAX_MINUTE: i32 = 59;
const TENTHS_PER_DEGREE: f64 = 10.0;
const FAHRENHEIT_PER_CELSIUS: f64 = 1.8;
const FAHRENHEIT_AT_ZERO_CELSIUS: f64 = 32.0;
const DEGREE_SIGN: char = '\u{b0}';
/// Wire format of the logger clock, wall time in its zone.
const CLOCK_FORMAT: &str = "%Y%m%d%H%M%S";
const CLOCK_DIGITS: usize = 14;
const ZONE_MARKER: &str = "TZ:";
/// Clock drift, in seconds, small enough to call "in sync".
const IN_SYNC_SECONDS: f64 = 3.0;

/// Duration suffixes and their sizes in seconds, largest first.
const DURATION_UNITS: [(char, u64); 4] = [('d', 86_400), ('h', 3_600), ('m', 60), ('s', 1)];

/// A value typed by the user that cannot be used; the message says why.
#[derive(Debug, Error)]
#[error("{0}")]
pub(crate) struct InvalidValue(pub(crate) String);

impl InvalidValue {
    pub(crate) fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

/// Length of time in whole seconds, as the logger stores durations.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Seconds(pub(crate) u32);

impl Seconds {
    /// Accepts bare seconds ("600") or unit runs ("90s", "10m", "1h30m", "2d").
    pub(crate) fn parse(text: &str) -> Result<Self, InvalidValue> {
        let expected =
            || InvalidValue::new("expected a duration such as 600, 90s, 10m, 1h30m or 2d");
        let too_long = || InvalidValue::new("duration too long");
        let text: String = text
            .trim()
            .to_lowercase()
            .chars()
            .filter(|c| *c != ' ')
            .collect();
        if !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()) {
            return text.parse().map(Self).map_err(|_| too_long());
        }
        let mut total: u64 = 0;
        let mut digits = String::new();
        let mut any_unit = false;
        for c in text.chars() {
            if c.is_ascii_digit() {
                digits.push(c);
                continue;
            }
            let size = DURATION_UNITS
                .iter()
                .find(|(unit, _)| *unit == c)
                .map(|(_, size)| *size)
                .ok_or_else(expected)?;
            if digits.is_empty() {
                return Err(expected());
            }
            let count: u64 = digits.parse().map_err(|_| too_long())?;
            total = count
                .checked_mul(size)
                .and_then(|n| total.checked_add(n))
                .ok_or_else(too_long)?;
            digits.clear();
            any_unit = true;
        }
        if !any_unit || !digits.is_empty() {
            return Err(expected());
        }
        u32::try_from(total).map(Self).map_err(|_| too_long())
    }
}

impl fmt::Display for Seconds {
    /// Compact form such as "1h30m"; zero is "0s".
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0 {
            return f.write_str("0s");
        }
        let mut rest = u64::from(self.0);
        for (unit, size) in DURATION_UNITS {
            let count = rest / size;
            rest %= size;
            if count > 0 {
                write!(f, "{count}{unit}")?;
            }
        }
        Ok(())
    }
}

/// Unit temperatures are shown in, and that a bare typed number means.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum TempUnit {
    #[default]
    Celsius,
    Fahrenheit,
}

impl TempUnit {
    pub(crate) fn symbol(self) -> &'static str {
        match self {
            Self::Celsius => "C",
            Self::Fahrenheit => "F",
        }
    }
}

/// Temperature in tenths of a degree Celsius, the logger's native unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Tenths(pub(crate) i32);

impl Tenths {
    /// A trailing C or F (optionally after a degree sign) picks the unit;
    /// a bare number is in `unit`.
    pub(crate) fn parse(text: &str, unit: TempUnit) -> Result<Self, InvalidValue> {
        let expected = || InvalidValue::new("expected a temperature such as 8, -18.5, 8C or 46.4F");
        let text = text.trim();
        let (number, fahrenheit) = match text.chars().last() {
            Some('f' | 'F') => (&text[..text.len() - 1], true),
            Some('c' | 'C') => (&text[..text.len() - 1], false),
            _ => (text, unit == TempUnit::Fahrenheit),
        };
        let number = number.trim_end();
        let number = number
            .strip_suffix(DEGREE_SIGN)
            .unwrap_or(number)
            .trim_end();
        if !is_decimal(number) {
            return Err(expected());
        }
        let degrees: f64 = number.parse().map_err(|_| expected())?;
        let celsius = if fahrenheit {
            (degrees - FAHRENHEIT_AT_ZERO_CELSIUS) / FAHRENHEIT_PER_CELSIUS
        } else {
            degrees
        };
        // Saturates on absurd input; range checks reject it.
        Ok(Self((celsius * TENTHS_PER_DEGREE).round_ties_even() as i32))
    }

    fn celsius(self) -> f64 {
        f64::from(self.0) / TENTHS_PER_DEGREE
    }

    pub(crate) fn degrees(self, unit: TempUnit) -> f64 {
        match unit {
            TempUnit::Celsius => self.celsius(),
            TempUnit::Fahrenheit => {
                self.celsius() * FAHRENHEIT_PER_CELSIUS + FAHRENHEIT_AT_ZERO_CELSIUS
            }
        }
    }

    /// Whole degrees with the unit, e.g. "-40 C".
    pub(crate) fn show(self, unit: TempUnit) -> String {
        format!("{:.0} {}", self.degrees(unit), unit.symbol())
    }
}

/// Optional sign, digits, optional fraction: what the temperature parser accepts.
fn is_decimal(text: &str) -> bool {
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    let (whole, fraction) = match unsigned.split_once('.') {
        Some((whole, fraction)) => (whole, Some(fraction)),
        None => (unsigned, None),
    };
    let all_digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    all_digits(whole) && fraction.is_none_or(all_digits)
}

/// Offset from UTC in minutes, positive east.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct UtcOffset(pub(crate) i32);

impl UtcOffset {
    pub(crate) fn local() -> Self {
        Self(Local::now().offset().fix().local_minus_utc() / SECONDS_PER_MINUTE as i32)
    }

    /// Accepts "+08:00", "-0930", "8", "utc", "z" or "local".
    pub(crate) fn parse(text: &str) -> Result<Self, InvalidValue> {
        let expected =
            || InvalidValue::new("expected a UTC offset such as +08:00, -0930, utc or local");
        let text = text.trim().to_lowercase();
        match text.as_str() {
            "local" => return Ok(Self::local()),
            "utc" | "z" => return Ok(Self(0)),
            _ => {}
        }
        let text = text.strip_prefix("utc").unwrap_or(&text);
        let (negative, digits) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let (hours, minutes) = match digits.split_once(':') {
            Some((hours, minutes)) if (1..=2).contains(&hours.len()) && minutes.len() == 2 => {
                (hours, minutes)
            }
            Some(_) => return Err(expected()),
            None => match digits.len() {
                1 | 2 => (digits, "0"),
                3 => digits.split_at(1),
                4 => digits.split_at(2),
                _ => return Err(expected()),
            },
        };
        let number = |s: &str| -> Result<i32, InvalidValue> {
            if s.bytes().all(|b| b.is_ascii_digit()) {
                s.parse().map_err(|_| expected())
            } else {
                Err(expected())
            }
        };
        let (hours, minutes) = (number(hours)?, number(minutes)?);
        let total = hours * MINUTES_PER_HOUR + minutes;
        if total > MAX_OFFSET_MINUTES || minutes > MAX_MINUTE {
            return Err(InvalidValue::new("UTC offset out of range"));
        }
        Ok(Self(if negative { -total } else { total }))
    }

    /// Zone as the logger writes it: "0800", "-0930".
    fn wire(self) -> String {
        let sign = if self.0 < 0 { "-" } else { "" };
        let minutes = self.0.abs();
        format!(
            "{sign}{:02}{:02}",
            minutes / MINUTES_PER_HOUR,
            minutes % MINUTES_PER_HOUR
        )
    }

    /// Zone as the logger reports it, which drops leading zeros: "0", "800", "-930".
    fn from_wire(negative: bool, digits: &str) -> Option<Self> {
        if !digits.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let padded = if matches!(digits.len(), 1 | 3) {
            format!("0{digits}")
        } else {
            digits.to_owned()
        };
        let padded = format!("{padded:0<4}");
        let hours: i32 = padded.get(..2)?.parse().ok()?;
        let minutes: i32 = padded.get(2..4)?.parse().ok()?;
        let total = hours * MINUTES_PER_HOUR + minutes;
        Some(Self(if negative { -total } else { total }))
    }
}

impl fmt::Display for UtcOffset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sign = if self.0 < 0 { '-' } else { '+' };
        let minutes = self.0.abs();
        write!(
            f,
            "UTC{sign}{:02}:{:02}",
            minutes / MINUTES_PER_HOUR,
            minutes % MINUTES_PER_HOUR
        )
    }
}

/// One reading of the logger's clock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Clock {
    /// Wall time in the logger's zone.
    pub(crate) when: NaiveDateTime,
    pub(crate) offset: UtcOffset,
    /// This computer's UTC time when the reply arrived.
    pub(crate) read_at: NaiveDateTime,
}

impl Clock {
    /// Parses a reply such as "20261218022935TZ:0" or "...TZ:-930",
    /// received at `read_at` (UTC).
    pub(crate) fn parse_reply(reply: &str, read_at: NaiveDateTime) -> Option<Self> {
        let marker = reply.find(ZONE_MARKER)?;
        let stamp = reply.get(marker.checked_sub(CLOCK_DIGITS)?..marker)?;
        if !stamp.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let when = NaiveDateTime::parse_from_str(stamp, CLOCK_FORMAT).ok()?;
        let zone = &reply[marker + ZONE_MARKER.len()..];
        let (negative, zone) = match zone.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, zone),
        };
        let digits: String = zone.chars().take_while(char::is_ascii_digit).collect();
        Some(Self {
            when,
            offset: UtcOffset::from_wire(negative, &digits)?,
            read_at,
        })
    }

    /// Value for a set command: this computer's time, shown in `offset`.
    pub(crate) fn wire_now(offset: UtcOffset) -> String {
        let now = Utc::now() + Duration::minutes(i64::from(offset.0));
        format!("{}{ZONE_MARKER}{}", now.format(CLOCK_FORMAT), offset.wire())
    }

    /// Seconds the logger's clock was ahead of this computer's when read.
    pub(crate) fn drift(&self) -> f64 {
        let utc = self.when - Duration::minutes(i64::from(self.offset.0));
        (utc - self.read_at).as_seconds_f64()
    }

    pub(crate) fn display(&self) -> String {
        let drift = self.drift();
        let note = if drift.abs() < IN_SYNC_SECONDS {
            "in sync".to_owned()
        } else {
            format!("{drift:+.0} s vs this computer")
        };
        format!(
            "{} {} ({note})",
            self.when.format("%Y-%m-%d %H:%M:%S"),
            self.offset
        )
    }
}

/// Formats a Unix timestamp as "YYYY-MM-DD HH:MM UTC (epoch N)".
pub(crate) fn display_epoch(value: &str) -> String {
    value
        .trim()
        .parse::<i64>()
        .ok()
        .and_then(|seconds| DateTime::from_timestamp(seconds, 0))
        .map_or_else(
            || value.to_owned(),
            |when| format!("{} UTC (epoch {value})", when.format("%Y-%m-%d %H:%M")),
        )
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDateTime;

    use super::Clock;
    use super::Seconds;
    use super::TempUnit;
    use super::Tenths;
    use super::UtcOffset;

    #[test]
    fn durations() {
        assert_eq!(Seconds::parse("600").unwrap(), Seconds(600));
        assert_eq!(Seconds::parse("10m").unwrap(), Seconds(600));
        assert_eq!(Seconds::parse(" 1H 30m ").unwrap(), Seconds(5400));
        assert_eq!(Seconds::parse("2d").unwrap(), Seconds(172_800));
        for bad in ["", "m", "10x", "10m5", "1.5h"] {
            assert!(Seconds::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(Seconds(0).to_string(), "0s");
        assert_eq!(Seconds(5400).to_string(), "1h30m");
        assert_eq!(Seconds(90_061).to_string(), "1d1h1m1s");
    }

    /// Close enough for converted degrees.
    const DEGREES_TOLERANCE: f64 = 1e-9;

    #[test]
    fn temperatures() {
        let celsius = |text| Tenths::parse(text, TempUnit::Celsius);
        assert_eq!(celsius("8").unwrap(), Tenths(80));
        assert_eq!(celsius("-18.5").unwrap(), Tenths(-185));
        assert_eq!(celsius("8C").unwrap(), Tenths(80));
        assert_eq!(celsius("8 c").unwrap(), Tenths(80));
        assert_eq!(celsius("46.4F").unwrap(), Tenths(80));
        assert_eq!(celsius("86 \u{b0}F").unwrap(), Tenths(300));
        assert_eq!(celsius("+0.25").unwrap(), Tenths(2));
        for unit in [TempUnit::Celsius, TempUnit::Fahrenheit] {
            for bad in ["", "F", "1e3", "abc", "8K", ".5", "8CF", "\u{b0}C"] {
                assert!(Tenths::parse(bad, unit).is_err(), "{bad} {unit:?}");
            }
        }
    }

    #[test]
    fn temperatures_in_fahrenheit() {
        let fahrenheit = |text| Tenths::parse(text, TempUnit::Fahrenheit);
        assert_eq!(fahrenheit("46.4").unwrap(), Tenths(80));
        assert_eq!(fahrenheit("32").unwrap(), Tenths(0));
        assert_eq!(fahrenheit("-40").unwrap(), Tenths(-400));
        assert_eq!(fahrenheit("212 \u{b0}").unwrap(), Tenths(1000));
        assert_eq!(fahrenheit("33").unwrap(), Tenths(6));
        // A suffix overrides the chosen unit.
        assert_eq!(fahrenheit("8C").unwrap(), Tenths(80));
        assert_eq!(fahrenheit("-18.5 \u{b0}C").unwrap(), Tenths(-185));
        assert_eq!(fahrenheit("46.4f").unwrap(), Tenths(80));
    }

    #[test]
    fn temperature_units() {
        assert_eq!(TempUnit::default(), TempUnit::Celsius);
        assert_eq!(TempUnit::Celsius.symbol(), "C");
        assert_eq!(TempUnit::Fahrenheit.symbol(), "F");
        // (tenths, degrees C, degrees F)
        let cases = [
            (-400, -40.0, -40.0),
            (0, 0.0, 32.0),
            (-185, -18.5, -1.3),
            (300, 30.0, 86.0),
            (1000, 100.0, 212.0),
        ];
        for (tenths, celsius, fahrenheit) in cases {
            let tenths = Tenths(tenths);
            for (unit, expected) in [
                (TempUnit::Celsius, celsius),
                (TempUnit::Fahrenheit, fahrenheit),
            ] {
                let degrees = tenths.degrees(unit);
                assert!(
                    (degrees - expected).abs() < DEGREES_TOLERANCE,
                    "{tenths:?} {unit:?}: {degrees}"
                );
            }
        }
        assert_eq!(Tenths(-400).show(TempUnit::Celsius), "-40 C");
        assert_eq!(Tenths(-400).show(TempUnit::Fahrenheit), "-40 F");
        assert_eq!(Tenths(800).show(TempUnit::Celsius), "80 C");
        assert_eq!(Tenths(800).show(TempUnit::Fahrenheit), "176 F");
    }

    #[test]
    fn offsets() {
        assert_eq!(UtcOffset::parse("+08:00").unwrap(), UtcOffset(480));
        assert_eq!(UtcOffset::parse("-0930").unwrap(), UtcOffset(-570));
        assert_eq!(UtcOffset::parse("UTC-8").unwrap(), UtcOffset(-480));
        assert_eq!(UtcOffset::parse("930").unwrap(), UtcOffset(570));
        assert_eq!(UtcOffset::parse("utc").unwrap(), UtcOffset(0));
        for bad in ["+15", "08:60", "abc", "08:0", "12345"] {
            assert!(UtcOffset::parse(bad).is_err(), "{bad}");
        }
        assert_eq!(UtcOffset(-570).to_string(), "UTC-09:30");
        assert_eq!(UtcOffset(-570).wire(), "-0930");
        assert_eq!(UtcOffset(0).wire(), "0000");
    }

    #[test]
    fn clock_replies() {
        let read_at = NaiveDateTime::parse_from_str("20261218023935", "%Y%m%d%H%M%S").unwrap();
        let parse = |reply| Clock::parse_reply(reply, read_at);
        let clock = parse("20261218022935TZ:0").unwrap();
        assert_eq!(clock.offset, UtcOffset(0));
        assert_eq!(clock.when.to_string(), "2026-12-18 02:29:35");
        assert_eq!(clock.drift(), -600.0);
        let clock = parse("AT+GETTIME:20261218103935TZ:800").unwrap();
        assert_eq!(clock.offset, UtcOffset(480));
        assert_eq!(clock.drift(), 0.0);
        assert_eq!(
            parse("20261218022935TZ:-930").unwrap().offset,
            UtcOffset(-570)
        );
        assert_eq!(
            parse("20261218022935TZ:-0930").unwrap().offset,
            UtcOffset(-570)
        );
        assert!(parse("garbage").is_none());
    }
}
