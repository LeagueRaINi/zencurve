//! Requests, replies and the `LAST` record: parse and format.

use core::fmt;

/// Longest line either side sends or accepts, excluding the `\n`.
pub const MAX_LINE: usize = 96;
/// Longest `<host-version>` / `<fw-version>` token.
pub const MAX_VERSION_LEN: usize = 32;
/// Upper bound for both `ARM` arguments (one week). Zero is rejected too.
pub const MAX_ARM_SECONDS: u32 = 7 * 24 * 3600;

/// The PC's power state as the power-LED sense input reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Power {
    On,
    Off,
}

impl Power {
    pub const fn from_led(led_on: bool) -> Self {
        if led_on { Power::On } else { Power::Off }
    }
    pub const fn as_str(self) -> &'static str {
        match self {
            Power::On => "on",
            Power::Off => "off",
        }
    }
    fn from_token(token: &str) -> Option<Self> {
        match token {
            "on" => Some(Power::On),
            "off" => Some(Power::Off),
            _ => None,
        }
    }
}

/// When the device took an action, in whole seconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Stamp {
    /// Unix time; the device knew the wall clock from a `HELLO` carrying it.
    Unix(u64),
    /// Device uptime since its last reset (the device never learned the wall clock).
    Uptime(u64),
}

impl fmt::Display for Stamp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Stamp::Unix(s) => write!(f, "unix:{s}"),
            Stamp::Uptime(s) => write!(f, "uptime:{s}"),
        }
    }
}

impl Stamp {
    fn from_token(token: &str) -> Option<Self> {
        if let Some(s) = token.strip_prefix("unix:") {
            parse_u64(s).map(Stamp::Unix)
        } else if let Some(s) = token.strip_prefix("uptime:") {
            parse_u64(s).map(Stamp::Uptime)
        } else {
            None
        }
    }
}

/// What made the device power-cycle the PC.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Cause {
    /// Armed, and no `HB`/`HELLO`/`ARM` within the heartbeat timeout.
    HeartbeatTimeout,
    /// After a cycle, no `HELLO` within the boot grace.
    BootTimeout,
    /// The host sent `CYCLE`.
    HostRequest,
    /// The cycle limit was reached: the PC was forced off and stays off.
    GaveUp,
}

impl Cause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Cause::HeartbeatTimeout => "heartbeat-timeout",
            Cause::BootTimeout => "boot-timeout",
            Cause::HostRequest => "host-request",
            Cause::GaveUp => "gave-up",
        }
    }
    fn from_token(token: &str) -> Option<Self> {
        match token {
            "heartbeat-timeout" => Some(Cause::HeartbeatTimeout),
            "boot-timeout" => Some(Cause::BootTimeout),
            "host-request" => Some(Cause::HostRequest),
            "gave-up" => Some(Cause::GaveUp),
            _ => None,
        }
    }
    const fn code(self) -> u32 {
        match self {
            Cause::HeartbeatTimeout => 1,
            Cause::BootTimeout => 2,
            Cause::HostRequest => 3,
            Cause::GaveUp => 4,
        }
    }
    const fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Cause::HeartbeatTimeout),
            2 => Some(Cause::BootTimeout),
            3 => Some(Cause::HostRequest),
            4 => Some(Cause::GaveUp),
            _ => None,
        }
    }
}

/// How the power LED confirmed the action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// The action was still running when this record was written. Seen after an ESP reset
    /// mid-cycle (typically: the ESP lost power together with the PC).
    InProgress,
    /// Full cycle: LED went off during the hold and came back on after the press.
    PowerOnConfirmed,
    /// Full cycle: LED went off, but did not come on within the confirm window.
    PowerOnUnconfirmed,
    /// The LED stayed on through the 6 s hold: the forced power-off did not happen (or the
    /// LED sense is miswired).
    PowerOffFailed,
    /// Give-up: the PC was forced off and the LED confirms it.
    PoweredOff,
}

