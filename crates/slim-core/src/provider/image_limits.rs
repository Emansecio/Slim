pub(crate) use super::base64::{decode_base64, decoded_base64_len};
use super::base64::{decoded_len_validated, normalize_base64, validate_base64, Base64Cursor};
use super::{normalize_media_type, ProviderContentBlock, ProviderError, ProviderMessage};

/// Anthropic's per-image binary payload limit (5 MiB decoded).
pub(crate) const MAX_ANTHROPIC_IMAGE_BYTES: usize = 5 * 1024 * 1024;

enum HeaderReader<'a> {
    Bytes(&'a [u8]),
    Base64(Base64Cursor<'a>),
}

impl HeaderReader<'_> {
    fn next_byte(&mut self) -> Option<u8> {
        match self {
            Self::Bytes(bytes) => {
                let (&first, rest) = bytes.split_first()?;
                *bytes = rest;
                Some(first)
            }
            Self::Base64(cursor) => cursor.next_byte(),
        }
    }

    fn read_exact<const N: usize>(&mut self) -> Option<[u8; N]> {
        match self {
            Self::Bytes(bytes) => {
                let head: [u8; N] = bytes.get(..N)?.try_into().ok()?;
                *bytes = &bytes[N..];
                Some(head)
            }
            Self::Base64(cursor) => cursor.read_exact::<N>(),
        }
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        match self {
            Self::Bytes(bytes) => {
                *bytes = bytes.get(n..)?;
                Some(())
            }
            Self::Base64(cursor) => cursor.skip(n),
        }
    }
}

/// Validates and extracts `(width, height)` directly from validated canonical
/// base64 without cloning or decoding the full image buffer.
fn dimensions_from_base64(media_type: &str, data: &str) -> Option<(u32, u32)> {
    let bytes = data.as_bytes();
    let mut reader = HeaderReader::Base64(Base64Cursor::new(bytes));
    dimensions_from_reader(media_type, &mut reader, decoded_len_validated(bytes))
}

// Read metadata only: no pixel allocation, decompression or automatic resizing.
fn dimensions(media_type: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    let mut reader = HeaderReader::Bytes(bytes);
    dimensions_from_reader(media_type, &mut reader, bytes.len())
}

fn dimensions_from_reader(
    media_type: &str,
    reader: &mut HeaderReader<'_>,
    total_len: usize,
) -> Option<(u32, u32)> {
    match media_type {
        "image/png" => {
            let hdr = reader.read_exact::<24>()?;
            if &hdr[..16] != b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR" {
                return None;
            }
            Some((
                u32::from_be_bytes([hdr[16], hdr[17], hdr[18], hdr[19]]),
                u32::from_be_bytes([hdr[20], hdr[21], hdr[22], hdr[23]]),
            ))
        }
        "image/gif" => {
            let hdr = reader.read_exact::<10>()?;
            if &hdr[..6] != b"GIF87a" && &hdr[..6] != b"GIF89a" {
                return None;
            }
            Some((
                u16::from_le_bytes([hdr[6], hdr[7]]).into(),
                u16::from_le_bytes([hdr[8], hdr[9]]).into(),
            ))
        }
        "image/jpeg" => jpeg_dimensions_from_reader(reader),
        "image/webp" => webp_dimensions_from_reader(reader, total_len),
        _ => None,
    }
}

fn jpeg_dimensions_from_reader(reader: &mut HeaderReader<'_>) -> Option<(u32, u32)> {
    if reader.read_exact::<2>()? != [0xff, 0xd8] {
        return None;
    }
    loop {
        let mut b = reader.next_byte()?;
        if b != 0xff {
            return None;
        }
        while b == 0xff {
            b = reader.next_byte()?;
        }
        let marker = b;
        if matches!(marker, 0xd9 | 0xda | 0x00) {
            return None;
        }
        if matches!(marker, 0x01 | 0xd0..=0xd8) {
            continue;
        }
        let len = u16::from_be_bytes(reader.read_exact::<2>()?) as usize;
        let payload_len = len.checked_sub(2)?;
        if matches!(marker, 0xc0..=0xc3 | 0xc5..=0xc7 | 0xc9..=0xcb | 0xcd..=0xcf) {
            if payload_len < 5 {
                return None;
            }
            let sof = reader.read_exact::<5>()?;
            reader.skip(payload_len - 5)?;
            return Some((
                u16::from_be_bytes([sof[3], sof[4]]).into(),
                u16::from_be_bytes([sof[1], sof[2]]).into(),
            ));
        }
        reader.skip(payload_len)?;
    }
}

