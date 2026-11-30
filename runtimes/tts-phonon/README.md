# Phonon text-to-speech

The `tts-phonon` CPU image runs [Gradium's `ptts` engine](https://github.com/gradium-ai/xn-ptts)
offline. Install `phonon-31m-en-q8` and assign it to `speech.synthesize`.
The English profile includes the checkpoint's default voice (empty `voice_id`)
and the named voices `Easton` and `Zoey`. The model and voices are downloaded
as verified profile artifacts, not embedded in the runtime image.

The worker loads `/model` once and emits 24 kHz mono `s16le` PCM as the model
generates it. The Q8 checkpoint uses `config.json`, `tokenizer.json`,
`model.q8.gguf`, and `default-voice.safetensors`. The daemon passes a JSON
array of named voice IDs in `AILERON_PHONON_VOICES`, derived from the profile's
verified `voice-<voice_id>.safetensors` artifacts. Other files are ignored.
