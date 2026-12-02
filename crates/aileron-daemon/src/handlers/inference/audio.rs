use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde_json::Value;

pub(super) const MAX_PARTS: usize = 8;
pub(super) const MAX_SAMPLES: usize = 30 * 16000;

fn replay_parts(context: &Value) -> impl Iterator<Item = &Value> {
    std::iter::once(context)
        .chain(
            context["rounds"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|round| &round["followup"]),
        )
        .flat_map(|turn| turn["input"].as_array().into_iter().flatten())
        .flat_map(|message| message["content"].as_array().into_iter().flatten())
}

pub(super) fn reserve_replay_media(
    context: &Value,
    budget: &mut super::MediaBudget<'_>,
) -> Result<(), String> {
    for part in replay_parts(context) {
        let encoded = match part["type"].as_str() {
            Some("input_image") => &part["image"],
            Some("input_audio") => &part["audio"],
            _ => continue,
        };
        let encoded = encoded.as_str().ok_or("missing stored media")?;
        budget.reserve_media_payload(encoded.len() / 4 * 3)?;
    }
    Ok(())
}

pub(super) fn validated_replay_media(context: &Value) -> Result<super::MediaKinds, String> {
    let mut count = 0;
    let mut samples = 0;
    let mut image = false;
    for part in replay_parts(context) {
        image |= part["type"] == "input_image";
        if part["type"] == "input_audio" {
            count += 1;
            let encoded = part["audio"].as_str().ok_or("missing stored audio")?;
            samples += wav_samples(&STANDARD.decode(encoded).map_err(|e| e.to_string())?)?;
            if count > MAX_PARTS || samples > MAX_SAMPLES {
                return Err("tool conversation exceeds audio prompt limits".into());
            }
        }
    }
    Ok(super::MediaKinds {
        image,
        audio: count > 0,
    })
}

pub(super) fn wav_samples(wav: &[u8]) -> Result<usize, String> {
    let invalid = "expected a nonempty mono 16 kHz PCM16 WAV";
    if wav.len() < 12
        || &wav[..4] != b"RIFF"
        || &wav[8..12] != b"WAVE"
        || u32::from_le_bytes(wav[4..8].try_into().unwrap()) as usize != wav.len() - 8
    {
        return Err(invalid.into());
    }
    let mut chunks = &wav[12..];
    let mut format = false;
    let mut samples = None;
    while !chunks.is_empty() {
        let header = chunks.get(..8).ok_or(invalid)?;
        let len = u32::from_le_bytes(header[4..].try_into().unwrap()) as usize;
        let payload = &chunks[8..];
        let chunk = payload.get(..len).ok_or(invalid)?;
        match &header[..4] {
            b"fmt " => {
                const MONO_PCM_16_BIT_16_KHZ: &[u8] =
                    &[1, 0, 1, 0, 128, 62, 0, 0, 0, 125, 0, 0, 2, 0, 16, 0];
                if format
                    || !chunk.starts_with(MONO_PCM_16_BIT_16_KHZ)
                    || !(len == 16
                        || (len >= 18
                            && usize::from(u16::from_le_bytes([chunk[16], chunk[17]])) == len - 18))
                {
                    return Err(invalid.into());
                }
                format = true;
            }
            b"data" => {
                if !format || samples.is_some() || len == 0 || !len.is_multiple_of(2) {
                    return Err(invalid.into());
                }
                samples = Some(len / 2);
            }
            _ => {}
        }
        chunks = payload
            .get(len.checked_add(len % 2).ok_or(invalid)?..)
            .ok_or(invalid)?;
    }
    samples.ok_or_else(|| invalid.into())
}