impl Outcome {
    pub const fn as_str(self) -> &'static str {
        match self {
            Outcome::InProgress => "in-progress",
            Outcome::PowerOnConfirmed => "power-on-confirmed",
            Outcome::PowerOnUnconfirmed => "power-on-unconfirmed",
            Outcome::PowerOffFailed => "power-off-failed",
            Outcome::PoweredOff => "powered-off",
        }
    }
    fn from_token(token: &str) -> Option<Self> {
        match token {
            "in-progress" => Some(Outcome::InProgress),
            "power-on-confirmed" => Some(Outcome::PowerOnConfirmed),
            "power-on-unconfirmed" => Some(Outcome::PowerOnUnconfirmed),
            "power-off-failed" => Some(Outcome::PowerOffFailed),
            "powered-off" => Some(Outcome::PoweredOff),
            _ => None,
        }
    }
    const fn code(self) -> u32 {
        match self {
            Outcome::InProgress => 1,
            Outcome::PowerOnConfirmed => 2,
            Outcome::PowerOnUnconfirmed => 3,
            Outcome::PowerOffFailed => 4,
            Outcome::PoweredOff => 5,
        }
    }
    const fn from_code(code: u32) -> Option<Self> {
        match code {
            1 => Some(Outcome::InProgress),
            2 => Some(Outcome::PowerOnConfirmed),
            3 => Some(Outcome::PowerOnUnconfirmed),
            4 => Some(Outcome::PowerOffFailed),
            5 => Some(Outcome::PoweredOff),
            _ => None,
        }
    }
}

/// The last power action the device took (`LAST` reply). Survives a device reset.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LastAction {
    /// When the action started.
    pub at: Stamp,
    pub cause: Cause,
    pub outcome: Outcome,
}

const LAST_MAGIC: u32 = 0x5a43_4c41; // "ZCLA"

impl LastAction {
    /// Number of words in the persisted form.
    pub const WORDS: usize = 5;

    /// Persisted form (RTC memory): magic, packed kind/cause/outcome, seconds lo/hi,
    /// checksum. Memory that was never written, or was torn by a reset mid-write, fails
    /// [`Self::from_words`].
    pub fn to_words(&self) -> [u32; Self::WORDS] {
        let (kind, secs) = match self.at {
            Stamp::Unix(s) => (1u32, s),
            Stamp::Uptime(s) => (2u32, s),
        };
        let packed = (kind << 16) | (self.cause.code() << 8) | self.outcome.code();
        // Truncation is the point: the seconds are stored as two 32-bit halves.
        let lo = (secs & 0xffff_ffff) as u32;
        let hi = (secs >> 32) as u32;
        let mut words = [LAST_MAGIC, packed, lo, hi, 0];
        words[4] = checksum(&words[..4]);
        words
    }

    pub fn from_words(words: &[u32; Self::WORDS]) -> Option<Self> {
        if words[0] != LAST_MAGIC || words[4] != checksum(&words[..4]) {
            return None;
        }
        let packed = words[1];
        let secs = (u64::from(words[3]) << 32) | u64::from(words[2]);
        let at = match packed >> 16 {
            1 => Stamp::Unix(secs),
            2 => Stamp::Uptime(secs),
            _ => return None,
        };
        Some(LastAction {
            at,
            cause: Cause::from_code((packed >> 8) & 0xff)?,
            outcome: Outcome::from_code(packed & 0xff)?,
        })
    }
}

/// FNV-1a over the words' little-endian bytes.
fn checksum(words: &[u32]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for w in words {
        for b in w.to_le_bytes() {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
    }
    h
}

/// Device-side error reply (`ERR <code>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// Unknown command word.
    Unknown,
    /// Known command, wrong arguments.
    Malformed,
    /// Line longer than [`MAX_LINE`] (or not UTF-8).
    TooLong,
    /// `ARM` argument zero or above [`MAX_ARM_SECONDS`].
    Range,
    /// `CYCLE` while a cycle is running.
    Busy,
    /// `HB` while not armed (e.g. the device reset and lost its arming): re-`ARM`.
    NotArmed,
}

impl ErrorCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            ErrorCode::Unknown => "unknown",
            ErrorCode::Malformed => "malformed",
            ErrorCode::TooLong => "too-long",
            ErrorCode::Range => "range",
            ErrorCode::Busy => "busy",
            ErrorCode::NotArmed => "not-armed",
        }
    }
    fn from_token(token: &str) -> Option<Self> {
        match token {
            "unknown" => Some(ErrorCode::Unknown),
            "malformed" => Some(ErrorCode::Malformed),
            "too-long" => Some(ErrorCode::TooLong),
            "range" => Some(ErrorCode::Range),
            "busy" => Some(ErrorCode::Busy),
            "not-armed" => Some(ErrorCode::NotArmed),
            _ => None,
        }
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Host -> device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Request<'a> {
    Hello {
        host_version: &'a str,
        unix_time: Option<u64>,
    },
    Arm {
        timeout_s: u32,
        boot_grace_s: u32,
    },
    Heartbeat {
        seq: u32,
    },
    Disarm,
    Cycle,
    Last,
}

