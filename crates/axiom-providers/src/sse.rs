//! Incremental Server-Sent Events decoder that tolerates arbitrary byte splits.

use axiom_core::ProviderError;

const MAX_FRAME_BYTES: usize = 4 * 1024 * 1024;
const UTF8_BOM: &[u8] = &[0xEF, 0xBB, 0xBF];

/// One decoded SSE frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SseEvent {
    pub event: Option<String>,
    pub data: String,
}

/// Byte-buffered SSE decoder. Call [`SseDecoder::push`] for each chunk and [`SseDecoder::finish`]
/// at EOF; a stream that ends mid-frame is a protocol error.
#[derive(Debug, Default)]
pub struct SseDecoder {
    buf: Vec<u8>,
    scan: usize,
    line_start: usize,
    seen_frame: bool,
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, ProviderError> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        let mut frame_start = 0usize;
        loop {
            let mut boundary = None;
            while self.scan < self.buf.len() {
                let term_end = match self.buf[self.scan] {
                    b'\n' => self.scan + 1,
                    b'\r' => {
                        if self.scan + 1 >= self.buf.len() {
                            // A trailing CR may be the first half of a split CRLF.
                            break;
                        }
                        if self.buf[self.scan + 1] == b'\n' {
                            self.scan + 2
                        } else {
                            self.scan + 1
                        }
                    }
                    _ => {
                        self.scan += 1;
                        continue;
                    }
                };
                if self.line_start == self.scan {
                    boundary = Some((self.scan, term_end));
                    break;
                }
                self.line_start = term_end;
                self.scan = term_end;
            }
            let Some((frame_end, consumed)) = boundary else {
                break;
            };
            let first_frame = !self.seen_frame;
            self.seen_frame = true;
            if let Some(ev) = parse_frame(&self.buf[frame_start..frame_end], first_frame)? {
                out.push(ev);
            }
            frame_start = consumed;
            self.line_start = consumed;
            self.scan = consumed;
        }
        if frame_start > 0 {
            self.buf.drain(..frame_start);
            self.line_start -= frame_start;
            self.scan -= frame_start;
        }
        if self.buf.len() > MAX_FRAME_BYTES {
            return Err(ProviderError::new("SSE frame exceeds maximum size"));
        }
        Ok(out)
    }

    /// Signals EOF. Any buffered partial frame is rejected as truncated.
    pub fn finish(&mut self) -> Result<(), ProviderError> {
        if self.buf.is_empty() || self.buf.iter().all(|b| b.is_ascii_whitespace()) {
            self.buf.clear();
            Ok(())
        } else {
            Err(ProviderError::new("truncated SSE frame"))
        }
    }

    pub fn buffered_len(&self) -> usize {
        self.buf.len()
    }
}

fn parse_frame(bytes: &[u8], first_frame: bool) -> Result<Option<SseEvent>, ProviderError> {
    let bytes = if first_frame {
        bytes.strip_prefix(UTF8_BOM).unwrap_or(bytes)
    } else {
        bytes
    };
    let text = std::str::from_utf8(bytes)
        .map_err(|_| ProviderError::new("SSE frame is not valid UTF-8"))?;
    let mut event: Option<String> = None;
    let mut data_lines: Vec<&str> = Vec::new();
    for line in split_lines(text) {
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.find(':') {
            Some(idx) => {
                let field = &line[..idx];
                let mut value = &line[idx + 1..];
                if let Some(stripped) = value.strip_prefix(' ') {
                    value = stripped;
                }
                (field, value)
            }
            None => (line, ""),
        };
        match field {
            "event" => event = Some(value.to_owned()),
            "data" => data_lines.push(value),
            "id" | "retry" => {}
            _ => {}
        }
    }
    if data_lines.is_empty() {
        return Ok(None);
    }
    Ok(Some(SseEvent {
        event,
        data: data_lines.join("\n"),
    }))
}

fn split_lines(text: &str) -> Vec<&str> {
    let bytes = text.as_bytes();
    let mut lines = Vec::new();
    let mut start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'\n' => {
                lines.push(&text[start..i]);
                i += 1;
                start = i;
            }
            b'\r' => {
                lines.push(&text[start..i]);
                if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    i += 2;
                } else {
                    i += 1;
                }
                start = i;
            }
            _ => i += 1,
        }
    }
    if start < bytes.len() {
        lines.push(&text[start..]);
    }
    lines
}
