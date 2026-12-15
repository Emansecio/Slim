//! Heuristic credential redaction shared by the durable journal (CLI) and the
//! compaction fingerprint, which must hash the bytes the journal records.

use std::borrow::Cow;

pub(crate) const SENSITIVE_HEADER_NAMES: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "x-goog-api-key",
    "cookie",
    "set-cookie",
    "x-auth-token",
    "x-amz-security-token",
];

const MAX_ESCAPED_SENSITIVE_KEY_BYTES: usize = 21 * 6 + 2;
const MAX_NESTED_JSON_DEPTH: usize = 8;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HeaderKeyKind {
    Quoted,
    Unquoted,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SensitiveColonMatch {
    match_start: usize,
    kind: HeaderKeyKind,
}

fn match_quoted_sensitive_key(text: &str, name_end: usize, colon: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    if name_end < 2 || bytes[name_end - 1] != b'"' {
        return None;
    }
    let search_start = name_end.saturating_sub(MAX_ESCAPED_SENSITIVE_KEY_BYTES);
    let inner = &bytes[..name_end - 1];
    let has_backslash = inner[search_start..].contains(&b'\\');
    if !has_backslash {
        let open_rel = inner[search_start..].iter().rposition(|&b| b == b'"')?;
        let open = search_start + open_rel;
        let candidate = &inner[open + 1..];
        if SENSITIVE_HEADER_NAMES
            .iter()
            .any(|name| candidate.eq_ignore_ascii_case(name.as_bytes()))
        {
            return Some(open);
        }
        return None;
    }
    let mut pos = search_start;
    while pos < name_end - 1 {
        if !text.is_char_boundary(pos) {
            pos += 1;
            continue;
        }
        let Some(open_rel) = text[pos..name_end].find('"') else {
            break;
        };
        let open = pos + open_rel;
        if open >= name_end - 1 {
            break;
        }
        let mut parser =
            serde_json::Deserializer::from_str(&text[open..colon]).into_iter::<String>();
        if let Some(Ok(key)) = parser.next() {
            if open + parser.byte_offset() == name_end
                && SENSITIVE_HEADER_NAMES
                    .iter()
                    .any(|name| key.eq_ignore_ascii_case(name))
            {
                return Some(open);
            }
        }
        pos = open + 1;
    }
    None
}

fn match_unquoted_sensitive_key(bytes: &[u8], stem_end: usize) -> Option<usize> {
    for name in SENSITIVE_HEADER_NAMES {
        let len = name.len();
        if stem_end < len || !bytes[stem_end - len..stem_end].eq_ignore_ascii_case(name.as_bytes())
        {
            continue;
        }
        let at = stem_end - len;
        if at == 0 || (!bytes[at - 1].is_ascii_alphanumeric() && bytes[at - 1] != b'-') {
            return Some(at);
        }
    }
    None
}

fn sensitive_header_at_colon(text: &str, colon: usize) -> Option<SensitiveColonMatch> {
    let bytes = text.as_bytes();
    let name_end = bytes[..colon]
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |idx| idx + 1);
    if name_end == 0 {
        return None;
    }
    if bytes[name_end - 1] == b'"' {
        return match_quoted_sensitive_key(text, name_end, colon).map(|match_start| {
            SensitiveColonMatch {
                match_start,
                kind: HeaderKeyKind::Quoted,
            }
        });
    }
    match_unquoted_sensitive_key(bytes, name_end).map(|match_start| SensitiveColonMatch {
        match_start,
        kind: HeaderKeyKind::Unquoted,
    })
}

/// Streaming job output treats a credential field conservatively through end of line.
/// Unlike the JSON formatter this also recognizes an incomplete quoted key/value.
pub(crate) fn job_credential_value_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    if !bytes.contains(&b':') {
        return None;
    }
    let mut from = 0;
    while let Some(rel) = bytes[from..].iter().position(|&b| b == b':') {
        let colon = from + rel;
        from = colon + 1;
        let name_end = bytes[..colon]
            .iter()
            .rposition(|b| !b.is_ascii_whitespace())
            .map_or(0, |idx| idx + 1);
        if name_end == 0 {
            continue;
        }
        // Check JSON quoted key ending at `name_end` first because it matches `colon + 1`.
        if bytes[name_end - 1] == b'"'
            && match_quoted_sensitive_key(text, name_end, colon).is_some()
        {
            return Some(colon + 1);
        }
        let stem_end = if bytes[name_end - 1] == b'"' {
            name_end - 1
        } else {
            name_end
        };
        if match_unquoted_sensitive_key(bytes, stem_end).is_some() {
            let mut end = colon + 1;
            while bytes
                .get(end)
                .is_some_and(|b| b.is_ascii_whitespace() && *b != b'\n' && *b != b'\r')
            {
                end += 1;
            }
            return Some(end);
        }
    }
    None
}

