//! Estimates images by their size in pixels. They travel as base64, which is many times longer
//! than what the provider counts.

use base64::engine::general_purpose::STANDARD;
use base64::Engine;
use serde_json::{Map, Value};

/// Claude counts one token per 28×28 pixels and shrinks larger images to at most this many.
const MAX_IMAGE_TOKENS: u64 = 4_784;
/// For an image whose size cannot be read, such as a link: the most that older models count.
const UNKNOWN_IMAGE_TOKENS: u64 = 1_568;
/// Enough to reach the size behind the metadata of a JPEG.
const HEADER_CHARS: usize = 128 * 1024;

fn size_of(base64: &str) -> Option<(u64, u64)> {
    let head = base64.as_bytes();
    let head = &head[..head.len().min(HEADER_CHARS) / 4 * 4];
    let bytes = STANDARD.decode(head).ok()?;
    let number = |at: usize, len: usize| {
        let field = bytes.get(at..at + len)?;
        Some(field.iter().fold(0, |n, byte| n << 8 | *byte as u64))
    };
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return Some((number(16, 4)?, number(20, 4)?));
    }
    if !bytes.starts_with(b"\xff\xd8") {
        return None;
    }
    let mut at = 2; // JPEG: segments of marker, length and data; a frame header holds the size
    loop {
        let marker = number(at, 2)?;
        if matches!(marker, 0xffc0..=0xffcf) && !matches!(marker, 0xffc4 | 0xffc8 | 0xffcc) {
            return Some((number(at + 7, 2)?, number(at + 5, 2)?));
        }
        if marker < 0xffc0 {
            return None;
        }
        at += 2 + number(at + 2, 2)? as usize;
    }
}

fn tokens_of(data: Option<&str>) -> u64 {
    match data.and_then(size_of) {
        Some((width, height)) => {
            (width.div_ceil(28) * height.div_ceil(28)).clamp(1, MAX_IMAGE_TOKENS)
        }
        None => UNKNOWN_IMAGE_TOKENS,
    }
}

/// The tokens of an image block of Anthropic or OpenAI, or `None` for anything else.
fn image_block_tokens(block: &Map<String, Value>) -> Option<u64> {
    let link = match block.get("type")?.as_str()? {
        "image" => return Some(tokens_of(block.get("source")?["data"].as_str())),
        "image_url" => block.get("image_url")?["url"].as_str(),
        "input_image" => block.get("image_url").and_then(Value::as_str),
        _ => return None,
    };
    let data = link.and_then(|link| link.strip_prefix("data:")?.split_once(";base64,"));
    Some(tokens_of(data.map(|(_, data)| data)))
}

/// A copy of a message without its images, and the tokens of those images.
pub fn without_images(value: &Value) -> (Value, u64) {
    let mut tokens = 0;
    let copy = copy_without(value, &mut tokens);
    (copy, tokens)
}

fn copy_without(value: &Value, tokens: &mut u64) -> Value {
    match value {
        Value::Array(items) => items
            .iter()
            .map(|item| copy_without(item, tokens))
            .collect(),
        Value::Object(map) => match image_block_tokens(map) {
            Some(image) => {
                *tokens += image;
                Value::Null
            }
            None => map
                .iter()
                .map(|(key, item)| (key.clone(), copy_without(item, tokens)))
                .collect::<Map<_, _>>()
                .into(),
        },
        other => other.clone(),
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;
    use serde_json::json;

    /// A PNG of the given size whose data is `padding` bytes long.
    pub fn png(width: u32, height: u32, padding: usize) -> String {
        let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
        bytes.extend(width.to_be_bytes());
        bytes.extend(height.to_be_bytes());
        bytes.extend(vec![7; padding]);
        STANDARD.encode(bytes)
    }

    fn jpeg(width: u16, height: u16, metadata: usize) -> String {
        let mut bytes = b"\xff\xd8\xff\xe1".to_vec();
        bytes.extend((metadata as u16 + 2).to_be_bytes());
        bytes.extend(vec![1; metadata]);
        bytes.extend(b"\xff\xc2\0\x11\x08");
        bytes.extend(height.to_be_bytes());
        bytes.extend(width.to_be_bytes());
        STANDARD.encode(bytes)
    }

    #[test]
    fn images_cost_what_the_documentation_says() {
        // platform.claude.com, "Resolution and token cost", read on 2027-01-02.
        for (width, height, tokens) in [
            (200, 200, 64),
            (1000, 1000, 1296),
            (1920, 1080, 2691),
            (2000, 1500, 3888),
            (3840, 2160, 4784),
        ] {
            assert_eq!(tokens_of(Some(&png(width, height, 9))), tokens);
            let jpeg = jpeg(width as u16, height as u16, 60_000);
            assert_eq!(tokens_of(Some(&jpeg)), tokens);
        }
    }

    #[test]
    fn a_broken_or_linked_image_gets_the_default() {
        for data in ["", "%%%%", "UklGRg==", &png(1, 1, 0)[..8], "/9j/4QAA"] {
            assert_eq!(tokens_of(Some(data)), UNKNOWN_IMAGE_TOKENS, "{data}");
        }
        let linked =
            json!({"type": "image", "source": {"type": "url", "url": "https://x.test/a.png"}});
        assert_eq!(without_images(&linked), (Value::Null, UNKNOWN_IMAGE_TOKENS));
    }

    #[test]
    fn finds_images_of_both_providers_and_keeps_everything_else() {
        let data = png(280, 280, 90_000); // 100 tokens
        let link = format!("data:image/png;base64,{data}");
        let text = json!({"type": "text", "text": "look"});
        let source = json!({"type": "base64", "data": data});
        let message = json!({"role": "user", "content": [
            text,
            {"type": "tool_result", "content": [{"type": "image", "source": source}, text]},
            {"type": "image_url", "image_url": {"url": link}},
            {"type": "input_image", "image_url": link},
        ]});
        let (copy, tokens) = without_images(&message);
        assert_eq!(tokens, 300);
        assert_eq!(
            copy,
            json!({"role": "user", "content": [text, {"type": "tool_result", "content": [null, text]}, null, null]})
        );
    }
}