fn webp_dimensions_from_reader(
    reader: &mut HeaderReader<'_>,
    decoded_len: usize,
) -> Option<(u32, u32)> {
    let riff = reader.read_exact::<12>()?;
    if &riff[..4] != b"RIFF" || &riff[8..12] != b"WEBP" {
        return None;
    }
    let riff_len = u32::from_le_bytes([riff[4], riff[5], riff[6], riff[7]]) as usize;
    let riff_end = 8_usize.checked_add(riff_len)?;
    if riff_end < 12 || riff_end > decoded_len {
        return None;
    }
    let mut rem = riff_end - 12;
    while rem > 0 {
        if rem < 8 {
            return None;
        }
        let hdr = reader.read_exact::<8>()?;
        let kind = [hdr[0], hdr[1], hdr[2], hdr[3]];
        let length = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        let end = 8_usize.checked_add(length)?;
        if end > rem {
            return None;
        }
        let advance = end.checked_add(length % 2)?;
        let mut consumed_payload = 0_usize;
        match &kind {
            b"VP8X" => {
                if length < 10 {
                    return None;
                }
                let chunk = reader.read_exact::<10>()?;
                return Some((
                    u32::from_le_bytes([chunk[4], chunk[5], chunk[6], 0]) + 1,
                    u32::from_le_bytes([chunk[7], chunk[8], chunk[9], 0]) + 1,
                ));
            }
            b"VP8 " => {
                if length < 6 {
                    return None;
                }
                let head = reader.read_exact::<6>()?;
                consumed_payload = 6;
                if &head[3..6] == [0x9d, 0x01, 0x2a] {
                    if length < 10 {
                        return None;
                    }
                    let dims = reader.read_exact::<4>()?;
                    return Some((
                        (u16::from_le_bytes([dims[0], dims[1]]) & 0x3fff).into(),
                        (u16::from_le_bytes([dims[2], dims[3]]) & 0x3fff).into(),
                    ));
                }
            }
            b"VP8L" => {
                if length == 0 {
                    return None;
                }
                let tag = reader.next_byte()?;
                consumed_payload = 1;
                if tag == 0x2f {
                    if length < 5 {
                        return None;
                    }
                    let bits_bytes = reader.read_exact::<4>()?;
                    let bits = u32::from_le_bytes(bits_bytes);
                    return Some(((bits & 0x3fff) + 1, ((bits >> 14) & 0x3fff) + 1));
                }
            }
            _ => {}
        }
        if advance > rem {
            return None;
        }
        reader.skip(length + (length % 2) - consumed_payload)?;
        rem -= advance;
    }
    None
}

fn inspect_anthropic_image(media_type: &str, data: &str) -> Result<(u32, u32), ProviderError> {
    if decoded_base64_len(data) > MAX_ANTHROPIC_IMAGE_BYTES {
        return Err(ProviderError::invalid(
            "Anthropic image exceeds the 5 MiB size limit",
        ));
    }
    let media_type = normalize_media_type(media_type)?;
    validate_base64(data)?;
    dimensions_from_base64(&media_type, data)
        .filter(|(width, height)| *width > 0 && *height > 0)
        .ok_or_else(|| {
            ProviderError::invalid("Anthropic image has an unsupported or incomplete dimension header")
        })
}

// Anthropic's request limits apply to images retained from earlier turns too.
// https://platform.claude.com/docs/en/build-with-claude/vision
pub(super) fn validate_anthropic_images(messages: &[ProviderMessage]) -> Result<(), ProviderError> {
    let count = messages
        .iter()
        .flat_map(|message| &message.content_blocks)
        .filter(|block| matches!(block, ProviderContentBlock::Image { .. }))
        .count();
    let limit = if count > 20 { 2000 } else { 8000 };
    for block in messages.iter().flat_map(|message| &message.content_blocks) {
        let ProviderContentBlock::Image { media_type, data } = block else {
            continue;
        };
        let (width, height) = inspect_anthropic_image(media_type, data)?;
        if width > limit || height > limit {
            return Err(ProviderError::invalid(&format!("Anthropic image is {width}x{height}; maximum is {limit}x{limit} pixels for this request")));
        }
    }
    Ok(())
}