pub(crate) fn job_pending_key_start(text: &str) -> Option<usize> {
    // Only inspect the trailing window wide enough to hold a split quoted header name.
    let mut start = text.len().saturating_sub(MAX_ESCAPED_SENSITIVE_KEY_BYTES);
    while start > 0 && !text.is_char_boundary(start) {
        start -= 1;
    }
    let tail = &text[start..];
    if let Some(trimmed_end) = tail.bytes().rposition(|b| !b.is_ascii_whitespace()) {
        if tail.as_bytes()[trimmed_end] == b'"' {
            let mut pos = start;
            let abs_end = start + trimmed_end + 1;
            while pos < abs_end - 1 {
                if !text.is_char_boundary(pos) {
                    pos += 1;
                    continue;
                }
                let Some(open_rel) = text[pos..abs_end].find('"') else {
                    break;
                };
                let open = pos + open_rel;
                if open >= abs_end - 1 {
                    break;
                }
                let mut parser =
                    serde_json::Deserializer::from_str(&text[open..abs_end]).into_iter::<String>();
                if let Some(Ok(key)) = parser.next() {
                    if open + parser.byte_offset() == abs_end
                        && SENSITIVE_HEADER_NAMES
                            .iter()
                            .any(|name| key.eq_ignore_ascii_case(name))
                    {
                        return Some(open);
                    }
                }
                pos = open + 1;
            }
        }
    }
    let mut from = 0;
    while let Some(relative) = tail[from..].find('"') {
        let rel_at = from + relative;
        let abs_at = start + rel_at;
        let mut parser = serde_json::Deserializer::from_str(&text[abs_at..]).into_iter::<String>();
        match parser.next() {
            Some(Ok(_key)) => {
                from = rel_at + 1;
            }
            Some(Err(error)) if error.is_eof() => return Some(abs_at),
            _ => from = rel_at + 1,
        }
    }
    None
}

/// Redacts credential-bearing HTTP header values (`Authorization:`,
/// `Cookie:`, ...) and the same-named JSON fields. Input that parses as JSON is
/// re-serialized compactly; anything else is redacted line by line. Idempotent.
pub fn redact_credentials(input: &str) -> String {
    redact_credentials_cow(input).into_owned()
}

/// [`redact_credentials`] that borrows `input` when redaction leaves it
/// unchanged, which is the common case for text that is not JSON: only a text
/// that parses as JSON is always rebuilt (its compact form differs).
pub fn redact_credentials_cow(input: &str) -> Cow<'_, str> {
    if may_start_json(input) {
        if let Ok(mut value) = serde_json::from_str::<serde_json::Value>(input) {
            redact_json_value(&mut value);
            if let Ok(redacted) = serde_json::to_string(&value) {
                return Cow::Owned(redacted);
            }
        }
    }
    redact_non_json_cow(input)
}

fn redact_non_json_cow(input: &str) -> Cow<'_, str> {
    let after_pem = redact_pem_blocks_cow(input);
    let after_headers = if may_hold_sensitive_header(&after_pem) {
        redact_header_lines_cow(&after_pem)
    } else {
        after_pem
    };
    let after_patterns = redact_inline_patterns_cow(&after_headers);
    match after_patterns {
        Cow::Owned(owned) => Cow::Owned(owned),
        Cow::Borrowed(_) => match after_headers {
            Cow::Owned(owned) => Cow::Owned(owned),
            Cow::Borrowed(_) => Cow::Borrowed(input),
        },
    }
}

/// Whether the first non-whitespace byte can start a JSON value; any other
/// text cannot parse as JSON, so the parse is skipped.
fn may_start_json(input: &str) -> bool {
    input
        .bytes()
        .find(|byte| !byte.is_ascii_whitespace())
        .is_some_and(|byte| {
            matches!(byte, b'{' | b'[' | b'"' | b'-' | b't' | b'f' | b'n') || byte.is_ascii_digit()
        })
}

/// A cheap superset test for [`redact_header_line`]: some sensitive header
/// name ends right before optional whitespace and a colon. A text that fails
/// it is unchanged by the line pass.
fn may_hold_sensitive_header(input: &str) -> bool {
    let bytes = input.as_bytes();
    let mut from = 0;
    while let Some(offset) = bytes[from..].iter().position(|&byte| byte == b':') {
        let colon = from + offset;
        if sensitive_header_at_colon(input, colon).is_some() {
            return true;
        }
        from = colon + 1;
    }
    false
}

fn redact_json_value(value: &mut serde_json::Value) {
    redact_json_value_depth(value, 0);
}

