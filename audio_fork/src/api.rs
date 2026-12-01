//! Parses `uuid_audio_fork` arguments into a [`Command`].
//!
//! Callers pass tokens already split the way FreeSWITCH splits API commands. Rates are plain
//! integers and only `ws://` and `wss://` URLs are accepted.

use std::fmt;
use std::str::FromStr;

use tokio_tungstenite::tungstenite::http::Uri;

/// Default media bug name used when the caller does not specify one.
pub const DEFAULT_BUGNAME: &str = "audio_fork";
/// Upper bound for capture and playout sample rates because the capture buffer grows with rate.
pub const MAX_SAMPLE_RATE: u32 = 64000;

/// Validated `uuid_audio_fork` command ready to dispatch against a FreeSWITCH session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Command {
    pub session: String,
    pub action: Action,
}

/// Operation selected by the subcommand token of `uuid_audio_fork`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    Start(Start),
    Stop {
        bugname: String,
        /// Final text frame sent before closing. It is `None` when omitted or when a single
        /// argument does not look like JSON and is parsed as the bugname.
        text: Option<String>,
    },
    /// Sends one text frame, or checks that the fork exists when `text` is `None`.
    SendText {
        bugname: String,
        /// `None` when the single argument does not look like JSON and is parsed as the bugname.
        text: Option<String>,
    },
}

/// Validated configuration needed to open a WebSocket fork and attach its media bug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Start {
    pub url: WsUrl,
    pub bugname: String,
    /// First text frame sent once connected, ahead of queued `send_text` frames. It is `None`
    /// when omitted or empty.
    pub metadata: Option<String>,
    pub direction: Direction,
}

/// Audio directions enabled for a fork.
///
/// Server audio is played to the caller (write-replace) only when bidi enable, stream, and a
/// non-zero rate are all provided.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Captures call audio to the server only.
    Capture(Capture),
    /// Captures call audio to the server and plays server audio to the caller.
    Bidi(Capture, Playout),
    /// Plays server audio to the caller without capturing call audio.
    Playback(Playout),
}

impl Direction {
    pub fn capture(&self) -> Option<Capture> {
        match *self {
            Direction::Capture(capture) | Direction::Bidi(capture, _) => Some(capture),
            Direction::Playback(_) => None,
        }
    }

    pub fn playout(&self) -> Option<Playout> {
        match *self {
            Direction::Capture(_) => None,
            Direction::Bidi(_, playout) | Direction::Playback(playout) => Some(playout),
        }
    }
}

/// Capture stream mix mode and target sample rate sent to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capture {
    pub mix: Mix,
    pub rate: CaptureRate,
}

impl Capture {
    pub fn channels(&self) -> usize {
        if self.mix == Mix::Stereo { 2 } else { 1 }
    }
}

/// Validated capture sample rate: a multiple of 8000 up to [`MAX_SAMPLE_RATE`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureRate(u32);

impl CaptureRate {
    pub fn hz(self) -> u32 {
        self.0
    }
}

impl TryFrom<u32> for CaptureRate {
    type Error = String;

    fn try_from(hz: u32) -> Result<Self, String> {
        if hz == 0 || hz > MAX_SAMPLE_RATE || !hz.is_multiple_of(8000) {
            return Err(format!(
                "invalid sample rate {hz}, must be a multiple of 8000 up to {MAX_SAMPLE_RATE}"
            ));
        }
        Ok(CaptureRate(hz))
    }
}

/// Channel selection for captured call audio.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mix {
    /// Read stream only (what the caller says).
    Mono,
    /// Read and write streams mixed into one channel.
    Mixed,
    /// Read stream in channel 0 and write stream in channel 1.
    Stereo,
}

/// Playout configuration for server audio sent back to the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Playout {
    /// Sample rate of the L16 audio frames sent by the server.
    pub rate: u32,
}

/// Validated `ws://` or `wss://` URL with a non-empty host and lower-case scheme.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsUrl {
    uri: Uri,
    tls: bool,
}

impl WsUrl {
    pub fn uri(&self) -> &Uri {
        &self.uri
    }

    pub fn tls(&self) -> bool {
        self.tls
    }

    /// Returns the host without IPv6 brackets and the port (defaulting to 443 or 80).
    pub fn address(&self) -> (&str, u16) {
        let host = self.uri.host().expect("checked when parsed");
        let host = host
            .strip_prefix('[')
            .and_then(|h| h.strip_suffix(']'))
            .unwrap_or(host);
        let port = self
            .uri
            .port_u16()
            .unwrap_or(if self.tls { 443 } else { 80 });
        (host, port)
    }
}

