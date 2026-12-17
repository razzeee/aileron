use std::io::BufRead;

use aileron_runtime_wire::MAX_ENCODED_REPLY_IMAGE;
use anyhow::{Context, Result, bail, ensure};

pub(super) const MAX_EVENT_BYTES: usize = 1024 * 1024;
const IMAGE_PREFIXES: [(&str, &str); 2] = [
    ("data:image/png;base64,", "image/png"),
    ("data:image/jpeg;base64,", "image/jpeg"),
];

pub(super) fn inline_image(url: &str) -> Option<(&'static str, &str)> {
    IMAGE_PREFIXES
        .iter()
        .find_map(|&(prefix, mime)| url.strip_prefix(prefix).map(|data| (mime, data)))
}

fn is_base64_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'=')
}

fn escaped_base64_byte(escape: &[u8]) -> Option<u8> {
    match escape {
        b"\\/" => Some(b'/'),
        [b'\\', b'u', b'0', b'0', a, b] if a.is_ascii_hexdigit() && b.is_ascii_hexdigit() => {
            u8::from_str_radix(std::str::from_utf8(&escape[4..]).ok()?, 16)
                .ok()
                .filter(|b| is_base64_byte(*b))
        }
        _ => None,
    }
}

#[derive(Default)]
struct EventBudget {
    depth: usize,
    matched: usize,
    string_start: Option<usize>,
    escaped: bool,
    key_matches: bool,
    after_colon: bool,
    type_key: bool,
    image_part: Option<bool>,
    url_seen: bool,
    candidate_bytes: usize,
    images: usize,
    event_bytes: usize,
}

