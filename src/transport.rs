use std::env;
use std::ffi::CString;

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

/// Why talking to the logger failed.
#[derive(Debug, Error)]
pub(crate) enum TransportError {
    #[error("no Frigga logger found (is it plugged in?)")]
    NotFound,
    #[error("no attached logger has path or serial {0:?}")]
    NoMatch(String),
    #[error("cannot open the logger: {0} (on Linux, install udev/70-frigga.rules)")]
    Open(HidError),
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
}

/// What a set command answers when it succeeds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SetReply {
    Ok,
    /// Firmware applies the set but may not reply at all; callers must
    /// read back to confirm.
    OkOrSilent,
}

/// An open connection to one logger's HID interface.
pub(crate) struct Logger {
    device: HidDevice,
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
        for path in &paths {
            let logger = Self::open_path(&api, path)?;
            if logger.query(SERIAL_QUERY, Encoding::Ascii)?.as_deref() == Some(wanted.as_str()) {
                return Ok(logger);
            }
        }
        Err(TransportError::NoMatch(wanted))
    }

    fn open_path(api: &HidApi, path: &CString) -> Result<Self, TransportError> {
        let device = api.open_path(path).map_err(TransportError::Open)?;
        Ok(Self { device })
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

    /// Sends a query; returns its value with the echoed command and
    /// trailing ';' removed, or None if the logger does not answer.
    pub(crate) fn query(
        &self,
        command: &str,
        encoding: Encoding,
    ) -> Result<Option<String>, TransportError> {
        let reply = self.command(command, encoding)?;
        if reply.is_empty() {
            return Ok(None);
        }
        let value = match reply.strip_prefix(command) {
            Some(rest) => rest,
            None => reply
                .split_once(':')
                .map_or(reply.as_str(), |(_, rest)| rest),
        };
        Ok(Some(
            value
                .strip_suffix(QUERY_TERMINATOR)
                .unwrap_or(value)
                .to_owned(),
        ))
    }

    /// Sends a set command; fails unless the reply is what `expected` allows.
    pub(crate) fn send(
        &self,
        command: &str,
        encoding: Encoding,
        expected: SetReply,
    ) -> Result<(), TransportError> {
        let reply = self.command(command, encoding)?;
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