impl FromStr for WsUrl {
    type Err = String;

    fn from_str(token: &str) -> Result<Self, String> {
        let invalid = || format!("invalid websocket url {token}");
        let uri: Uri = token.parse().map_err(|_| invalid())?;
        let scheme = uri.scheme_str().unwrap_or_default().to_ascii_lowercase();
        if !matches!(scheme.as_str(), "ws" | "wss") || uri.host().is_none_or(str::is_empty) {
            return Err(invalid());
        }
        // Lower-case the scheme because tungstenite rejects upper-case schemes like WS://.
        let mut parts = uri.into_parts();
        parts.scheme = Some(scheme.parse().unwrap());
        Ok(WsUrl {
            uri: Uri::from_parts(parts).unwrap(),
            tls: scheme == "wss",
        })
    }
}

impl fmt::Display for WsUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.uri.fmt(f)
    }
}

/// Failure returned by [`parse`], split by whether the caller should reply with usage or `-ERR`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// Malformed arguments, answered with the usage string.
    Usage(String),
    /// A subcommand this module does not support, answered with `-ERR`.
    Unsupported(String),
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ParseError::Usage(reason) => f.write_str(reason),
            ParseError::Unsupported(sub) => write!(f, "unsupported subcommand {sub}"),
        }
    }
}

/// Parses pre-split `uuid_audio_fork` tokens with FreeSWITCH's positional disambiguation rules,
/// separating usage errors from unsupported subcommands.
pub fn parse(tokens: &[String]) -> Result<Command, ParseError> {
    let usage = |reason: &str| Err(ParseError::Usage(reason.to_string()));
    let [session, sub, args @ ..] = tokens else {
        return usage("expected <uuid> <subcommand>");
    };
    let action = if sub.eq_ignore_ascii_case("start") {
        Action::Start(parse_start(args).map_err(ParseError::Usage)?)
    } else if sub.eq_ignore_ascii_case("stop") {
        let (bugname, text) = bugname_and_text(args);
        Action::Stop { bugname, text }
    } else if sub.eq_ignore_ascii_case("send_text") {
        if args.is_empty() {
            return usage("send_text needs a text");
        }
        let (bugname, text) = bugname_and_text(args);
        Action::SendText { bugname, text }
    } else {
        return Err(ParseError::Unsupported(sub.clone()));
    };
    Ok(Command {
        session: session.clone(),
        action,
    })
}

/// Disambiguates `[bugname] [text]`: a lone argument is the text if it starts like JSON.
fn bugname_and_text(args: &[String]) -> (String, Option<String>) {
    match args {
        [] => (DEFAULT_BUGNAME.to_string(), None),
        [one] if looks_like_json(one) => (DEFAULT_BUGNAME.to_string(), Some(one.clone())),
        [one] => (one.clone(), None),
        [bugname, text, ..] => (bugname.clone(), Some(text.clone())),
    }
}

fn looks_like_json(token: &str) -> bool {
    token.starts_with('{') || token.starts_with('[')
}

/// Parses `<url> <mix> <rate> [bugname] [metadata] [bidi enable] [bidi stream] [bidi rate]`.
fn parse_start(args: &[String]) -> Result<Start, String> {
    let [url, mix, rate, rest @ ..] = args else {
        return Err("start needs <url> <mix> <rate>".to_string());
    };
    let mut bugname = DEFAULT_BUGNAME.to_string();
    let mut metadata = None;
    let mut playout = None;
    let mut playback = false;
    match rest {
        [] => {}
        [one] if looks_like_json(one) => metadata = Some(one.clone()),
        [one] => bugname = one.clone(),
        // The bidi fields only take effect when all five optional arguments are present.
        [name, meta, enable, stream, bidi_rate] => {
            if !name.is_empty() {
                bugname = name.clone();
            }
            metadata = (!meta.is_empty()).then(|| meta.clone());
            let rate = parse_rate(bidi_rate, 0)?;
            playback = enable == "playback";
            if (playback || enable == "true") && stream == "true" && rate != 0 {
                playout = Some(Playout { rate });
            }
        }
        [name, meta] | [name, meta, _] | [name, meta, _, _] => {
            bugname = name.clone();
            metadata = (!meta.is_empty()).then(|| meta.clone());
        }
        _ => return Err("too many arguments for start".to_string()),
    }
    let mix = match mix.as_str() {
        "mono" => Mix::Mono,
        "mixed" => Mix::Mixed,
        "stereo" => Mix::Stereo,
        other => {
            return Err(format!(
                "invalid mix type {other}, must be mono, mixed or stereo"
            ));
        }
    };
    let rate = match rate.as_str() {
        "8k" => 8000,
        "16k" => 16000,
        other => parse_rate(other, 1)?,
    };
    let capture = Capture {
        mix,
        rate: CaptureRate::try_from(rate)?,
    };
    let direction = match playout {
        None => Direction::Capture(capture),
        Some(playout) if !playback => Direction::Bidi(capture, playout),
        // Playback captures nothing, so a mix that includes the write stream is rejected.
        Some(_) if mix != Mix::Mono => {
            return Err("playback captures nothing, its mix must be mono".to_string());
        }
        Some(playout) => Direction::Playback(playout),
    };
    Ok(Start {
        url: url.parse()?,
        bugname,
        metadata,
        direction,
    })
}