impl<'a> Request<'a> {
    /// Parses one line (without its `\n`). The error is what the device replies.
    pub fn parse(line: &'a str) -> Result<Self, ErrorCode> {
        let mut tokens = line.split_ascii_whitespace();
        let Some(word) = tokens.next() else {
            return Err(ErrorCode::Unknown);
        };
        let request = match word {
            "HELLO" => {
                let host_version = tokens.next().filter(|v| is_version(v));
                let host_version = host_version.ok_or(ErrorCode::Malformed)?;
                let unix_time = match tokens.next() {
                    None => None,
                    Some(t) => Some(parse_u64(t).ok_or(ErrorCode::Malformed)?),
                };
                Request::Hello {
                    host_version,
                    unix_time,
                }
            }
            "ARM" => {
                let timeout_s = next_u32(&mut tokens)?;
                let boot_grace_s = next_u32(&mut tokens)?;
                if !arm_seconds_valid(timeout_s) || !arm_seconds_valid(boot_grace_s) {
                    return Err(ErrorCode::Range);
                }
                Request::Arm {
                    timeout_s,
                    boot_grace_s,
                }
            }
            "HB" => Request::Heartbeat {
                seq: next_u32(&mut tokens)?,
            },
            "DISARM" => Request::Disarm,
            "CYCLE" => Request::Cycle,
            "LAST" => Request::Last,
            _ => return Err(ErrorCode::Unknown),
        };
        match tokens.next() {
            None => Ok(request),
            Some(_) => Err(ErrorCode::Malformed),
        }
    }
}

/// Whether `s` is a valid `ARM` argument.
pub const fn arm_seconds_valid(s: u32) -> bool {
    s >= 1 && s <= MAX_ARM_SECONDS
}

impl fmt::Display for Request<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Request::Hello {
                host_version,
                unix_time: None,
            } => write!(f, "HELLO {host_version}"),
            Request::Hello {
                host_version,
                unix_time: Some(t),
            } => {
                write!(f, "HELLO {host_version} {t}")
            }
            Request::Arm {
                timeout_s,
                boot_grace_s,
            } => write!(f, "ARM {timeout_s} {boot_grace_s}"),
            Request::Heartbeat { seq } => write!(f, "HB {seq}"),
            Request::Disarm => f.write_str("DISARM"),
            Request::Cycle => f.write_str("CYCLE"),
            Request::Last => f.write_str("LAST"),
        }
    }
}

/// Device -> host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Response<'a> {
    Hello {
        fw_version: &'a str,
        power: Power,
    },
    /// `OK` (ARM, DISARM, CYCLE).
    Ok,
    /// `OK <seq>` (HB).
    Beat {
        seq: u32,
    },
    /// `LAST ...` / `LAST none`.
    Last(Option<LastAction>),
    Err(ErrorCode),
}

/// A device line that is not a valid reply (boot ROM chatter, line noise, a newer firmware).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadReply;

impl fmt::Display for BadReply {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("not a supervisor reply")
    }
}

impl<'a> Response<'a> {
    pub fn parse(line: &'a str) -> Result<Self, BadReply> {
        let mut tokens = line.split_ascii_whitespace();
        let response = match tokens.next().ok_or(BadReply)? {
            "HELLO" => {
                let fw_version = tokens.next().filter(|v| is_version(v)).ok_or(BadReply)?;
                let power = tokens.next().and_then(Power::from_token).ok_or(BadReply)?;
                Response::Hello { fw_version, power }
            }
            "OK" => match tokens.next() {
                None => Response::Ok,
                Some(seq) => Response::Beat {
                    seq: parse_u32(seq).ok_or(BadReply)?,
                },
            },
            "LAST" => match tokens.next().ok_or(BadReply)? {
                "none" => Response::Last(None),
                stamp => Response::Last(Some(LastAction {
                    at: Stamp::from_token(stamp).ok_or(BadReply)?,
                    cause: tokens.next().and_then(Cause::from_token).ok_or(BadReply)?,
                    outcome: tokens
                        .next()
                        .and_then(Outcome::from_token)
                        .ok_or(BadReply)?,
                })),
            },
            "ERR" => Response::Err(
                tokens
                    .next()
                    .and_then(ErrorCode::from_token)
                    .ok_or(BadReply)?,
            ),
            _ => return Err(BadReply),
        };
        match tokens.next() {
            None => Ok(response),
            Some(_) => Err(BadReply),
        }
    }
}

