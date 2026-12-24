//! kitty drag and drop protocol (OSC 72): parsing and encoding only.
//! <https://sw.kovidgoyal.net/kitty/dnd-protocol/>
use base64::Engine;
#[cfg(feature = "use_serde")]
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Upper bound for data buffered on behalf of one pane
const MAX_DATA: usize = 64 * 1024 * 1024;
const MAX_TEXT: usize = 64 * 1024;
const CHUNK: usize = 4096;

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "use_serde", derive(Serialize, Deserialize))]
pub enum Request {
    Query,
    Accept,
    StopAccept,
    Status {
        op: u8,
        mimes: Vec<String>,
    },
    Read {
        index: u32,
    },
    ReadRemote {
        index: u32,
    },
    Finish {
        op: u8,
    },
    EnableDrag,
    DisableDrag,
    Offer {
        ops: u8,
        mimes: Vec<String>,
    },
    Present {
        index: usize,
        data: Vec<u8>,
    },
    Start,
    SourceData {
        index: usize,
        data: Vec<u8>,
    },
    SourceError {
        index: usize,
    },
    Cancel,
    TooBig,
    /// Not on the wire: the terminal was reset
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "use_serde", derive(Serialize, Deserialize))]
pub struct Command {
    /// Multiplexer id, echoed in every reply
    pub id: u32,
    pub request: Request,
}

#[derive(Debug, Clone, Copy, Default)]
struct Meta {
    t: u8,
    more: bool,
    id: u32,
    o: u8,
    x: i64,
    y: i64,
    handle: i64,
}

fn parse_meta(meta: &[u8]) -> Meta {
    let mut m = Meta {
        t: b'a',
        ..Meta::default()
    };
    for kv in meta.split(|&c| c == b':') {
        if kv.len() < 3 || kv[1] != b'=' {
            continue;
        }
        let value = &kv[2..];
        let num: i64 = std::str::from_utf8(value)
            .ok()
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        match kv[0] {
            b't' => m.t = value[0],
            b'm' => m.more = num == 1,
            b'i' => m.id = num as u32,
            b'o' => m.o = num as u8,
            b'x' => m.x = num,
            b'y' => m.y = num,
            b'Y' => m.handle = num,
            _ => {}
        }
    }
    m
}

fn decode(data: &[u8]) -> Vec<u8> {
    let engine = base64::engine::general_purpose::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::general_purpose::GeneralPurposeConfig::new()
            .with_decode_padding_mode(base64::engine::DecodePaddingMode::Indifferent),
    );
    engine.decode(data).unwrap_or_default()
}

/// Binary data in flight. base64 may be split at any byte, or each
/// chunk may be padded on its own; handle both.
#[derive(Debug, Default)]
struct Stream {
    encoded: Vec<u8>,
    data: Vec<u8>,
}

impl Stream {
    fn push(&mut self, chunk: &[u8]) {
        self.encoded.extend_from_slice(chunk);
        if chunk.ends_with(b"=") {
            self.flush();
        }
    }

    fn flush(&mut self) {
        self.data.append(&mut decode(&self.encoded));
        self.encoded.clear();
    }

    fn len(&self) -> usize {
        self.encoded.len() + self.data.len()
    }
}

/// Reassembles chunked escape codes. One per terminal.
#[derive(Debug, Default)]
pub struct Assembler {
    /// metadata of the chunk chain in progress
    head: Option<Meta>,
    text: Vec<u8>,
    streams: HashMap<(u8, i64), Stream>,
}

impl Assembler {
    pub fn push(&mut self, meta: &[u8], payload: &[u8]) -> Vec<Command> {
        let this = parse_meta(meta);
        let meta = match self.head {
            // query may interleave with a chunked transfer
            Some(head) if this.t != b'q' => Meta {
                more: this.more,
                ..head
            },
            _ => this,
        };
        if meta.t != b'q' {
            self.head = meta.more.then_some(meta);
        }
        let id = meta.id;
        let one = |request| vec![Command { id, request }];

        // Data streams end with an empty chunk
        if meta.t == b'p' || meta.t == b'e' {
            let index = if meta.t == b'p' { meta.x } else { meta.y };
            if index < 0 {
                // drag thumbnails are not supported
                return vec![];
            }
            let key = (meta.t, index);
            if payload.is_empty() && !meta.more {
                return match self.streams.remove(&key) {
                    Some(stream) => one(Self::finish_stream(key, stream)),
                    None if meta.t == b'e' => one(Self::finish_stream(key, Stream::default())),
                    None => vec![],
                };
            }
            let total: usize = self.streams.values().map(Stream::len).sum();
            if total + payload.len() > MAX_DATA {
                self.streams.clear();
                return one(Request::TooBig);
            }
            self.streams.entry(key).or_default().push(payload);
            return vec![];
        }

        if meta.t != b'q' {
            if self.text.len() + payload.len() > MAX_TEXT {
                self.text.clear();
                self.head = None;
                return one(Request::TooBig);
            }
            self.text.extend_from_slice(payload);
            if meta.more {
                return vec![];
            }
        }
        let text = if meta.t == b'q' {
            vec![]
        } else {
            std::mem::take(&mut self.text)
        };
        let mimes: Vec<String> = String::from_utf8_lossy(&text)
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let index = meta.x.max(0) as u32;

        let request = match meta.t {
            b'q' => Request::Query,
            // x=1 carries the machine id, only used for remote transfers
            b'a' if meta.x == 1 => return vec![],
            b'a' => Request::Accept,
            b'A' => Request::StopAccept,
            b'm' => Request::Status { op: meta.o, mimes },
            b'r' if meta.y != 0 || meta.handle != 0 => Request::ReadRemote { index },
            b'r' if meta.x == 0 => Request::Finish { op: meta.o },
            b'r' => Request::Read { index },
            b'o' if meta.x == 1 => Request::EnableDrag,
            b'o' if meta.x == 2 => Request::DisableDrag,
            b'o' => Request::Offer { ops: meta.o, mimes },
            b'P' if meta.x == -1 => {
                // accept data whose terminating chunk was never sent
                let mut out = vec![];
                let keys: Vec<_> = self
                    .streams
                    .keys()
                    .filter(|k| k.0 == b'p')
                    .copied()
                    .collect();
                for key in keys {
                    if let Some(stream) = self.streams.remove(&key) {
                        out.push(Command {
                            id,
                            request: Self::finish_stream(key, stream),
                        });
                    }
                }
                out.push(Command {
                    id,
                    request: Request::Start,
                });
                return out;
            }
            b'E' if meta.y == -1 => Request::Cancel,
            b'E' => Request::SourceError {
                index: meta.y.max(0) as usize,
            },
            _ => return vec![],
        };
        one(request)
    }

