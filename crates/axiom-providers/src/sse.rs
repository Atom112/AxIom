//! Incremental Server-Sent Events decoder that tolerates arbitrary byte splits.

use axiom_core::ProviderError;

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
}

impl SseDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, chunk: &[u8]) -> Result<Vec<SseEvent>, ProviderError> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some((frame_end, consumed)) = find_frame_boundary(&self.buf) {
            let frame: Vec<u8> = self.buf.drain(..frame_end).collect();
            // Remove the blank-line separator.
            self.buf.drain(..consumed - frame_end);
            if let Some(ev) = parse_frame(&frame)? {
                out.push(ev);
            }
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

/// Finds the first blank-line frame terminator. Returns `(frame_len, total_len)`.
fn find_frame_boundary(buf: &[u8]) -> Option<(usize, usize)> {
    let mut i = 0;
    while i < buf.len() {
        match buf[i] {
            b'\n' => {
                if i + 1 < buf.len() && buf[i + 1] == b'\n' {
                    return Some((i, i + 2));
                }
            }
            b'\r' => {
                if i + 3 < buf.len()
                    && buf[i + 1] == b'\n'
                    && buf[i + 2] == b'\r'
                    && buf[i + 3] == b'\n'
                {
                    return Some((i, i + 4));
                }
                if i + 1 < buf.len() && buf[i + 1] == b'\r' {
                    return Some((i, i + 2));
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn parse_frame(bytes: &[u8]) -> Result<Option<SseEvent>, ProviderError> {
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