impl fmt::Display for Response<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Response::Hello { fw_version, power } => {
                write!(f, "HELLO {fw_version} {}", power.as_str())
            }
            Response::Ok => f.write_str("OK"),
            Response::Beat { seq } => write!(f, "OK {seq}"),
            Response::Last(None) => f.write_str("LAST none"),
            Response::Last(Some(a)) => {
                write!(
                    f,
                    "LAST {} {} {}",
                    a.at,
                    a.cause.as_str(),
                    a.outcome.as_str()
                )
            }
            Response::Err(code) => write!(f, "ERR {code}"),
        }
    }
}

/// A version token: 1..=MAX_VERSION_LEN printable ASCII characters, no spaces.
fn is_version(s: &str) -> bool {
    !s.is_empty() && s.len() <= MAX_VERSION_LEN && s.bytes().all(|b| b.is_ascii_graphic())
}

fn next_u32<'a>(tokens: &mut impl Iterator<Item = &'a str>) -> Result<u32, ErrorCode> {
    tokens
        .next()
        .and_then(parse_u32)
        .ok_or(ErrorCode::Malformed)
}

fn parse_u32(s: &str) -> Option<u32> {
    parse_u64(s).and_then(|v| u32::try_from(v).ok())
}

/// Decimal digits only (no sign, no whitespace), checked against overflow.
fn parse_u64(s: &str) -> Option<u64> {
    if s.is_empty() {
        return None;
    }
    s.bytes().try_fold(0u64, |acc, b| {
        if b.is_ascii_digit() {
            acc.checked_mul(10)?.checked_add(u64::from(b - b'0'))
        } else {
            None
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::string::ToString;

    const CAUSES: [Cause; 4] = [
        Cause::HeartbeatTimeout,
        Cause::BootTimeout,
        Cause::HostRequest,
        Cause::GaveUp,
    ];
    const OUTCOMES: [Outcome; 5] = [
        Outcome::InProgress,
        Outcome::PowerOnConfirmed,
        Outcome::PowerOnUnconfirmed,
        Outcome::PowerOffFailed,
        Outcome::PoweredOff,
    ];
    const CODES: [ErrorCode; 6] = [
        ErrorCode::Unknown,
        ErrorCode::Malformed,
        ErrorCode::TooLong,
        ErrorCode::Range,
        ErrorCode::Busy,
        ErrorCode::NotArmed,
    ];

    /// Exact wire text (DESIGN.md §7 plus the documented additions), parsed back.
    #[test]
    fn wire_text_is_exact_and_parses_back() {
        let requests = [
            (
                Request::Hello {
                    host_version: "zencurve/0.1.0",
                    unix_time: None,
                },
                "HELLO zencurve/0.1.0",
            ),
            (
                Request::Hello {
                    host_version: "zencurve/0.1.0",
                    unix_time: Some(1_765_700_000),
                },
                "HELLO zencurve/0.1.0 1765700000",
            ),
            (
                Request::Arm {
                    timeout_s: 180,
                    boot_grace_s: MAX_ARM_SECONDS,
                },
                "ARM 180 604800",
            ),
            (Request::Heartbeat { seq: u32::MAX }, "HB 4294967295"),
            (Request::Disarm, "DISARM"),
            (Request::Cycle, "CYCLE"),
            (Request::Last, "LAST"),
        ];
        for (request, text) in requests {
            assert_eq!(request.to_string(), text);
            assert_eq!(Request::parse(text), Ok(request), "{text}");
        }
        let at_boot = LastAction {
            at: Stamp::Uptime(12),
            cause: Cause::GaveUp,
            outcome: Outcome::PoweredOff,
        };
        let responses = [
            (
                Response::Hello {
                    fw_version: "0.1.0",
                    power: Power::On,
                },
                "HELLO 0.1.0 on",
            ),
            (
                Response::Hello {
                    fw_version: "0.1.0",
                    power: Power::Off,
                },
                "HELLO 0.1.0 off",
            ),
            (Response::Ok, "OK"),
            (Response::Beat { seq: 42 }, "OK 42"),
            (Response::Last(None), "LAST none"),
            (
                Response::Last(Some(LastAction {
                    at: Stamp::Unix(1_765_700_000),
                    cause: Cause::HeartbeatTimeout,
                    outcome: Outcome::PowerOnConfirmed,
                })),
                "LAST unix:1765700000 heartbeat-timeout power-on-confirmed",
            ),
            (
                Response::Last(Some(at_boot)),
                "LAST uptime:12 gave-up powered-off",
            ),
            (Response::Err(ErrorCode::NotArmed), "ERR not-armed"),
        ];
        for (response, text) in responses {
            assert_eq!(response.to_string(), text);
            assert_eq!(Response::parse(text), Ok(response), "{text}");
        }
        // Every token the device can send is one the host can read.
        for cause in CAUSES {
            for outcome in OUTCOMES {
                let r = Response::Last(Some(LastAction {
                    at: Stamp::Uptime(u64::MAX),
                    cause,
                    outcome,
                }));
                let text = r.to_string();
                assert!(text.len() <= MAX_LINE, "{text}");
                assert_eq!(Response::parse(&text), Ok(r), "{text}");
            }
        }
        for code in CODES {
            assert_eq!(
                Response::parse(&Response::Err(code).to_string()),
                Ok(Response::Err(code))
            );
        }
    }

    #[test]
    fn device_rejects_bad_requests_with_specific_codes() {
        let too_long_version = "HELLO ".to_string() + &"v".repeat(MAX_VERSION_LEN + 1);
        let cases = [
            ("", ErrorCode::Unknown),
            ("hb 1", ErrorCode::Unknown),
            ("REBOOT", ErrorCode::Unknown),
            ("HELLO", ErrorCode::Malformed),
            (too_long_version.as_str(), ErrorCode::Malformed),
            ("HELLO v1 notanumber", ErrorCode::Malformed),
            ("HELLO v1 1 2", ErrorCode::Malformed),
            ("ARM 10", ErrorCode::Malformed),
            ("ARM 10 -5", ErrorCode::Malformed),
            ("ARM +10 5", ErrorCode::Malformed),
            ("ARM 0 5", ErrorCode::Range),
            ("ARM 10 0", ErrorCode::Range),
            ("ARM 604801 5", ErrorCode::Range),
            ("ARM 99999999999 5", ErrorCode::Malformed),
            ("HB", ErrorCode::Malformed),
            ("HB 4294967296", ErrorCode::Malformed),
            ("HB 1 2", ErrorCode::Malformed),
            ("DISARM now", ErrorCode::Malformed),
        ];
        for (line, code) in cases {
            assert_eq!(Request::parse(line), Err(code), "{line:?}");
        }
    }

    #[test]
    fn host_rejects_noise_as_bad_reply() {
        for line in [
            "",
            "ESP-ROM:esp32s3-20210327",
            "OK x",
            "OK 1 2",
            "HELLO 0.1.0",
            "HELLO 0.1.0 maybe",
            "LAST",
            "LAST 123 heartbeat-timeout power-on-confirmed",
            "LAST unix:1 heartbeat-timeout",
            "LAST unix:1 reboot power-on-confirmed",
            "ERR",
            "ERR exploded",
        ] {
            assert_eq!(Response::parse(line), Err(BadReply), "{line:?}");
        }
    }

    /// LAST must survive a device reset intact, and never come back as garbage from blank
    /// or torn memory.
    #[test]
    fn persisted_last_action_round_trips_and_rejects_blank_or_torn_memory() {
        assert_eq!(LastAction::from_words(&[0; LastAction::WORDS]), None);
        assert_eq!(LastAction::from_words(&[u32::MAX; LastAction::WORDS]), None);
        for at in [
            Stamp::Unix(1_765_700_000),
            Stamp::Uptime(0),
            Stamp::Uptime(u64::MAX),
        ] {
            for cause in CAUSES {
                for outcome in OUTCOMES {
                    let a = LastAction { at, cause, outcome };
                    let words = a.to_words();
                    assert_eq!(LastAction::from_words(&words), Some(a));
                    for bit in 0..LastAction::WORDS * 32 {
                        let mut torn = words;
                        torn[bit / 32] ^= 1 << (bit % 32);
                        assert_eq!(LastAction::from_words(&torn), None, "{a:?} bit {bit}");
                    }
                }
            }
        }
    }
}
