use std::path::Path;

use aileron_runtime::{Request, send, serve_requests, terminal_error};
use anyhow::{Context, Result, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use ptts::checkpoint::{Checkpoint, ResolveOptions};
use ptts::preprocess::Lang;
use ptts::synth::{DeviceKind, Quant, SpeechOptions, Synth};
use serde_json::{Value, json};

fn main() -> Result<()> {
    let dir = std::env::var_os("MODEL_DIR").unwrap_or_else(|| "/model".into());
    let dir = Path::new(&dir);
    let checkpoint = Checkpoint::resolve(
        dir,
        ResolveOptions {
            quant: Quant::Q80,
            weights: Some("model.q8.gguf"),
        },
    )?;
    let mut synth = checkpoint
        .builder(Lang::En)
        .device(DeviceKind::Cpu)
        .build()?;
    synth.add_voice_file("default", &dir.join("default-voice.safetensors"))?;
    let voices = std::env::var("AILERON_PHONON_VOICES").unwrap_or_else(|_| "[]".into());
    for id in serde_json::from_str::<Vec<String>>(&voices)? {
        ensure!(
            !id.is_empty() && id != "default" && !id.contains(['/', '\\']),
            "Invalid named voice ID {id:?}"
        );
        synth.add_voice_file(&id, &dir.join(format!("voice-{id}.safetensors")))?;
    }
    serve_requests("aileron-tts-phonon", |req| synthesize(&synth, req))
}

fn validated_phrase(req: &Request) -> std::result::Result<&str, Value> {
    if req.request_type != "synthesize" {
        return Err(terminal_error(
            &req.id,
            "unsupported_request",
            "This runtime only supports synthesis",
        ));
    }
    let text = req.text.as_deref().unwrap_or_default();
    if text.trim().is_empty() || text.contains('\0') || text.len() > 16 * 1024 {
        return Err(terminal_error(
            &req.id,
            "invalid_input",
            "Expected a non-empty phrase of at most 16 KiB without NUL characters",
        ));
    }
    let language = req.language_hint.as_deref().unwrap_or_default().trim();
    let primary = language.split(['-', '_']).next().unwrap_or_default();
    if !language.is_empty()
        && !["en", "eng"]
            .iter()
            .any(|tag| primary.eq_ignore_ascii_case(tag))
    {
        return Err(terminal_error(
            &req.id,
            "unsupported_language",
            "This profile supports English only",
        ));
    }
    Ok(text)
}

fn synthesize(synth: &Synth, req: Request) -> Result<()> {
    let text = match validated_phrase(&req) {
        Ok(text) => text,
        Err(reply) => return send(reply),
    };
    let mut options = SpeechOptions::default();
    if let Some(voice) = req.voice_id.as_ref().filter(|v| !v.is_empty()) {
        if !synth.voices().contains(voice) {
            return send(terminal_error(
                &req.id,
                "invalid_input",
                "Unknown voice_id for this profile",
            ));
        }
        options = options.voice(voice);
    }
    let stream = synth
        .stream_with(text, &options)
        .context("starting speech synthesis")?;
    stream_audio(&req.id, stream.sample_rate(), stream, send)
}

fn stream_audio(
    id: &str,
    sample_rate: u32,
    stream: impl IntoIterator<Item = ptts::Result<Vec<f32>>>,
    mut emit: impl FnMut(Value) -> Result<()>,
) -> Result<()> {
    ensure!(
        sample_rate == 24_000,
        "Expected 24 kHz Phonon audio, got {sample_rate} Hz"
    );
    let mut sent_audio = false;
    for samples in stream {
        // The protocol limits decoded chunks to 256 KiB of whole PCM frames.
        for frames in samples?.chunks(128 * 1024) {
            let mut pcm = Vec::with_capacity(2 * frames.len());
            ensure!(
                frames.iter().all(|s| s.is_finite()),
                "Phonon returned a non-finite sample"
            );
            ptts::wav::write_samples(&mut pcm, frames)?;
            let mut event = json!({"id": id, "audio": STANDARD.encode(pcm)});
            if !sent_audio {
                event["sample_rate"] = sample_rate.into();
                event["sample_format"] = "s16le".into();
                event["channels"] = 1.into();
            }
            emit(event)?;
            sent_audio = true;
        }
    }
    ensure!(sent_audio, "Phonon produced no audio for this phrase");
    emit(json!({"id": id, "audio": "", "done": true}))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn generate_request_gets_a_terminal_unsupported_request_error() {
        let req = serde_json::from_value(json!({
            "id": "request-1", "type": "generate", "prompt": "Hello"
        }))
        .unwrap();
        let reply = validated_phrase(&req).unwrap_err();
        assert_eq!(reply["id"], "request-1");
        assert_eq!(reply["error"], "unsupported_request");
        assert_eq!(reply["done"], true);
    }

    #[test]
    fn unsupported_sample_rate_emits_no_audio() {
        let error = stream_audio("phrase", 16_000, [Ok(vec![0.0])], |_| {
            panic!("unexpected audio")
        })
        .unwrap_err();
        assert!(error.to_string().contains("24 kHz"));
    }

    #[test]
    fn emits_pcm_before_asking_for_more_samples() {
        let emitted = Cell::new(0);
        let samples = (0..2).map(|index| {
            assert_eq!(emitted.get(), index);
            Ok(vec![0.0, 1.0])
        });
        stream_audio("phrase", 24_000, samples, |event| {
            let index = emitted.get();
            assert_eq!(event["id"], "phrase");
            if index < 2 {
                assert_eq!(
                    STANDARD.decode(event["audio"].as_str().unwrap())?,
                    [0, 0, 255, 127]
                );
                if index == 0 {
                    assert_eq!(event["sample_rate"], 24_000);
                    assert_eq!(event["channels"], 1);
                    assert_eq!(event["sample_format"], "s16le");
                }
            } else {
                assert_eq!(event["audio"], "");
                assert_eq!(event["done"], true);
            }
            emitted.set(index + 1);
            Ok(())
        })
        .unwrap();
        assert_eq!(emitted.get(), 3);
    }
}
