//! Server-sent events, decoded from a stream of byte chunks.

/// One event: its name (`message` unless the server names it) and data.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct Event {
    pub(super) name: String,
    pub(super) data: String,
}

/// Collects chunks and yields complete events. Chunks may end anywhere, also inside a
/// character or a line break, so only whole lines are decoded.
#[derive(Default)]
pub(super) struct Decoder {
    /// Bytes after the last line break.
    rest: Vec<u8>,
    name: Option<String>,
    data: Vec<String>,
}

impl Decoder {
    pub(super) fn push(&mut self, chunk: &[u8]) -> Vec<Event> {
        self.rest.extend_from_slice(chunk);
        let mut events = Vec::new();
        while let Some(end) = self.rest.iter().position(|b| *b == b'\n') {
            let line: Vec<u8> = self.rest.drain(..=end).collect();
            let line = String::from_utf8_lossy(&line);
            events.extend(self.line(line.trim_end_matches(['\r', '\n'])));
        }
        events
    }

    fn line(&mut self, line: &str) -> Option<Event> {
        if line.is_empty() {
            let (name, data) = (self.name.take(), std::mem::take(&mut self.data));
            return (!data.is_empty()).then(|| Event { name: name.unwrap_or_else(|| "message".into()), data: data.join("\n") });
        }
        let (field, value) = line.split_once(':').unwrap_or((line, ""));
        let value = value.strip_prefix(' ').unwrap_or(value);
        match field {
            "event" => self.name = Some(value.to_string()),
            "data" => self.data.push(value.to_string()),
            _ => {} // comments (keep-alives), ids and retry times
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(name: &str, data: &str) -> Event {
        Event { name: name.into(), data: data.into() }
    }

    #[test]
    fn decodes_events_however_the_stream_is_cut() {
        let stream =
            ": hi\n\nevent: endpoint\r\ndata: /m?s=1\r\n\r\nid: 4\ndata: {\"t\":\ndata:  \"привет 👋\"}\n\ndata: unfinished\n".as_bytes();
        let want = vec![event("endpoint", "/m?s=1"), event("message", "{\"t\":\n \"привет 👋\"}")];
        for size in [1, 2, 3, 7, stream.len()] {
            let mut d = Decoder::default();
            let got: Vec<Event> = stream.chunks(size).flat_map(|c| d.push(c)).collect();
            assert_eq!(got, want, "chunks of {size} bytes");
        }
    }
}