/// Wire-only graceful degradation for cross-provider switches TO Anthropic:
/// when a multi-turn history inherited from OpenAI/Devin contains older images
/// that violate Anthropic's strict dimension/size/count limits (>20 images over
/// 2000px, >8000px, or >5 MiB), replaces only the offending images in earlier
/// messages with a text placeholder while keeping the latest user turn strictly
/// validated. Returns `None` when the history already passes unchanged or when
/// the latest user turn itself carries an invalid image.
pub(crate) fn degrade_history_images_for_anthropic(
    messages: &[ProviderMessage],
) -> Option<Vec<ProviderMessage>> {
    if messages.len() <= 1 {
        return None;
    }
    let last_user_idx = messages.iter().rposition(|message| message.role == "user");
    let total_images = messages
        .iter()
        .flat_map(|message| &message.content_blocks)
        .filter(|block| matches!(block, ProviderContentBlock::Image { .. }))
        .count();
    let initial_limit = if total_images > 20 { 2000 } else { 8000 };

    // Validate in a single pass and collect per-image metadata so Pass 1 and
    // Pass 2 run in O(N) without re-decoding every remaining image per step.
    let mut needs_degrade = false;
    let mut last_user_images = 0_usize;
    let mut last_user_dims: Vec<(u32, u32)> = Vec::new();
    let mut surviving_images = 0_usize;
    let mut over_2000 = 0_usize;
    let mut earlier_dims: Vec<Option<(u32, u32)>> = Vec::new();

    for (idx, message) in messages.iter().enumerate() {
        let is_last_user = Some(idx) == last_user_idx;
        for block in &message.content_blocks {
            let ProviderContentBlock::Image { media_type, data } = block else {
                continue;
            };
            let dims = inspect_anthropic_image(media_type, data);
            if is_last_user {
                let (w, h) = dims.ok()?;
                last_user_images += 1;
                last_user_dims.push((w, h));
                if w > initial_limit || h > initial_limit {
                    needs_degrade = true;
                }
            } else {
                match dims {
                    Ok((w, h)) if w <= 8000 && h <= 8000 => {
                        surviving_images += 1;
                        if w > 2000 || h > 2000 {
                            over_2000 += 1;
                        }
                        if w > initial_limit || h > initial_limit {
                            needs_degrade = true;
                        }
                        earlier_dims.push(Some((w, h)));
                    }
                    _ => {
                        needs_degrade = true;
                        earlier_dims.push(None);
                    }
                }
            }
        }
    }

    if !needs_degrade {
        return None;
    }

    // Never mask an invalid image on the latest user turn itself.
    let last_user_limit = if last_user_images > 20 { 2000 } else { 8000 };
    for &(w, h) in &last_user_dims {
        if w > last_user_limit || h > last_user_limit {
            return None;
        }
        if w > 2000 || h > 2000 {
            over_2000 += 1;
        }
    }
    surviving_images += last_user_images;

    let mut degraded = messages.to_vec();
    let placeholder = || {
        ProviderContentBlock::Text(
            "[earlier image omitted: exceeds target model image limits]".into(),
        )
    };

    // Pass 1: drop images in earlier messages that exceed 8000px, 5 MiB, or fail validation.
    let mut cursor = 0_usize;
    let mut earlier_surviving: Vec<(usize, usize, u32, u32)> = Vec::new();
    for (idx, message) in degraded.iter_mut().enumerate() {
        if Some(idx) == last_user_idx {
            continue;
        }
        for (block_idx, block) in message.content_blocks.iter_mut().enumerate() {
            if matches!(block, ProviderContentBlock::Image { .. }) {
                match earlier_dims[cursor] {
                    Some((w, h)) => earlier_surviving.push((idx, block_idx, w, h)),
                    None => *block = placeholder(),
                }
                cursor += 1;
            }
        }
    }

    // Pass 2: if total image count > 20 pushes the cap down to 2000px, prune
    // oldest earlier images until total_images <= 20 or none exceed 2000px.
    if surviving_images > 20 && over_2000 > 0 {
        for (idx, block_idx, w, h) in earlier_surviving {
            degraded[idx].content_blocks[block_idx] = placeholder();
            surviving_images -= 1;
            if w > 2000 || h > 2000 {
                over_2000 -= 1;
            }
            if surviving_images <= 20 || over_2000 == 0 {
                break;
            }
        }
    }

    (surviving_images <= 20 || over_2000 == 0).then_some(degraded)
}

