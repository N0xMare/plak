use std::collections::BTreeMap;
use std::fmt::Write as _;

/// Numbers UUIDs by first appearance across one case.
#[derive(Default)]
pub struct Canon {
    uuids: BTreeMap<String, usize>,
}

impl Canon {
    /// Rewrites every UUID and loopback authority in `text`.
    pub fn text(&mut self, text: &str) -> String {
        let text = loopback(text).replace(env!("CARGO_PKG_VERSION"), "<version>");
        let bytes = text.as_bytes();
        let mut out = String::with_capacity(text.len());
        let mut index = 0;
        while index < bytes.len() {
            if let Some(uuid) = uuid_at(bytes, index) {
                let next = self.uuids.len() + 1;
                let number = *self.uuids.entry(uuid.to_ascii_lowercase()).or_insert(next);
                let _ = write!(out, "<uuid-{number}>");
                index += 36;
            } else {
                let character = text[index..].chars().next().unwrap_or('\u{fffd}');
                out.push(character);
                index += character.len_utf8();
            }
        }
        out
    }
}

fn uuid_at(bytes: &[u8], start: usize) -> Option<&str> {
    let candidate = bytes.get(start..start + 36)?;
    if start > 0 && bytes[start - 1].is_ascii_hexdigit() {
        return None;
    }
    if bytes.get(start + 36).is_some_and(u8::is_ascii_hexdigit) {
        return None;
    }
    let shaped = candidate.iter().enumerate().all(|(offset, byte)| {
        if matches!(offset, 8 | 13 | 18 | 23) {
            *byte == b'-'
        } else {
            byte.is_ascii_hexdigit()
        }
    });
    shaped
        .then(|| std::str::from_utf8(candidate).ok())
        .flatten()
}

fn loopback(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("127.0.0.1:") {
        out.push_str(&rest[..at]);
        let after = &rest[at + "127.0.0.1:".len()..];
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        if digits == 0 {
            out.push_str("127.0.0.1:");
        } else {
            out.push_str("<loopback>");
        }
        rest = &after[digits..];
    }
    out.push_str(rest);
    out
}

/// One stream event or terminal as normalized JSON, or `None` for an event
/// the oracle does not compare.
pub fn event<T: serde::Serialize>(canon: &mut Canon, value: &T) -> Option<String> {
    let mut value = match serde_json::to_value(value) {
        Ok(value) => value,
        Err(error) => return Some(format!("<unserializable: {error}>")),
    };
    if value.get("StreamActivity").is_some() {
        return None;
    }
    normalize(&mut value);
    Some(canon.text(&value.to_string()))
}

fn normalize(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(object) => {
            object.remove("family_artifact_candidate");
            for (key, field) in object.iter_mut() {
                if key.ends_with("_ms") && field.is_number() {
                    *field = serde_json::Value::String("<ms>".to_owned());
                } else {
                    normalize(field);
                }
            }
        }
        serde_json::Value::Array(items) => items.iter_mut().for_each(normalize),
        _ => {}
    }
}