    fn finish_stream((t, index): (u8, i64), mut stream: Stream) -> Request {
        stream.flush();
        let index = index as usize;
        let data = stream.data;
        if t == b'p' {
            Request::Present { index, data }
        } else {
            Request::SourceData { index, data }
        }
    }
}

/// Encode one terminal to application escape code
pub fn encode(id: u32, meta: &str, payload: &str) -> String {
    let mut out = format!("\x1b]72;{meta}");
    if id != 0 {
        out.push_str(&format!(":i={id}"));
    }
    if !payload.is_empty() {
        out.push(';');
        out.push_str(payload);
    }
    out.push_str("\x1b\\");
    out
}

/// Encode binary data as chunks followed by the empty terminator
pub fn encode_data(id: u32, meta: &str, data: &[u8]) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(data);
    let mut out = String::with_capacity(encoded.len() + encoded.len() / 64 + 64);
    for chunk in encoded.as_bytes().chunks(CHUNK) {
        // base64 output is ASCII
        let chunk = std::str::from_utf8(chunk).unwrap_or("");
        out.push_str(&encode(id, &format!("{meta}:m=1"), chunk));
    }
    out.push_str(&encode(id, &format!("{meta}:m=0"), ""));
    out
}

#[cfg(test)]
mod test {
    use super::*;

    fn one(a: &mut Assembler, meta: &str, payload: &str) -> Request {
        let mut v = a.push(meta.as_bytes(), payload.as_bytes());
        assert_eq!(v.len(), 1, "{meta};{payload}");
        v.remove(0).request
    }

    #[test]
    fn chunked_text_keeps_first_metadata() {
        let mut a = Assembler::default();
        assert!(a.push(b"t=o:o=3:m=1", b"text/uri-list te").is_empty());
        assert_eq!(
            one(&mut a, "m=0", "xt/plain"),
            Request::Offer {
                ops: 3,
                mimes: vec!["text/uri-list".into(), "text/plain".into()]
            }
        );
    }

    #[test]
    fn data_stream() {
        for chunks in [["aGVsbG8gd29", "ybGQ="], ["aGVsbG8=", "IHdvcmxk"]] {
            let mut a = Assembler::default();
            for c in chunks {
                assert!(a.push(b"t=e:y=1:m=1", c.as_bytes()).is_empty());
            }
            assert_eq!(
                one(&mut a, "t=e:y=1", ""),
                Request::SourceData {
                    index: 1,
                    data: b"hello world".to_vec()
                }
            );
        }
    }

    #[test]
    fn requests() {
        let mut a = Assembler::default();
        assert_eq!(one(&mut a, "t=r:x=2", ""), Request::Read { index: 2 });
        assert_eq!(one(&mut a, "t=r:o=1", ""), Request::Finish { op: 1 });
        assert_eq!(one(&mut a, "t=E:y=-1", ""), Request::Cancel);
    }

    /// The bytes yazi emits, through the real escape parser
    #[test]
    fn yazi_present_drag() {
        use wezterm_escape_parser::{parser::Parser, Action, OperatingSystemCommand};
        let input =
            b"\x1b]72;t=p:x=0:m=1;aGVsbG8g\x1b\\\x1b]72;m=0;d29ybGQ\x1b\\\x1b]72;t=p:x=0\x1b\\";
        let mut a = Assembler::default();
        let mut out = vec![];
        for action in Parser::new().parse_as_vec(input) {
            if let Action::OperatingSystemCommand(osc) = action {
                if let OperatingSystemCommand::Unspecified(params) = *osc {
                    assert_eq!(params[0], b"72");
                    out.extend(a.push(&params[1], &params[2..].join(&b';')));
                }
            }
        }
        assert_eq!(
            out,
            vec![Command {
                id: 0,
                request: Request::Present {
                    index: 0,
                    data: b"hello world".to_vec()
                }
            }]
        );
    }

    #[test]
    fn encoding() {
        assert_eq!(encode(7, "t=E", "OK"), "\x1b]72;t=E:i=7;OK\x1b\\");
    }
}
