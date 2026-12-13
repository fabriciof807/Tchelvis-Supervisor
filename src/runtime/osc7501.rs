use crate::model::BlockedKind;
use crate::runtime::model::{ProgramState, ProgramStatus};
use base64::engine::general_purpose::STANDARD;
use base64::Engine;

const MAX_SEQUENCE_BYTES: usize = 4096;
const MAX_MSG_BYTES: usize = 2048;
const MAX_TITLE_BYTES: usize = 192;
const MAX_APP_BYTES: usize = 32;
const PREFIX: &[u8] = b"7501;";
const PREFIX_TOTAL_BYTES: usize = 2 + PREFIX.len(); // ESC ] 7501 ;

/// Parsed event emitted by an OSC 7501 (Program Status Protocol) sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Osc7501Event {
    Clear,
    Status(ProgramStatus),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum State {
    Idle,
    Esc,
    MatchPrefix(usize),
    Payload,
    PayloadEsc,
}

/// Incremental byte-stream parser for OSC 7501 sequences:
/// `ESC ] 7501 ; <key>=<value>:<key>=<value> (ST | BEL)`.
#[derive(Debug, Clone)]
pub struct Osc7501Parser {
    state: State,
    buf: Vec<u8>,
    exceeded: bool,
}

impl Default for Osc7501Parser {
    fn default() -> Self {
        Self::new()
    }
}

impl Osc7501Parser {
    pub fn new() -> Self {
        Self {
            state: State::Idle,
            buf: Vec::new(),
            exceeded: false,
        }
    }

    fn reset(&mut self) {
        self.state = State::Idle;
        self.buf.clear();
        self.exceeded = false;
    }

    /// Feeds a chunk of bytes from the PTY stream and returns any complete, valid OSC 7501 events.
    pub fn feed(&mut self, chunk: &[u8]) -> Vec<Osc7501Event> {
        let mut events = Vec::new();
        for &b in chunk {
            match self.state {
                State::Idle => {
                    if b == 0x1b {
                        self.state = State::Esc;
                    }
                }
                State::Esc => {
                    if b == b']' {
                        self.state = State::MatchPrefix(0);
                    } else if b != 0x1b {
                        self.state = State::Idle;
                    }
                }
                State::MatchPrefix(idx) => {
                    if b == PREFIX[idx] {
                        if idx + 1 == PREFIX.len() {
                            self.buf.clear();
                            self.exceeded = false;
                            self.state = State::Payload;
                        } else {
                            self.state = State::MatchPrefix(idx + 1);
                        }
                    } else if b == 0x1b {
                        self.state = State::Esc;
                    } else {
                        self.state = State::Idle;
                    }
                }
                State::Payload => {
                    if b == 0x07 {
                        if !self.exceeded
                            && PREFIX_TOTAL_BYTES + self.buf.len() < MAX_SEQUENCE_BYTES
                        {
                            if let Some(ev) = parse_payload(&self.buf) {
                                events.push(ev);
                            }
                        }
                        self.reset();
                    } else if b == 0x1b {
                        self.state = State::PayloadEsc;
                    } else if !self.exceeded {
                        if PREFIX_TOTAL_BYTES + self.buf.len() + 2 > MAX_SEQUENCE_BYTES {
                            // Even with a 1-byte BEL terminator, +1 would be > MAX_SEQUENCE_BYTES
                            // once this byte is added (buf.len() + 1 + 1 + PREFIX_TOTAL_BYTES > 4096).
                            self.exceeded = true;
                            self.buf.clear();
                        } else {
                            self.buf.push(b);
                        }
                    }
                }
                State::PayloadEsc => {
                    if b == b'\\' {
                        if !self.exceeded
                            && PREFIX_TOTAL_BYTES + self.buf.len() + 2 <= MAX_SEQUENCE_BYTES
                        {
                            if let Some(ev) = parse_payload(&self.buf) {
                                events.push(ev);
                            }
                        }
                        self.reset();
                    } else if b == 0x07 {
                        self.reset();
                    } else if b == b']' {
                        self.buf.clear();
                        self.exceeded = false;
                        self.state = State::MatchPrefix(0);
                    } else if b == 0x1b {
                        // Stay in PayloadEsc in case the next byte is '\\'.
                    } else {
                        if !self.exceeded {
                            if PREFIX_TOTAL_BYTES + self.buf.len() + 3 > MAX_SEQUENCE_BYTES {
                                self.exceeded = true;
                                self.buf.clear();
                            } else {
                                self.buf.push(0x1b);
                                self.buf.push(b);
                            }
                        }
                        self.state = State::Payload;
                    }
                }
            }
        }
        events
    }
}