fn parse_rate(token: &str, min: u32) -> Result<u32, String> {
    token
        .parse::<u32>()
        .ok()
        .filter(|r| (min..=MAX_SAMPLE_RATE).contains(r))
        .ok_or_else(|| format!("invalid sample rate {token}, must be {min}..={MAX_SAMPLE_RATE}"))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    proptest! {
        // The rarest branches (all ten start tokens valid) come up about once in 200 cases.
        #![proptest_config(ProptestConfig::with_cases(10_000))]
        #[test]
        fn parse_follows_the_c_rules(argv in argv()) {
            let strip = |r: Result<Command, ParseError>| r.map_err(|e| match e {
                ParseError::Usage(_) => ParseError::Usage(String::new()),
                other => other,
            });
            prop_assert_eq!(strip(parse(&argv)), c_rules(&argv));
        }
    }

    #[test]
    fn schemes_are_lower_cased_for_tungstenite() {
        let argv = tokens(&["u", "start", "WSS://host/p", "mono", "8k"]);
        let Action::Start(start) = parse(&argv).unwrap().action else {
            panic!()
        };
        assert_eq!(start.url.uri().scheme_str(), Some("wss"));
        assert!(start.url.tls());
    }

    #[test]
    fn rates_are_strict_integers() {
        for rate in ["8000x", " 8000", "4294975296"] {
            let argv = tokens(&["u", "start", "ws://h/", "mono", rate]);
            assert!(matches!(parse(&argv), Err(ParseError::Usage(_))), "{rate}");
        }
    }

    #[test]
    fn extra_tokens_beyond_ten_are_rejected() {
        let argv = tokens(&[
            "u", "start", "ws://h/", "mono", "8k", "bug", "{}", "true", "true", "8000", "extra",
        ]);
        assert!(matches!(parse(&argv), Err(ParseError::Usage(_))));
    }

    /// The C module's branch structure, transcribed with argv indexing (plus the intended
    /// differences: strict rates, ws/wss only, playback only with mono), so the parser can be
    /// checked against it.
    fn c_rules(argv: &[String]) -> Result<Command, ParseError> {
        let argc = argv.len();
        let usage = || Err(ParseError::Usage(String::new()));
        if argc < 2 || (argv[1].eq_ignore_ascii_case("start") && argc < 5) {
            return usage();
        }
        let mut bugname = DEFAULT_BUGNAME.to_string();
        let json = |t: &String| t.starts_with('{') || t.starts_with('[');
        let action = if argv[1].eq_ignore_ascii_case("stop")
            || argv[1].eq_ignore_ascii_case("send_text")
        {
            let mut text = None;
            if argv[1].eq_ignore_ascii_case("send_text") && argc < 3 {
                return usage();
            }
            if argc > 3 {
                bugname = argv[2].clone();
                text = Some(argv[3].clone());
            } else if argc > 2 {
                if json(&argv[2]) {
                    text = Some(argv[2].clone());
                } else {
                    bugname = argv[2].clone();
                }
            }
            if argv[1].eq_ignore_ascii_case("stop") {
                Action::Stop { bugname, text }
            } else {
                Action::SendText { bugname, text }
            }
        } else if argv[1].eq_ignore_ascii_case("start") {
            let mut metadata = None;
            let mut playout = None;
            let mut bidi_rate = 0;
            if argc > 10 {
                return usage();
            } else if argc > 9 {
                if !argv[5].is_empty() {
                    bugname = argv[5].clone();
                }
                if !argv[6].is_empty() {
                    metadata = Some(argv[6].clone());
                }
                let playback_only = argv[7] == "playback";
                let enable = playback_only || argv[7] == "true";
                let stream = argv[8] == "true";
                let Ok(rate) = argv[9].parse::<u32>() else {
                    return usage();
                };
                bidi_rate = rate;
                if enable && stream && rate != 0 {
                    playout = Some((Playout { rate }, playback_only));
                }
            } else if argc > 6 {
                bugname = argv[5].clone();
                metadata = (!argv[6].is_empty()).then(|| argv[6].clone());
            } else if argc > 5 {
                if json(&argv[5]) {
                    metadata = Some(argv[5].clone());
                } else {
                    bugname = argv[5].clone();
                }
            }
            let mix = match argv[3].as_str() {
                "mixed" => Mix::Mixed,
                "stereo" => Mix::Stereo,
                "mono" => Mix::Mono,
                _ => return usage(),
            };
            let rate = match argv[4].as_str() {
                "16k" => 16000,
                "8k" => 8000,
                other => match other.parse::<u32>() {
                    Ok(r) => r,
                    Err(_) => return usage(),
                },
            };
            let Ok(url) = argv[2].parse::<Uri>() else {
                return usage();
            };
            let scheme = url.scheme_str().unwrap_or_default().to_ascii_lowercase();
            if !matches!(scheme.as_str(), "ws" | "wss") || url.host().is_none_or(str::is_empty) {
                return usage();
            }
            if rate == 0
                || rate > MAX_SAMPLE_RATE
                || rate % 8000 != 0
                || bidi_rate > MAX_SAMPLE_RATE
                || (playout.is_some_and(|(_, playback_only)| playback_only) && mix != Mix::Mono)
            {
                return usage();
            }
            let mut parts = url.into_parts();
            parts.scheme = Some(scheme.parse().unwrap());
            let expected_url = WsUrl {
                uri: Uri::from_parts(parts).unwrap(),
                tls: scheme == "wss",
            };
            // Built directly so a rate the parser wrongly rejects shows up as a difference.
            let capture = Capture {
                mix,
                rate: CaptureRate(rate),
            };
            let direction = match playout {
                None => Direction::Capture(capture),
                Some((playout, false)) => Direction::Bidi(capture, playout),
                Some((playout, true)) => Direction::Playback(playout),
            };
            Action::Start(Start {
                url: expected_url,
                bugname,
                metadata,
                direction,
            })
        } else {
            return Err(ParseError::Unsupported(argv[1].clone()));
        };
        Ok(Command {
            session: argv[0].clone(),
            action,
        })
    }

    /// Mostly well-formed commands of each shape so every branch comes up often, plus junk.
    fn argv() -> impl Strategy<Value = Vec<String>> {
        let start = positions(
            &[
                &["uuid"],
                &["start", "START"],
                &[
                    "ws://host/path",
                    "wss://host:8443",
                    "WS://host",
                    "http://host/",
                    "ws://",
                ],
                &["mono", "mixed", "stereo", "Mono"],
                &["8k", "16k", "8000", "24000", "64000", "72000", "0", "8000x"],
                &["bug", "", "{\"a\":1}", "[1]"],
                &["{\"a\":1}", "", "bug"],
                &["true", "playback", "false", ""],
                &["true", "false", ""],
                &["0", "8000", "16000", "72000", "x", ""],
                &["extra"],
            ],
            5..=11,
        );
        let text = &["bug", "", "{\"a\":1}", "[1]", "x"][..];
        let text = positions(
            &[
                &["uuid"],
                &["stop", "STOP", "send_text", "Send_Text"],
                text,
                text,
                text,
            ],
            2..=5,
        );
        let all = &[
            "",
            "uuid",
            "start",
            "stop",
            "send_text",
            "pause",
            "mono",
            "8k",
            "bug",
            "{}",
            "ws://h/",
            "true",
        ][..];
        let junk = positions(&[all; 11], 0..=11);
        prop_oneof![start, text, junk]
    }

    fn positions(
        vocabularies: &[&'static [&'static str]],
        lengths: std::ops::RangeInclusive<usize>,
    ) -> BoxedStrategy<Vec<String>> {
        let positions: Vec<_> = vocabularies.iter().map(|v| one_of(v)).collect();
        lengths
            .prop_flat_map(move |n| positions[..n].to_vec())
            .boxed()
    }

    fn one_of(tokens: &'static [&'static str]) -> BoxedStrategy<String> {
        prop::sample::select(tokens)
            .prop_map(str::to_string)
            .boxed()
    }

    fn tokens(s: &[&str]) -> Vec<String> {
        s.iter().map(|t| t.to_string()).collect()
    }
}