fn redact_json_value_depth(value: &mut serde_json::Value, depth: usize) -> bool {
    match value {
        serde_json::Value::Object(object) => {
            let mut changed = false;
            for (name, value) in object {
                if SENSITIVE_HEADER_NAMES
                    .iter()
                    .any(|sensitive| name.eq_ignore_ascii_case(sensitive))
                {
                    if !matches!(value, serde_json::Value::String(existing) if existing == "[REDACTED]")
                    {
                        *value = serde_json::Value::String("[REDACTED]".into());
                        changed = true;
                    }
                } else if redact_json_value_depth(value, depth) {
                    changed = true;
                }
            }
            changed
        }
        serde_json::Value::Array(values) => {
            let mut changed = false;
            for value in values {
                if redact_json_value_depth(value, depth) {
                    changed = true;
                }
            }
            changed
        }
        serde_json::Value::String(text) => {
            let trimmed = text.trim_start();
            if depth < MAX_NESTED_JSON_DEPTH
                && (trimmed.starts_with('{') || trimmed.starts_with('['))
            {
                if let Ok(mut nested) = serde_json::from_str::<serde_json::Value>(text) {
                    if redact_json_value_depth(&mut nested, depth + 1) {
                        if let Ok(serialized) = serde_json::to_string(&nested) {
                            *text = serialized;
                            return true;
                        }
                    }
                    return false;
                }
            }
            if let Cow::Owned(redacted) = redact_non_json_cow(text) {
                if redacted != *text {
                    *text = redacted;
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

fn redact_header_lines_cow(input: &str) -> Cow<'_, str> {
    let mut redacted: Option<String> = None;
    let mut copied = 0usize;
    let mut offset = 0usize;
    for line in input.split_inclusive('\n') {
        let (content, newline) = if let Some(content) = line.strip_suffix("\r\n") {
            (content, "\r\n")
        } else {
            line.strip_suffix('\n')
                .map_or((line, ""), |content| (content, "\n"))
        };
        if let Cow::Owned(redacted_line) = redact_header_line_cow(content) {
            let buf = redacted.get_or_insert_with(|| String::with_capacity(input.len()));
            buf.push_str(&input[copied..offset]);
            buf.push_str(&redacted_line);
            buf.push_str(newline);
            copied = offset + line.len();
        }
        offset += line.len();
    }
    match redacted {
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

struct HeaderMatch {
    match_start: usize,
    value_start: usize,
    value_end: Option<usize>,
    next_search_from: usize,
}

fn redact_header_line_cow(line: &str) -> Cow<'_, str> {
    let bytes = line.as_bytes();
    let mut search_from = 0;
    let mut matches: Vec<HeaderMatch> = Vec::new();
    while search_from < bytes.len() {
        let Some(found) = find_sensitive_header(line, search_from) else {
            break;
        };
        search_from = found.next_search_from;
        matches.push(found);
    }
    if matches.is_empty() {
        return Cow::Borrowed(line);
    }

    let mut result: Option<String> = None;
    let mut cursor = 0;
    for (index, item) in matches.iter().enumerate() {
        let end = item.value_end.unwrap_or_else(|| {
            matches
                .get(index + 1)
                .map_or(line.len(), |next| next.match_start)
        });
        if &line[item.value_start..end] == "[REDACTED]" {
            continue;
        }
        let buf =
            result.get_or_insert_with(|| String::with_capacity(line.len() + matches.len() * 4));
        buf.push_str(&line[cursor..item.value_start]);
        buf.push_str("[REDACTED]");
        cursor = end;
    }
    match result {
        Some(mut buf) => {
            buf.push_str(&line[cursor..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(line),
    }
}

fn find_sensitive_header(line: &str, search_from: usize) -> Option<HeaderMatch> {
    let bytes = line.as_bytes();
    let mut from = search_from;
    while let Some(offset) = bytes[from..].iter().position(|&b| b == b':') {
        let colon = from + offset;
        from = colon + 1;
        let Some(matched) = sensitive_header_at_colon(line, colon) else {
            continue;
        };
        let mut cursor = colon + 1;
        while cursor < bytes.len() && bytes[cursor].is_ascii_whitespace() {
            cursor += 1;
        }
        if matched.kind == HeaderKeyKind::Quoted && bytes.get(cursor) == Some(&b'"') {
            let value_start = cursor + 1;
            let value_end = find_closing_json_quote(bytes, value_start);
            let next_search_from = value_end.map_or(bytes.len(), |end| end + 1);
            return Some(HeaderMatch {
                match_start: matched.match_start,
                value_start,
                value_end,
                next_search_from,
            });
        }
        return Some(HeaderMatch {
            match_start: matched.match_start,
            value_start: cursor,
            value_end: None,
            next_search_from: colon + 1,
        });
    }
    None
}

fn find_closing_json_quote(bytes: &[u8], start: usize) -> Option<usize> {
    let mut i = start;
    let mut escaped = false;
    while i < bytes.len() {
        let byte = bytes[i];
        if escaped {
            escaped = false;
        } else if byte == b'\\' {
            escaped = true;
        } else if byte == b'"' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn find_pem_private_key_marker_end(text: &str, label_start: usize) -> Option<usize> {
    let line_end = text[label_start..]
        .find('\n')
        .map_or(text.len(), |n| label_start + n);
    let line_slice = &text[label_start..line_end];
    let suffix_pos = line_slice.find("PRIVATE KEY-----")?;
    if suffix_pos > 64 {
        return None;
    }
    let prefix = &line_slice[..suffix_pos];
    if !prefix
        .bytes()
        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b' ')
    {
        return None;
    }
    Some(label_start + suffix_pos + "PRIVATE KEY-----".len())
}

fn redact_pem_blocks_cow(input: &str) -> Cow<'_, str> {
    if !input.contains("-----BEGIN ") {
        return Cow::Borrowed(input);
    }
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut search_from = 0usize;
    while let Some(rel) = input[search_from..].find("-----BEGIN ") {
        let begin_start = search_from + rel;
        let label_start = begin_start + "-----BEGIN ".len();
        let Some(header_end) = find_pem_private_key_marker_end(input, label_start) else {
            search_from = label_start;
            continue;
        };
        let mut end_search = header_end;
        let mut block_end = None;
        while let Some(end_rel) = input[end_search..].find("-----END ") {
            let end_start = end_search + end_rel;
            let end_label_start = end_start + "-----END ".len();
            if let Some(marker_end) = find_pem_private_key_marker_end(input, end_label_start) {
                block_end = Some(marker_end);
                break;
            }
            end_search = end_label_start;
        }
        let replace_end = block_end.unwrap_or(input.len());
        let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
        buf.push_str(&input[copied..begin_start]);
        buf.push_str("[REDACTED]");
        copied = replace_end;
        search_from = replace_end;
    }
    match out {
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

fn redact_inline_patterns_cow(input: &str) -> Cow<'_, str> {
    if !input.bytes().any(|b| {
        matches!(
            b,
            b'b' | b'B' | b'e' | b'h' | b'H' | b'?' | b's' | b'g' | b'A' | b'x'
        )
    }) {
        return Cow::Borrowed(input);
    }

    let bytes = input.as_bytes();
    let mut out: Option<String> = None;
    let mut copied = 0usize;
    let mut i = 0usize;
    let mut query_end = 0usize;

    while i < bytes.len() {
        if matches!(bytes[i], b'h' | b'H') {
            if let Some((auth_start, pass_start, pass_end)) = match_url_userinfo(input, i) {
                let user = &input[auth_start..pass_start - 1];
                let user_redacted = redact_inline_patterns_cow(user);
                let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
                if matches!(user_redacted, Cow::Owned(_)) {
                    buf.push_str(&input[copied..auth_start]);
                    buf.push_str(&user_redacted);
                    buf.push_str(":[REDACTED]");
                } else {
                    buf.push_str(&input[copied..pass_start]);
                    buf.push_str("[REDACTED]");
                }
                copied = pass_end;
                i = pass_end;
                continue;
            }
        }
        let replacement: Option<(usize, usize)> = match bytes[i] {
            b'b' | b'B' => match_bearer_or_basic(input, i),
            b'e' => match_jwt(input, i),
            b'?' => {
                if i >= query_end {
                    query_end = find_query_end(bytes, i + 1);
                }
                match_sensitive_query_param(input, i + 1, query_end)
            }
            b'&' if i < query_end => match_sensitive_query_param(input, i + 1, query_end),
            b's' => match_sk_vendor_key(bytes, input, i),
            b'g' => match_github_vendor_key(bytes, input, i),
            b'A' => match_a_vendor_key(bytes, input, i),
            b'x' => match_slack_vendor_key(bytes, input, i),
            _ => None,
        };
        if let Some((replace_start, replace_end)) = replacement {
            let buf = out.get_or_insert_with(|| String::with_capacity(input.len()));
            buf.push_str(&input[copied..replace_start]);
            buf.push_str("[REDACTED]");
            copied = replace_end;
            i = replace_end;
            continue;
        }
        i += 1;
    }

    match out {
        Some(mut buf) => {
            buf.push_str(&input[copied..]);
            Cow::Owned(buf)
        }
        None => Cow::Borrowed(input),
    }
}

fn has_boundary_before(text: &str, pos: usize, allow_hyphen: bool) -> bool {
    if pos == 0 {
        return true;
    }
    text[..pos]
        .chars()
        .next_back()
        .is_some_and(|c| !c.is_alphanumeric() && c != '_' && (allow_hyphen || c != '-'))
}

fn match_bearer_or_basic(text: &str, pos: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    let rem = &bytes[pos..];
    let (scheme_len, is_basic) = if rem.len() >= 15 && rem[..7].eq_ignore_ascii_case(b"bearer ") {
        (7, false)
    } else if rem.len() >= 14 && rem[..6].eq_ignore_ascii_case(b"basic ") {
        (6, true)
    } else {
        return None;
    };
    if !has_boundary_before(text, pos, false) {
        return None;
    }
    let mut val_start = pos + scheme_len;
    while bytes.get(val_start) == Some(&b' ') {
        val_start += 1;
    }
    if text[val_start..].starts_with("[REDACTED]") {
        return None;
    }
    let mut val_end = text.len();
    for (offset, ch) in text[val_start..].char_indices() {
        if ch.is_whitespace() || matches!(ch, '"' | '\'' | ')' | ']' | '}' | '>' | ',' | ';') {
            val_end = val_start + offset;
            break;
        }
    }
    let token = &text[val_start..val_end];
    if token.chars().count() < 8 {
        return None;
    }
    if is_basic && !is_likely_basic_auth_token(token) {
        return None;
    }
    Some((val_start, val_end))
}

fn is_likely_basic_auth_token(token: &str) -> bool {
    let bytes = token.as_bytes();
    let valid_b64 = bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'=' | b'_' | b'-'));
    if !valid_b64 {
        return false;
    }
    if decodes_to_basic_user_pass(bytes) {
        return true;
    }
    let has_upper = bytes.iter().any(u8::is_ascii_uppercase);
    let has_lower = bytes.iter().any(u8::is_ascii_lowercase);
    let has_digit = bytes.iter().any(u8::is_ascii_digit);
    let has_b64_sym = bytes.iter().any(|&b| matches!(b, b'+' | b'/' | b'='));
    has_digit && has_upper && has_lower && has_b64_sym
}

fn decode_b64_sextet(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'+' | b'-' => Some(62),
        b'/' | b'_' => Some(63),
        _ => None,
    }
}

fn decodes_to_basic_user_pass(bytes: &[u8]) -> bool {
    let pad = bytes.iter().rev().take_while(|&&b| b == b'=').count();
    if pad > 2 || (pad > 0 && bytes.len() % 4 != 0) {
        return false;
    }
    let data = &bytes[..bytes.len() - pad];
    if data.len() % 4 == 1 {
        return false;
    }
    let mut saw_colon = false;
    let mut acc: u32 = 0;
    let mut bits: u8 = 0;
    for &b in data {
        let Some(val) = decode_b64_sextet(b) else {
            return false;
        };
        acc = (acc << 6) | u32::from(val);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            let decoded = ((acc >> bits) & 0xFF) as u8;
            if !(0x20..=0x7E).contains(&decoded) {
                return false;
            }
            if decoded == b':' {
                saw_colon = true;
            }
        }
    }
    saw_colon
}

fn is_jwt_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-'
}

fn match_jwt(text: &str, pos: usize) -> Option<(usize, usize)> {
    let bytes = text.as_bytes();
    if !bytes[pos..].starts_with(b"eyJ") {
        return None;
    }
    if pos > 0
        && text[..pos]
            .chars()
            .next_back()
            .is_some_and(|c| c.is_alphanumeric() || c == '_' || c == '-' || c == '.')
    {
        return None;
    }
    let mut cursor = pos + 3;
    let seg1_start = cursor;
    while cursor < bytes.len() && is_jwt_byte(bytes[cursor]) {
        cursor += 1;
    }
    if cursor - seg1_start < 8 || bytes.get(cursor) != Some(&b'.') {
        return None;
    }
    cursor += 1;
    if !bytes[cursor..].starts_with(b"eyJ") {
        return None;
    }
    cursor += 3;
    let seg2_start = cursor;
    while cursor < bytes.len() && is_jwt_byte(bytes[cursor]) {
        cursor += 1;
    }
    if cursor - seg2_start < 8 || bytes.get(cursor) != Some(&b'.') {
        return None;
    }
    cursor += 1;
    let seg3_start = cursor;
    while cursor < bytes.len() && is_jwt_byte(bytes[cursor]) {
        cursor += 1;
    }
    if cursor - seg3_start < 8 {
        return None;
    }
    if bytes.get(cursor) == Some(&b'.') && bytes.get(cursor + 1).is_some_and(|b| is_jwt_byte(*b)) {
        return None;
    }
    Some((pos, cursor))
}

fn is_url_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'"' | b'\'' | b')' | b']' | b'}' | b'>' | b',' | b';' | b'<' | b'\\'
        )
}

fn match_url_userinfo(text: &str, pos: usize) -> Option<(usize, usize, usize)> {
    let bytes = text.as_bytes();
    let rem = &bytes[pos..];
    let scheme_len = if rem.len() >= 8 && rem[..8].eq_ignore_ascii_case(b"https://") {
        8
    } else if rem.len() >= 7 && rem[..7].eq_ignore_ascii_case(b"http://") {
        7
    } else {
        return None;
    };
    if !has_boundary_before(text, pos, true) {
        return None;
    }
    let auth_start = pos + scheme_len;
    let mut auth_end = auth_start;
    while auth_end < bytes.len() {
        if bytes[auth_end..].starts_with(b"[REDACTED]") {
            auth_end += b"[REDACTED]".len();
            continue;
        }
        if matches!(bytes[auth_end], b'/' | b'?' | b'#') || is_url_delimiter(bytes[auth_end]) {
            break;
        }
        auth_end += 1;
    }
    let authority = &bytes[auth_start..auth_end];
    let at_rel = authority.iter().rposition(|&b| b == b'@')?;
    let userinfo = &authority[..at_rel];
    let colon_rel = userinfo.iter().position(|&b| b == b':')?;
    let pass_start = auth_start + colon_rel + 1;
    let pass_end = auth_start + at_rel;
    if pass_end <= pass_start || &text[pass_start..pass_end] == "[REDACTED]" {
        return None;
    }
    Some((auth_start, pass_start, pass_end))
}

fn find_query_end(bytes: &[u8], start: usize) -> usize {
    let mut i = start;
    while i < bytes.len() {
        if bytes[i..].starts_with(b"[REDACTED]") {
            i += b"[REDACTED]".len();
            continue;
        }
        if bytes[i] == b'#' || is_url_delimiter(bytes[i]) {
            break;
        }
        i += 1;
    }
    i
}

fn match_sensitive_query_param(
    text: &str,
    start: usize,
    query_end: usize,
) -> Option<(usize, usize)> {
    if start >= query_end {
        return None;
    }
    let slice = &text.as_bytes()[start..query_end];
    let eq_rel = slice
        .iter()
        .take_while(|&&b| b != b'&')
        .position(|&b| b == b'=')?;
    let key = &slice[..eq_rel];
    const SENSITIVE_QUERY_KEYS: &[&[u8]] = &[
        b"api_key",
        b"apikey",
        b"token",
        b"access_token",
        b"client_secret",
        b"auth",
        b"key",
    ];
    if !SENSITIVE_QUERY_KEYS
        .iter()
        .any(|candidate| key.eq_ignore_ascii_case(candidate))
    {
        return None;
    }
    let val_start = start + eq_rel + 1;
    let val_end = slice[eq_rel + 1..]
        .iter()
        .position(|&b| b == b'&')
        .map_or(query_end, |rel| val_start + rel);
    let val = &text[val_start..val_end];
    if val == "[REDACTED]" || text[val_start..].starts_with("[REDACTED]") || val.chars().count() < 8
    {
        return None;
    }
    Some((val_start, val_end))
}

fn is_ident_boundary_after(bytes: &[u8], pos: usize) -> bool {
    bytes
        .get(pos)
        .is_none_or(|&b| !b.is_ascii_alphanumeric() && b != b'_')
}

fn match_sk_vendor_key(bytes: &[u8], text: &str, pos: usize) -> Option<(usize, usize)> {
    let prefix_len = if bytes[pos..].starts_with(b"sk-ant-") {
        7
    } else if bytes[pos..].starts_with(b"sk-proj-") {
        8
    } else {
        return None;
    };
    if !has_boundary_before(text, pos, true) {
        return None;
    }
    let tail_start = pos + prefix_len;
    let mut end = tail_start;
    while end < bytes.len() && is_jwt_byte(bytes[end]) {
        end += 1;
    }
    if end - tail_start < 16 {
        return None;
    }
    Some((pos, end))
}

fn match_github_vendor_key(bytes: &[u8], text: &str, pos: usize) -> Option<(usize, usize)> {
    let (prefix_len, allow_underscore) =
        if bytes[pos..].starts_with(b"ghp_") || bytes[pos..].starts_with(b"gho_") {
            (4, false)
        } else if bytes[pos..].starts_with(b"github_pat_") {
            (11, true)
        } else {
            return None;
        };
    if !has_boundary_before(text, pos, true) {
        return None;
    }
    let tail_start = pos + prefix_len;
    let mut end = tail_start;
    while end < bytes.len()
        && (bytes[end].is_ascii_alphanumeric() || (allow_underscore && bytes[end] == b'_'))
    {
        end += 1;
    }
    if end - tail_start < 20 || !is_ident_boundary_after(bytes, end) {
        return None;
    }
    Some((pos, end))
}

fn match_a_vendor_key(bytes: &[u8], text: &str, pos: usize) -> Option<(usize, usize)> {
    if !has_boundary_before(text, pos, true) {
        return None;
    }
    if bytes[pos..].starts_with(b"AKIA") {
        let tail_start = pos + 4;
        let mut end = tail_start;
        while end < bytes.len() && (bytes[end].is_ascii_digit() || bytes[end].is_ascii_uppercase())
        {
            end += 1;
        }
        if end - tail_start == 16 && is_ident_boundary_after(bytes, end) {
            return Some((pos, end));
        }
        return None;
    }
    if bytes[pos..].starts_with(b"AIza") {
        let tail_start = pos + 4;
        let mut end = tail_start;
        while end < bytes.len() && is_jwt_byte(bytes[end]) {
            end += 1;
        }
        if end - tail_start == 35 && is_ident_boundary_after(bytes, end) {
            return Some((pos, end));
        }
    }
    None
}

fn match_slack_vendor_key(bytes: &[u8], text: &str, pos: usize) -> Option<(usize, usize)> {
    let rem = &bytes[pos..];
    if rem.len() < 21
        || !rem.starts_with(b"xox")
        || !matches!(rem[3], b'b' | b'a' | b'p' | b'r' | b's')
        || rem[4] != b'-'
    {
        return None;
    }
    if !has_boundary_before(text, pos, true) {
        return None;
    }
    let tail_start = pos + 5;
    let mut end = tail_start;
    while end < bytes.len() && (bytes[end].is_ascii_alphanumeric() || bytes[end] == b'-') {
        end += 1;
    }
    if end - tail_start < 16 || !is_ident_boundary_after(bytes, end) {
        return None;
    }
    Some((pos, end))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The Cow form must equal the owned form for every input: the fingerprint
    // hashes it and has to agree with the journal's redacted text.
    #[test]
    fn the_borrowing_form_matches_the_owned_form_and_borrows_plain_text() {
        let plain = [
            "",
            "plain text: with a colon\nand more lines\r\nend",
            "fn main() { let a: u32 = 1; }",
            "tomorrow I will go",
            "the cookie jar is full",
            "Cookie\nnot a header",
            "basic authentication flow and bearer token docs",
            "Basic Authentication is required",
            "Basic Authorization header",
            "Basic JavaScript and Basic TypeScript config",
            "Basic Architecture overview and Basic Rust2026",
            "https://example.com/v1/models?page=2&limit=50",
            "/Users/dev/sk-ant-notes/ghp_short/AKIA_CONST",
            "-----BEGIN CERTIFICATE-----\nMIIBIjAN\n-----END CERTIFICATE-----",
            "eyJ0eXAiOiJKV1QifQ",
        ];
        for text in plain {
            assert_eq!(redact_credentials_cow(text), redact_credentials(text));
            assert!(
                matches!(redact_credentials_cow(text), Cow::Borrowed(_)),
                "{text:?}"
            );
        }
        let changed = [
            "run\nAuthorization: Bearer abc.def\nSet-Cookie: sid=1\nthen stop",
            "x-api-key :  k",
            "{\n  \"x-api-key\": \"k\",\n  \"path\": \"/v1\"\n}",
            "{\"b\": 1, \"a\": 2}",
            " 12.50",
            "[1, 2]",
            "{not json\nProxy-Authorization: x",
        ];
        for text in changed {
            let redacted = redact_credentials_cow(text);
            assert_eq!(redacted, redact_credentials(text));
            assert_ne!(redacted, text, "{text:?}");
            assert_eq!(redact_credentials(&redacted), redacted, "idempotent");
        }
    }

    #[test]
    fn redacts_sensitive_header_after_earlier_false_alarm_in_same_line() {
        let cases = [
            (
                "authorization failed; Authorization: Bearer secret123",
                "authorization failed; Authorization: [REDACTED]",
            ),
            (
                "reauthorization: no; Authorization: Bearer secret123",
                "reauthorization: no; Authorization: [REDACTED]",
            ),
            (
                "cookie jar; Cookie: sid=secret",
                "cookie jar; Cookie: [REDACTED]",
            ),
        ];
        for (input, expected) in cases {
            let redacted = redact_credentials_cow(input);
            assert_eq!(redacted, expected);
            assert_eq!(redacted, redact_credentials(input));
            assert_eq!(redact_credentials(&redacted), redacted);
        }
    }

    #[test]
    fn redacts_quoted_and_escaped_json_headers_and_nested_json_strings() {
        let http_embedded = r#"HTTP 401: {"Authorization": "Bearer sec"}"#;
        let http_redacted = redact_credentials_cow(http_embedded);
        assert_eq!(
            http_redacted,
            r#"HTTP 401: {"Authorization": "[REDACTED]"}"#
        );
        assert_eq!(http_redacted, redact_credentials(http_embedded));
        assert_eq!(redact_credentials(&http_redacted), http_redacted);

        let escaped_quote_value = r#"prefix {"Authorization": "Bearer \"sec\"", "ok": true}"#;
        let escaped_redacted = redact_credentials(escaped_quote_value);
        assert_eq!(
            escaped_redacted,
            r#"prefix {"Authorization": "[REDACTED]", "ok": true}"#
        );
        assert_eq!(redact_credentials(&escaped_redacted), escaped_redacted);

        let truncated_escaped = r#"{"\u0061uthorization": "Bearer sec"#;
        let truncated_redacted = redact_credentials_cow(truncated_escaped);
        assert_eq!(truncated_redacted, r#"{"\u0061uthorization": "[REDACTED]"#);
        assert_eq!(truncated_redacted, redact_credentials(truncated_escaped));
        assert_eq!(redact_credentials(&truncated_redacted), truncated_redacted);

        let valid_json_msg = r#"{"error": "Authorization: Bearer sec"}"#;
        let json_redacted = redact_credentials_cow(valid_json_msg);
        assert_eq!(json_redacted, r#"{"error":"Authorization: [REDACTED]"}"#);
        assert_eq!(json_redacted, redact_credentials(valid_json_msg));
        assert_eq!(redact_credentials(&json_redacted), json_redacted);

        let nested_json = r#"{"outer":"{\"Authorization\":\"Bearer sec\"}"}"#;
        let nested_redacted = redact_credentials(nested_json);
        assert_eq!(
            nested_redacted,
            r#"{"outer":"{\"Authorization\":\"[REDACTED]\"}"}"#
        );
        assert_eq!(redact_credentials(&nested_redacted), nested_redacted);
    }

    #[test]
    fn redacts_standalone_tokens_jwts_pem_urls_and_vendor_keys_with_utf8_safety() {
        let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3OCJ9.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c";
        let anthropic = "sk-ant-api03-abcdef0123456789";
        let openai = "sk-proj-abcdef0123456789";
        let ghp = "ghp_0123456789abcdefghij";
        let gho = "gho_0123456789abcdefghij";
        let gh_pat = "github_pat_0123456789abcdefghij";
        let aws = "AKIAIOSFODNN7EXAMPLE";
        let slack = "xoxb-1234567890-1234567890-abcdef";
        let google = "AIzaSyA12345678901234567890123456789012";

        let cases = [
            (
                "café Bearer secret1234 — fim",
                "café Bearer [REDACTED] — fim",
            ),
            (
                "café basic dXNlcjpwYXNz — fim",
                "café basic [REDACTED] — fim",
            ),
            (
                &format!("café {jwt} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                "café -----BEGIN RSA PRIVATE KEY-----\nMIIEowIBAAKCAQEA\n-----END RSA PRIVATE KEY----- — fim",
                "café [REDACTED] — fim",
            ),
            (
                "café -----BEGIN PRIVATE KEY-----\nMIIEvQIBADAN",
                "café [REDACTED]",
            ),
            (
                "café https://alice:s3cr3tpass@example.com/v1?foo=ok&api_key=abcdef1234&token=xyz12345&auth=short — fim",
                "café https://alice:[REDACTED]@example.com/v1?foo=ok&api_key=[REDACTED]&token=[REDACTED]&auth=short — fim",
            ),
            (
                &format!("café {anthropic} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                &format!("café {openai} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                &format!("café {ghp} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                &format!("café {gho} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                &format!("café {gh_pat} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                &format!("café {aws} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                &format!("café {slack} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                &format!("café {google} — fim"),
                "café [REDACTED] — fim",
            ),
            (
                "café—sk-ant-api03-abcdef0123456789—fim",
                "café—[REDACTED]—fim",
            ),
            (
                "https://ghp_0123456789abcdefghij:x-oauth-basic@github.com/org/repo.git",
                "https://[REDACTED]:[REDACTED]@github.com/org/repo.git",
            ),
            (
                "Basic dXNlcjpzZWNyZXQ= and Basic YWRtaW46cGFzcw",
                "Basic [REDACTED] and Basic [REDACTED]",
            ),
        ];

        for (input, expected) in cases {
            let redacted = redact_credentials_cow(input);
            assert_eq!(redacted, expected, "input={input:?}");
            assert_eq!(redacted, redact_credentials(input));
            assert_eq!(
                redact_credentials(&redacted),
                redacted,
                "idempotent: {input:?}"
            );
        }
    }
}