fn parse_payload(payload: &[u8]) -> Option<Osc7501Event> {
    let text = std::str::from_utf8(payload).ok()?;

    let mut is_clear = false;
    let mut state: Option<ProgramState> = None;
    let mut kind: Option<BlockedKind> = None;
    let mut msg: Option<String> = None;
    let mut app: Option<String> = None;

    for pair in text.split(':') {
        let Some((raw_key, raw_val)) = pair.split_once('=') else {
            continue;
        };
        let key = raw_key.trim();
        let val = raw_val.trim();

        match key {
            "state" => {
                let lower = val.to_ascii_lowercase();
                if lower == "clear" {
                    is_clear = true;
                } else {
                    state = match lower.as_str() {
                        "idle" => Some(ProgramState::Idle),
                        "working" => Some(ProgramState::Working),
                        "blocked" => Some(ProgramState::Blocked),
                        "done" => Some(ProgramState::Done),
                        "error" => Some(ProgramState::Error),
                        _ => return None,
                    };
                }
            }
            "kind" => {
                kind = Some(match val.to_ascii_lowercase().as_str() {
                    "permission" => BlockedKind::Permission,
                    "question" => BlockedKind::Question,
                    "auth" => BlockedKind::Auth,
                    _ => BlockedKind::Unknown,
                });
            }
            "msg" => {
                if let Ok(decoded) = STANDARD.decode(val) {
                    if decoded.len() > MAX_MSG_BYTES {
                        return None;
                    }
                    if let Ok(s) = String::from_utf8(decoded) {
                        msg = Some(s);
                    }
                }
            }
            "app" => {
                if val.len() > MAX_APP_BYTES {
                    return None;
                }
                if !val.is_empty() {
                    app = Some(val.to_string());
                }
            }
            "title" if val.len() > MAX_TITLE_BYTES => {
                return None;
            }
            _ => {}
        }
    }

    if is_clear {
        return Some(Osc7501Event::Clear);
    }

    let state = state?;
    Some(Osc7501Event::Status(ProgramStatus {
        state,
        kind,
        msg,
        app,
        since_ms: 0,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::STANDARD;

    #[test]
    fn parses_basic_states_with_st_and_bel() {
        let mut parser = Osc7501Parser::new();

        let encoded_msg = STANDARD.encode("Approve tool use?");
        let stream = format!(
            "noise\x1b]7501;state=working:app=claude\x1b\\\
             \x1b]7501;state=blocked:kind=permission:msg={encoded_msg}\x07\
             \x1b]7501;state=done\x1b\\\
             \x1b]7501;state=error\x07\
             \x1b]7501;state=clear\x1b\\"
        );

        let events = parser.feed(stream.as_bytes());
        assert_eq!(
            events,
            vec![
                Osc7501Event::Status(ProgramStatus {
                    state: ProgramState::Working,
                    kind: None,
                    msg: None,
                    app: Some("claude".to_string()),
                    since_ms: 0,
                }),
                Osc7501Event::Status(ProgramStatus {
                    state: ProgramState::Blocked,
                    kind: Some(BlockedKind::Permission),
                    msg: Some("Approve tool use?".to_string()),
                    app: None,
                    since_ms: 0,
                }),
                Osc7501Event::Status(ProgramStatus {
                    state: ProgramState::Done,
                    kind: None,
                    msg: None,
                    app: None,
                    since_ms: 0,
                }),
                Osc7501Event::Status(ProgramStatus {
                    state: ProgramState::Error,
                    kind: None,
                    msg: None,
                    app: None,
                    since_ms: 0,
                }),
                Osc7501Event::Clear,
            ]
        );
    }

    #[test]
    fn handles_chunked_sequences_including_split_escapes() {
        let mut parser = Osc7501Parser::new();
        let seq = b"\x1b]7501;state=working:app=codex\x1b\\";

        let mut events = Vec::new();
        for chunk in seq.chunks(1) {
            events.extend(parser.feed(chunk));
        }

        assert_eq!(
            events,
            vec![Osc7501Event::Status(ProgramStatus {
                state: ProgramState::Working,
                kind: None,
                msg: None,
                app: Some("codex".to_string()),
                since_ms: 0,
            })]
        );
    }

    #[test]
    fn drops_oversized_sequences_and_fields() {
        let mut parser = Osc7501Parser::new();

        // Total sequence > 4096 bytes
        let huge_payload = "a".repeat(4090);
        let huge_seq = format!("\x1b]7501;state=working:extra={huge_payload}\x07");
        assert!(parser.feed(huge_seq.as_bytes()).is_empty());

        // Decoded msg > 2048 bytes
        let big_msg = STANDARD.encode("x".repeat(2049));
        let big_msg_seq = format!("\x1b]7501;state=blocked:msg={big_msg}\x07");
        assert!(parser.feed(big_msg_seq.as_bytes()).is_empty());

        // Title > 192 bytes
        let big_title = "t".repeat(193);
        let big_title_seq = format!("\x1b]7501;state=working:title={big_title}\x07");
        assert!(parser.feed(big_title_seq.as_bytes()).is_empty());

        // App > 32 bytes
        let big_app = "a".repeat(33);
        let big_app_seq = format!("\x1b]7501;state=working:app={big_app}\x07");
        assert!(parser.feed(big_app_seq.as_bytes()).is_empty());

        // Unknown state
        assert!(parser.feed(b"\x1b]7501;state=mystery\x07").is_empty());

        // Parser remains healthy after dropped sequences
        let ok = parser.feed(b"\x1b]7501;state=idle\x07");
        assert_eq!(
            ok,
            vec![Osc7501Event::Status(ProgramStatus {
                state: ProgramState::Idle,
                kind: None,
                msg: None,
                app: None,
                since_ms: 0,
            })]
        );
    }

    #[test]
    fn handles_invalid_base64_without_panic() {
        let mut parser = Osc7501Parser::new();
        let events = parser.feed(b"\x1b]7501;state=blocked:kind=auth:msg=!!!not-base64!!!\x07");
        assert_eq!(
            events,
            vec![Osc7501Event::Status(ProgramStatus {
                state: ProgramState::Blocked,
                kind: Some(BlockedKind::Auth),
                msg: None,
                app: None,
                since_ms: 0,
            })]
        );
    }

    #[test]
    fn maps_kind_variants() {
        let mut parser = Osc7501Parser::new();
        let events = parser.feed(
            b"\x1b]7501;state=blocked:kind=question\x07\
              \x1b]7501;state=blocked:kind=custom\x07",
        );
        assert_eq!(events.len(), 2);
        match &events[0] {
            Osc7501Event::Status(st) => assert_eq!(st.kind, Some(BlockedKind::Question)),
            other => panic!("unexpected {other:?}"),
        }
        match &events[1] {
            Osc7501Event::Status(st) => assert_eq!(st.kind, Some(BlockedKind::Unknown)),
            other => panic!("unexpected {other:?}"),
        }
    }
}
