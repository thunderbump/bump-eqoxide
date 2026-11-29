use serde_json::Value;

/// Match credential substrings even when a producer has escaped or encoded them.
pub(super) fn contains(text: &str, secret: &str) -> bool {
    if secret.is_empty() {
        return false;
    }
    let matches = |bytes: &[u8]| {
        bytes
            .windows(secret.len())
            .any(|part| part == secret.as_bytes())
    };
    if text.contains(secret) {
        return true;
    }
    let bytes = text.as_bytes();
    let json = if bytes.contains(&b'\\') {
        let quoted = serde_json::to_string(secret).expect("a string always serializes");
        if text.contains(&quoted[1..quoted.len() - 1]) {
            return true;
        }
        Some(decode_json(bytes))
    } else {
        None
    };
    if json.as_deref().is_some_and(matches) {
        return true;
    }
    // Check both URL percent escapes and form encoding, where '+' can mean a space.
    for source in std::iter::once(bytes).chain(json.as_deref()) {
        if source.contains(&b'%') || source.contains(&b'+') {
            for form in [false, true] {
                let decoded = decode_percent(source, form);
                if matches(&decoded)
                    || (decoded.contains(&b'\\') && matches(&decode_json(&decoded)))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn hex(byte: u8) -> Option<u8> {
    (byte as char).to_digit(16).map(|n| n as u8)
}

fn decode_percent(mut bytes: &[u8], form: bool) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(bytes.len());
    while let [first, rest @ ..] = bytes {
        if let [b'%', hi, lo, tail @ ..] = bytes {
            if let (Some(hi), Some(lo)) = (hex(*hi), hex(*lo)) {
                decoded.push(hi * 16 + lo);
                bytes = tail;
                continue;
            }
        }
        decoded.push(if form && *first == b'+' { b' ' } else { *first });
        bytes = rest;
    }
    decoded
}

fn decode_json(mut bytes: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(bytes.len());
    while let [first, rest @ ..] = bytes {
        if let [b'\\', escape, ..] = bytes {
            let lengths: &[usize] = if *escape == b'u' { &[12, 6] } else { &[2] };
            let before_escape = bytes.len();
            for &length in lengths {
                if let Some(escape) = bytes.get(..length) {
                    let mut quoted = [b'"'; 14];
                    quoted[1..=length].copy_from_slice(escape);
                    if let Ok(value) = serde_json::from_slice::<String>(&quoted[..length + 2]) {
                        decoded.extend_from_slice(value.as_bytes());
                        bytes = &bytes[length..];
                        break;
                    }
                }
            }
            if bytes.len() != before_escape {
                continue;
            }
        }
        decoded.push(*first);
        bytes = rest;
    }
    decoded
}

pub(super) fn fields(
    body: &mut Value,
    secret: &impl Fn(&str) -> bool,
    username: &str,
    marker: &str,
    diagnostic: bool,
) {
    match body {
        Value::String(text) if secret(text) || (diagnostic && text == username) => {
            *text = marker.to_owned();
        }
        Value::Array(values) => values
            .iter_mut()
            .for_each(|value| fields(value, secret, username, marker, diagnostic)),
        Value::Object(object) => {
            for (mut key, mut value) in std::mem::take(object) {
                let diagnostic =
                    diagnostic || matches!(key.as_str(), "detail" | "message" | "diagnostic");
                fields(&mut value, secret, username, marker, diagnostic);
                if secret(&key) {
                    key = marker.to_owned();
                }
                object.insert(key, value);
            }
        }
        _ => {}
    }
}