/// Largest side of a tool-result image sent inline. Covers Retina/4K
/// screenshots; Anthropic's history degradation drops older turns down to
/// 2000px automatically when a request exceeds 20 images.
pub(crate) const INLINE_IMAGE_MAX_DIMENSION: u32 = 4096;

/// Detects a supported raster image format from magic bytes.
pub fn detect_image_media_type(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(&[0xff, 0xd8, 0xff]) {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.len() >= 12 && bytes.starts_with(b"RIFF") && &bytes[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

/// Validates raw image bytes and encodes them as an inline [`ProviderContentBlock::Image`].
pub fn inline_image_from_bytes(
    bytes: &[u8],
    max_base64_bytes: usize,
) -> Result<(ProviderContentBlock, &'static str, u32, u32), &'static str> {
    let media_type = detect_image_media_type(bytes).ok_or("unsupported image type")?;
    let (width, height) = dimensions(media_type, bytes)
        .filter(|(w, h)| *w > 0 && *h > 0)
        .ok_or("image dimensions are unreadable")?;
    if width > INLINE_IMAGE_MAX_DIMENSION || height > INLINE_IMAGE_MAX_DIMENSION {
        return Err("image dimensions exceed the inline limit");
    }
    if bytes.len().div_ceil(3).saturating_mul(4) > max_base64_bytes {
        return Err("image is too large to send inline");
    }
    let data = super::encode_standard_base64(bytes);
    Ok((
        ProviderContentBlock::Image {
            media_type: media_type.to_owned(),
            data,
        },
        media_type,
        width,
        height,
    ))
}

/// A tool-result image that every provider wire accepts, or why it cannot
/// travel inline: a supported type, well-formed base64 within
/// `max_base64_bytes`, readable dimensions, and a side of at most
/// [`INLINE_IMAGE_MAX_DIMENSION`] pixels.
pub(crate) fn inline_image(
    media_type: &str,
    base64: &str,
    max_base64_bytes: usize,
) -> Result<ProviderContentBlock, &'static str> {
    let media_type = normalize_media_type(media_type).map_err(|_| "invalid media type")?;
    if !matches!(
        media_type.as_str(),
        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
    ) {
        return Err("unsupported image type");
    }
    if base64.len() > max_base64_bytes {
        return Err("image is too large to send inline");
    }
    let encoded = normalize_base64(base64).map_err(|_| "invalid base64")?;
    let (width, height) = dimensions_from_base64(&media_type, &encoded)
        .filter(|(width, height)| *width > 0 && *height > 0)
        .ok_or("image dimensions are unreadable")?;
    if width > INLINE_IMAGE_MAX_DIMENSION || height > INLINE_IMAGE_MAX_DIMENSION {
        return Err("image dimensions exceed the inline limit");
    }
    Ok(ProviderContentBlock::Image {
        media_type,
        data: encoded,
    })
}

#[cfg(test)]
mod tests {
    use super::super::{encode_standard_base64, AnthropicAdapter, ProviderAdapter, ProviderConfig};
    use super::*;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes
    }

    fn message(width: u32, height: u32) -> ProviderMessage {
        ProviderMessage::user("").with_content_blocks(vec![ProviderContentBlock::image(
            "image/png",
            encode_standard_base64(&png(width, height)),
        )])
    }

    fn webp(kind: &[u8; 4], chunk: &[u8]) -> Vec<u8> {
        let mut bytes = b"RIFF".to_vec();
        bytes.extend((12 + chunk.len() as u32).to_le_bytes());
        bytes.extend(b"WEBP");
        bytes.extend(kind);
        bytes.extend((chunk.len() as u32).to_le_bytes());
        bytes.extend(chunk);
        bytes
    }

    #[test]
    fn dimensions_support_all_anthropic_formats_and_bounded_truncation() {
        let jpeg = vec![
            0xff, 0xd8, 0xff, 0xe1, 0, 4, 1, 2, 0xff, 0xc2, 0, 7, 8, 0, 2, 0, 3,
        ];
        let fixtures = [
            ("image/png", png(3, 2)),
            ("image/gif", b"GIF89a\x03\0\x02\0".to_vec()),
            ("image/jpeg", jpeg),
            ("image/webp", webp(b"VP8X", &[0, 0, 0, 0, 2, 0, 0, 1, 0, 0])),
            (
                "image/webp",
                webp(b"VP8 ", &[0, 0, 0, 0x9d, 1, 0x2a, 3, 0, 2, 0]),
            ),
            ("image/webp", webp(b"VP8L", &[0x2f, 2, 0x40, 0, 0])),
        ];
        for (mime, bytes) in fixtures {
            assert_eq!(dimensions(mime, &bytes), Some((3, 2)), "{mime}");
            for end in 0..bytes.len() {
                assert_eq!(
                    dimensions(mime, &bytes[..end]),
                    None,
                    "truncated {mime} at {end}"
                );
            }
        }
        assert_eq!(
            dimensions("image/jpeg", &[0xff, 0xd8, 0xff, 0xe1, 0, 1]),
            None
        );
        assert_eq!(dimensions("image/png", b"not a png"), None);
    }

    #[test]
    fn gateways_gate_tool_result_images_by_model_vision_and_wire() {
        use super::super::{
            CommandCodeAdapter, OpenCodeGoAdapter, COMMANDCODE_BASE_URL, OPENCODE_GO_BASE_URL,
        };
        // Claude on Command Code uses the Anthropic Messages wire and supports tool-result images;
        // non-Claude Command Code models use Chat without vision metadata and stay disabled.
        assert!(
            CommandCodeAdapter::new(COMMANDCODE_BASE_URL, "claude-sonnet-4-6", "key", None)
                .unwrap()
                .accepts_tool_result_images()
        );
        assert!(
            !CommandCodeAdapter::new(COMMANDCODE_BASE_URL, "gpt-5", "key", None)
                .unwrap()
                .accepts_tool_result_images()
        );
        // OpenCode Go gates tool-result images strictly on each model's `accepts_images`.
        assert!(
            !OpenCodeGoAdapter::new(OPENCODE_GO_BASE_URL, "deepseek-v4-pro", "key", None)
                .unwrap()
                .accepts_tool_result_images()
        );
        assert!(
            OpenCodeGoAdapter::new(OPENCODE_GO_BASE_URL, "claude-haiku-5-5", "key", None)
                .unwrap()
                .accepts_tool_result_images()
        );
        assert!(
            OpenCodeGoAdapter::new(OPENCODE_GO_BASE_URL, "deepseek-v4.1-flash", "key", None)
                .unwrap()
                .accepts_tool_result_images()
        );
        assert!(
            AnthropicAdapter::new(ProviderConfig::anthropic("http://x", "claude", "key"))
                .unwrap()
                .accepts_tool_result_images()
        );
    }

    #[test]
    fn inline_images_need_a_supported_type_readable_dimensions_and_a_small_size() {
        let valid = encode_standard_base64(&png(640, 480));
        let block = inline_image("IMAGE/PNG", &valid, 1024).expect("valid image");
        assert_eq!(
            block,
            ProviderContentBlock::Image {
                media_type: "image/png".into(),
                data: valid.clone()
            }
        );
        assert!(inline_image("image/png", &valid, 8).is_err(), "too large");
        assert!(inline_image("image/svg+xml", &valid, 1024).is_err());
        assert!(inline_image("image/png", "!!!!", 1024).is_err());
        let wide = encode_standard_base64(&png(INLINE_IMAGE_MAX_DIMENSION + 1, 10));
        assert_eq!(
            inline_image("image/png", &wide, 1024),
            Err("image dimensions exceed the inline limit")
        );
        let edge =
            encode_standard_base64(&png(INLINE_IMAGE_MAX_DIMENSION, INLINE_IMAGE_MAX_DIMENSION));
        assert!(inline_image("image/png", &edge, 1024).is_ok());
        let unknown = encode_standard_base64(b"\x89PNG\r\n\x1a\n");
        assert!(inline_image("image/png", &unknown, 1024).is_err());
        let zero = encode_standard_base64(&png(0, 10));
        assert!(inline_image("image/png", &zero, 1024).is_err());
    }

    #[test]
    fn anthropic_wire_wrappers_keep_the_same_image_limits() {
        use super::super::{
            CommandCodeAdapter, OpenCodeGoAdapter, COMMANDCODE_BASE_URL, OPENCODE_GO_BASE_URL,
        };
        let adapters: Vec<Box<dyn ProviderAdapter>> = vec![
            Box::new(
                CommandCodeAdapter::new(
                    COMMANDCODE_BASE_URL,
                    "claude-sonnet-4-6",
                    "fixture-key",
                    None,
                )
                .unwrap(),
            ),
            Box::new(
                OpenCodeGoAdapter::new(OPENCODE_GO_BASE_URL, "minimax-m3", "fixture-key", None)
                    .unwrap(),
            ),
        ];
        for adapter in adapters {
            for (width, allowed) in [(8000, true), (8001, false)] {
                let messages = [message(width, 1)];
                assert_eq!(
                    adapter.build_messages_request_checked(&messages).is_ok(),
                    allowed
                );
                assert_eq!(
                    adapter.prepare_messages_request_checked(&messages).is_ok(),
                    allowed
                );
                assert_eq!(
                    adapter
                        .prepare_compaction_request_checked(&messages)
                        .is_ok(),
                    allowed
                );
            }
        }
    }

    #[test]
    fn pixel_limits_apply_to_history_and_all_checked_anthropic_paths() {
        let adapter = AnthropicAdapter::new(ProviderConfig::anthropic(
            "https://example.invalid/v1/messages",
            "claude-test",
            "fixture-key",
        ))
        .unwrap();
        for (messages, allowed) in [
            (vec![message(8000, 8000)], true),
            (vec![message(8001, 1)], false),
            (vec![message(1, 9001)], false),
            (vec![message(0, 1)], false),
            (vec![message(2001, 1); 20], true),
            (vec![message(2001, 1); 21], false),
            (vec![message(2000, 2000); 21], true),
        ] {
            assert_eq!(
                adapter.build_messages_request_checked(&messages).is_ok(),
                allowed
            );
            assert_eq!(
                adapter
                    .prepare_messages_request_with_tools_checked(&messages, &[])
                    .is_ok(),
                allowed
            );
            assert_eq!(
                adapter
                    .prepare_compaction_request_checked(&messages)
                    .is_ok(),
                allowed
            );
        }
        let invalid = ProviderMessage::user("")
            .with_content_blocks(vec![ProviderContentBlock::image("image/png", "AAEC")]);
        assert!(adapter
            .prepare_messages_request_checked(&[invalid])
            .is_err());
    }

    #[test]
    fn detect_and_inline_image_from_bytes_cover_all_formats() {
        let cases = [
            ("image/png", png(10, 20)),
            ("image/gif", b"GIF89a\x03\0\x02\0".to_vec()),
            (
                "image/jpeg",
                vec![0xff, 0xd8, 0xff, 0xc0, 0, 7, 8, 0, 2, 0, 3],
            ),
            ("image/webp", webp(b"VP8X", &[0, 0, 0, 0, 2, 0, 0, 1, 0, 0])),
        ];
        for (expected_mime, bytes) in cases {
            assert_eq!(detect_image_media_type(&bytes), Some(expected_mime));
            let (_, mime, _, _) =
                inline_image_from_bytes(&bytes, 1024).expect("inline image from bytes");
            assert_eq!(mime, expected_mime);
        }
        assert_eq!(detect_image_media_type(b"plain text"), None);
    }

    #[test]
    fn anthropic_validation_enforces_exact_5_mib_decoded_limit() {
        let adapter = AnthropicAdapter::new(ProviderConfig::anthropic(
            "https://example.invalid/v1/messages",
            "claude-test",
            "fixture-key",
        ))
        .unwrap();
        let mut at_limit = png(10, 10);
        at_limit.resize(MAX_ANTHROPIC_IMAGE_BYTES, 0);
        let at_limit_b64 = encode_standard_base64(&at_limit);
        assert_eq!(decoded_base64_len(&at_limit_b64), MAX_ANTHROPIC_IMAGE_BYTES);
        assert!(at_limit_b64.len() < 10 * 1024 * 1024);

        let ok_msg = ProviderMessage::user("")
            .with_content_blocks(vec![ProviderContentBlock::image("image/png", at_limit_b64.clone())]);
        assert!(adapter.build_messages_request_checked(&[ok_msg]).is_ok());

        let mut over_limit = png(10, 10);
        over_limit.resize(MAX_ANTHROPIC_IMAGE_BYTES + 1, 0);
        let over_limit_b64 = encode_standard_base64(&over_limit);
        assert_eq!(
            decoded_base64_len(&over_limit_b64),
            MAX_ANTHROPIC_IMAGE_BYTES + 1
        );
        // Under the old 10 MiB base64-length check (~6.67 MiB base64 here), this slipped through.
        assert!(over_limit_b64.len() < 10 * 1024 * 1024);

        let err_msg = ProviderMessage::user("")
            .with_content_blocks(vec![ProviderContentBlock::image("image/png", over_limit_b64.clone())]);
        let Err(err) = adapter.build_messages_request_checked(&[err_msg.clone()]) else {
            panic!("over 5 MiB decoded should fail");
        };
        assert!(format!("{err:?}").contains("5 MiB"), "{err:?}");

        // History degradation also honors the 5 MiB decoded limit while preserving <=5 MiB turns.
        let degraded = degrade_history_images_for_anthropic(&[
            err_msg,
            ProviderMessage::user("")
                .with_content_blocks(vec![ProviderContentBlock::image("image/png", at_limit_b64)]),
        ])
        .expect("oversized earlier image should be degraded");
        assert!(matches!(
            degraded[0].content_blocks.first(),
            Some(ProviderContentBlock::Text(_))
        ));
    }

    #[test]
    fn jpeg_sof_beyond_initial_chunk_and_21_image_degradation_work_without_full_decode() {
        // Large APP1 padding (> 4 KiB) before SOF0 so streaming Base64Cursor skips across quads.
        let mut jpeg = vec![0xff, 0xd8, 0xff, 0xe1];
        let app_len = 5002_u16;
        jpeg.extend_from_slice(&app_len.to_be_bytes());
        jpeg.extend(std::iter::repeat_n(0x42, (app_len - 2) as usize));
        jpeg.extend_from_slice(&[0xff, 0xc0, 0, 7, 8, 0x09, 0x00, 0x05, 0x00]); // 1280x2304 (>2000px)
        let large_jpeg_b64 = encode_standard_base64(&jpeg);
        assert_eq!(
            dimensions_from_base64("image/jpeg", &large_jpeg_b64),
            Some((1280, 2304))
        );

        let small_png_b64 = encode_standard_base64(&png(64, 64));
        let mut msgs: Vec<ProviderMessage> = (0..20)
            .map(|i| {
                let img = if i == 0 {
                    ProviderContentBlock::image("image/jpeg", large_jpeg_b64.clone())
                } else {
                    ProviderContentBlock::image("image/png", small_png_b64.clone())
                };
                ProviderMessage::user("old").with_content_blocks(vec![img])
            })
            .collect();
        msgs.push(
            ProviderMessage::user("latest")
                .with_content_blocks(vec![ProviderContentBlock::image("image/png", small_png_b64)]),
        );
        let degraded = degrade_history_images_for_anthropic(&msgs)
            .expect("21 images with >2000px earlier JPEG must degrade");
        assert!(matches!(
            degraded[0].content_blocks.first(),
            Some(ProviderContentBlock::Text(_))
        ));
        assert!(validate_anthropic_images(&degraded).is_ok());
    }
}
