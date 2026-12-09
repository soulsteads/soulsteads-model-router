//! Bounded single-clip input for the managed audio embedding route.

use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;

pub(crate) const CAPABILITY: &str = "embedding_audio";
const SAMPLE_RATE: usize = 16_000;
const HEADER_BYTES: usize = 44;
const MAX_BYTES: usize = HEADER_BYTES + 30 * SAMPLE_RATE * 2;

/// Validate an inline clip before routing it. Only the canonical 44-byte PCM
/// WAV layout is accepted: no URLs, optional chunks, or decoder negotiation.
pub(crate) fn context_tokens(input: &Value) -> Option<u32> {
    let input = input.as_object()?;
    if input.len() != 2 || input.get("type")?.as_str()? != "input_audio" {
        return None;
    }
    let audio = input.get("input_audio")?.as_object()?;
    if audio.len() != 2 || audio.get("format")?.as_str()? != "wav" {
        return None;
    }
    let data = audio.get("data")?.as_str()?;
    if data.len() > MAX_BYTES.div_ceil(3) * 4 {
        return None;
    }
    let bytes = STANDARD.decode(data).ok()?;
    if !(HEADER_BYTES + 2..=MAX_BYTES).contains(&bytes.len())
        || !bytes.starts_with(b"RIFF")
        || &bytes[8..40]
            != b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\x00\x7d\0\0\x02\0\x10\0data"
        || u32::from_le_bytes(bytes[4..8].try_into().ok()?) as usize != bytes.len() - 8
    {
        return None;
    }
    let pcm_len = bytes.len() - HEADER_BYTES;
    if pcm_len % 2 != 0 || u32::from_le_bytes(bytes[40..44].try_into().ok()?) as usize != pcm_len {
        return None;
    }
    // Conservative admission estimate: one context token per 10 ms of PCM.
    Some((pcm_len / 2).div_ceil(SAMPLE_RATE / 100) as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use serde_json::{Value, json};

    fn wav(samples: usize) -> Vec<u8> {
        let size = (samples * 2) as u32;
        let mut bytes = b"RIFF".to_vec();
        bytes.extend((36 + size).to_le_bytes());
        bytes.extend(b"WAVEfmt \x10\0\0\0\x01\0\x01\0\x80\x3e\0\0\x00\x7d\0\0\x02\0\x10\0data");
        bytes.extend(size.to_le_bytes());
        bytes.resize(44 + size as usize, 0);
        bytes
    }

    fn input(wav: &[u8]) -> Value {
        json!({"type":"input_audio","input_audio":{"format":"wav","data":STANDARD.encode(wav)}})
    }

    #[test]
    fn audio_embedding_accepts_canonical_pcm_and_bounds_duration() {
        assert_eq!(context_tokens(&input(&wav(16_000))), Some(100));
        assert_eq!(context_tokens(&input(&wav(480_000))), Some(3000));
        assert_eq!(context_tokens(&input(&wav(480_001))), None);
        assert_eq!(context_tokens(&input(&wav(0))), None);
    }

    #[test]
    fn audio_embedding_rejects_bad_format_and_lengths() {
        for offset in [0, 4, 8, 12, 16, 20, 22, 24, 28, 32, 34, 36, 40] {
            let mut bytes = wav(160);
            bytes[offset] ^= 1;
            assert_eq!(context_tokens(&input(&bytes)), None, "offset {offset}");
        }
    }

    #[test]
    fn audio_embedding_has_no_url_or_batch_input() {
        assert_eq!(context_tokens(&json!([input(&wav(16))])), None);
        assert_eq!(
            context_tokens(
                &json!({"type":"input_audio","input_audio":{"url":"https://example.invalid/clip.wav","format":"wav"}})
            ),
            None
        );
        let mut extra = input(&wav(16));
        extra["input_audio"]["url"] = json!("https://example.invalid/clip.wav");
        assert_eq!(context_tokens(&extra), None);
        extra["input_audio"] = json!({"format":"mp3","data":"abc"});
        assert_eq!(context_tokens(&extra), None);
    }
}