impl EventBudget {
    fn starts_payload(&mut self, line: &[u8], byte: u8) -> Result<bool> {
        const PATH: &[(u8, &str)] = &[
            (b'{', "choices"),
            (b'[', ""),
            (b'{', "delta"),
            (b'{', "content"),
            (b'[', ""),
            (b'{', "image_url"),
            (b'{', "url"),
        ];
        if !line.starts_with(b"data:") || line.len() <= 5 {
            return Ok(false);
        }
        if let Some(start) = self.string_start {
            if self.escaped {
                self.escaped = false;
            } else if byte == b'\\' {
                self.escaped = true;
            } else if byte == b'"' {
                self.string_start = None;
                if self.type_key && self.after_colon {
                    self.image_part =
                        Some(serde_json::from_slice::<String>(&line[start..])? == "image_url");
                } else if !self.after_colon && self.depth == self.matched && self.depth > 0 {
                    let key = PATH[self.depth - 1].1;
                    let name = serde_json::from_slice::<String>(&line[start..])?;
                    self.key_matches = !key.is_empty() && name == key;
                    self.type_key = self.depth == PATH.len() - 1 && name == "type";
                    if self.key_matches && self.depth == PATH.len() {
                        ensure!(!self.url_seen, "duplicate reply image URL");
                        self.url_seen = true;
                    }
                }
            } else if self.after_colon
                && self.key_matches
                && self.image_part != Some(false)
                && self.matched == PATH.len()
                && self.depth == self.matched
                && matches!(byte, b',' | b'c' | b'C')
                && IMAGE_PREFIXES
                    .iter()
                    .any(|(prefix, _)| line.len() - start <= 1 + 6 * prefix.len())
            {
                let mut prefix = line[start..].to_vec();
                prefix.push(b'"');
                if serde_json::from_slice::<String>(&prefix)
                    .is_ok_and(|s| matches!(inline_image(&s), Some((_, ""))))
                {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        match byte {
            b'"' => self.string_start = Some(line.len() - 1),
            b':' => self.after_colon = true,
            b'{' | b'[' => {
                if self.depth == self.matched
                    && self.depth < PATH.len()
                    && PATH[self.depth].0 == byte
                    && (self.depth == 0
                        || PATH[self.depth - 1].0 == b'['
                        || (self.key_matches && self.after_colon))
                {
                    self.matched += 1;
                }
                self.depth += 1;
            }
            b'}' | b']' => {
                if self.depth == self.matched && self.depth == PATH.len() - 1 {
                    if self.image_part == Some(true) {
                        self.images += 1;
                    } else {
                        self.event_bytes += self.candidate_bytes;
                    }
                    self.image_part = None;
                    self.candidate_bytes = 0;
                    self.url_seen = false;
                }
                self.depth = self.depth.saturating_sub(1);
                self.matched = self.matched.min(self.depth);
            }
            _ => {}
        }
        if matches!(byte, b',' | b'{' | b'[' | b'}' | b']') {
            self.after_colon = false;
            self.key_matches = false;
            self.type_key = false;
        }
        Ok(false)
    }
}

pub(super) fn read_events(
    mut input: impl BufRead,
    mut remaining_images: usize,
    mut event: impl FnMut(&str) -> Result<()>,
) -> Result<()> {
    let mut line = Vec::new();
    let mut data = Vec::new();
    let mut payload = None;
    let mut path = EventBudget::default();
    let mut escape_start = None;
    loop {
        let available = input.fill_buf().context("read server stream")?;
        ensure!(!available.is_empty(), "server stream ended before [DONE]");
        let count = available
            .iter()
            .position(|b| *b == b'\n')
            .map_or(available.len(), |i| i + 1);
        for &byte in &available[..count] {
            ensure!(
                byte != b'\n' || path.string_start.is_none(),
                "unterminated server event string"
            );
            if payload.is_some() {
                if byte == b'"' && escape_start.is_none() {
                    payload = None;
                } else {
                    path.candidate_bytes += 1;
                    if byte == b'\\' && escape_start.is_none() {
                        escape_start = Some(line.len());
                        line.push(byte);
                        continue;
                    }
                    line.push(byte);
                    if let Some(start) = escape_start {
                        let escape: &[u8] = &line[start..];
                        if escape[1] == b'u' && escape.len() < 6 {
                            continue;
                        }
                        if let Some(decoded) = escaped_base64_byte(escape) {
                            line.truncate(start);
                            line.push(decoded);
                        } else {
                            payload = None;
                        }
                        escape_start = None;
                    } else if !is_base64_byte(byte) {
                        payload = None;
                    }
                    let Some(size) = &mut payload else {
                        path.event_bytes += std::mem::take(&mut path.candidate_bytes);
                        ensure!(
                            path.event_bytes <= MAX_EVENT_BYTES,
                            "server SSE event exceeds size limit"
                        );
                        continue;
                    };
                    *size += 1;
                    ensure!(*size <= MAX_ENCODED_REPLY_IMAGE, "oversized reply image");
                    continue;
                }
            }
            line.push(byte);
            path.event_bytes += 1;
            if remaining_images > 0
                && path.starts_payload(&line, byte)?
                && path.images < remaining_images
            {
                payload = Some(0);
            }
            ensure!(
                path.event_bytes <= MAX_EVENT_BYTES,
                "server SSE event exceeds size limit"
            );
        }
        input.consume(count);
        if line.last() != Some(&b'\n') {
            continue;
        }
        line.pop();
        if line.last() == Some(&b'\r') {
            line.pop();
        }
        if line.is_empty() {
            if !data.is_empty() {
                data.pop(); // Last SSE data-field newline.
                let text = std::str::from_utf8(&data).context("invalid UTF-8 in server event")?;
                if text == "[DONE]" {
                    return Ok(());
                }
                event(text)?;
                data.clear();
            }
            remaining_images = remaining_images.saturating_sub(path.images);
            path = EventBudget::default();
        } else if let Some(value) = line.strip_prefix(b"data:") {
            let value = value.strip_prefix(b" ").unwrap_or(value);
            data.extend_from_slice(value);
            data.push(b'\n');
        } else if line == b"data" {
            data.push(b'\n');
        } else if !line.starts_with(b":")
            && !line.starts_with(b"event:")
            && !line.starts_with(b"id:")
            && !line.starts_with(b"retry:")
        {
            bail!("unexpected field in server SSE stream");
        }
        line.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufReader;

    #[test]
    fn framing_handles_every_read_size_and_utf8_boundary() {
        let bytes = ": heartbeat\r\ndata: {\"text\":\"Grüße 🌍\"}\r\n\r\ndata: second\ndata: line\n\ndata: [DONE]\n\n".as_bytes();
        for size in 1..=bytes.len() {
            let mut events = Vec::new();
            read_events(BufReader::with_capacity(size, bytes), 0, |s| {
                events.push(s.to_owned());
                Ok(())
            })
            .unwrap();
            assert_eq!(events, ["{\"text\":\"Grüße 🌍\"}", "second\nline"]);
        }
    }

    #[test]
    fn spent_image_allowance_is_not_reset_between_events() {
        let image = |payload: &str| {
            format!(
                r#"data: {{"choices":[{{"delta":{{"content":[{{"type":"image_url","image_url":{{"url":"data:image/jpeg;base64,{payload}"}}}}]}}}}]}}"#
            )
        };
        let input = format!(
            "{}\n\n{}\n\ndata: [DONE]\n\n",
            image("/9j/"),
            image(&"a".repeat(2 * MAX_EVENT_BYTES))
        );
        let mut reader = BufReader::with_capacity(256, input.as_bytes());
        let mut events = 0;
        assert!(
            read_events(&mut reader, 1, |_| {
                events += 1;
                Ok(())
            })
            .is_err()
        );
        assert_eq!(events, 1);
        assert!(reader.get_ref().len() >= MAX_EVENT_BYTES - 256);
    }

    #[test]
    fn rejects_strings_split_across_data_lines() {
        let input = b"data: {\"unterminated\ndata: \"}\n\ndata: [DONE]\n\n";
        assert!(read_events(input.as_slice(), 8, |_| Ok(())).is_err());
    }

    #[test]
    fn text_parts_keep_their_budget_in_either_key_order() {
        let url = r#""image_url":{"url":"data:image/png;base64,iVBORw0KGgo="}"#;
        for part in [
            format!(r#""type":"text","text":"between",{url}"#),
            format!(r#"{url},"type":"text","text":"between""#),
        ] {
            let input = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":[{{{part}}}]}}}}]}}\n\ndata: [DONE]\n\n"
            );
            read_events(input.as_bytes(), 8, |_| Ok(())).unwrap();
        }
    }

    #[test]
    fn rejects_duplicate_image_urls_before_json_discards_the_first() {
        let input = r#"data: {"choices":[{"delta":{"content":[{"type":"image_url","image_url":{"url":"https://example.org","url":"data:image/png;base64,iVBORw0KGgo="}}]}}]}

data: [DONE]

"#;
        assert!(read_events(input.as_bytes(), 8, |_| Ok(())).is_err());
    }

    #[test]
    fn image_allowance_requires_an_image_part_in_either_key_order() {
        let url = format!(
            r#""image_url":{{"url":"data:image/jpeg;base64,{}"}}"#,
            "a".repeat(2 * MAX_EVENT_BYTES)
        );
        for part in [
            format!(r#""type":"text",{url}"#),
            format!(r#"{url},"type":"text""#),
        ] {
            let input = format!(
                "data: {{\"choices\":[{{\"delta\":{{\"content\":[{{{part}}}]}}}}]}}\n\ndata: [DONE]\n\n"
            );
            let mut reader = BufReader::with_capacity(256, input.as_bytes());
            assert!(read_events(&mut reader, 8, |_| Ok(())).is_err());
            if part.starts_with("\"type\"") {
                assert!(reader.get_ref().len() >= MAX_EVENT_BYTES - 256);
            }
        }
    }

    #[test]
    fn image_allowance_excludes_comments_and_text() {
        for prefix in [
            ":",
            "data: {\"content\":\"",
            "data: {\"url\":\"data:image/png;base64,",
        ] {
            let input = format!(
                "{prefix}{}\n\ndata: [DONE]\n\n",
                "a".repeat(2 * MAX_EVENT_BYTES)
            );
            let mut reader = BufReader::with_capacity(256, input.as_bytes());
            assert!(read_events(&mut reader, 8, |_| Ok(())).is_err());
            assert!(reader.get_ref().len() >= MAX_EVENT_BYTES - 256);
        }
    }

    #[test]
    fn rejects_truncation_invalid_utf8_and_oversized_events() {
        for bytes in [
            b"data: partial".to_vec(),
            b"data: \xff\n\n".to_vec(),
            vec![b'x'; MAX_EVENT_BYTES + 1],
        ] {
            assert!(read_events(BufReader::new(bytes.as_slice()), 0, |_| Ok(())).is_err());
        }
    }
}
