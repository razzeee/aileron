use super::{AudioFormat, CancellationToken, PhraseSynthesizer};
use anyhow::{Context, Result, bail};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::runtime::Runtime;

fn output_format() -> AudioFormat {
    AudioFormat {
        sample_rate: 48000,
        channels: 1,
        sample_format: "s16le".into(),
    }
}

pub(crate) struct SpielSpeaker {
    child: Child,
    input: ChildStdin,
    output: ChildStdout,
    runtime: Runtime,
}

impl SpielSpeaker {
    pub(crate) fn new() -> Result<Self> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let mut child = {
            let _entered = runtime.enter();
            let format = output_format();
            let caps = format!(
                "audio/x-raw,format={},rate={},channels={}",
                format.sample_format.to_ascii_uppercase(),
                format.sample_rate,
                format.channels
            );
            Command::new("python3")
                .args(["-c", include_str!("spiel.py"), &caps])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .kill_on_drop(true)
                .spawn()
                .context("Could not start desktop speech (Python 3 and PyGObject required)")?
        };
        Ok(Self {
            input: child.stdin.take().unwrap(),
            output: child.stdout.take().unwrap(),
            child,
            runtime,
        })
    }
}

impl PhraseSynthesizer for SpielSpeaker {
    fn synthesize(
        &mut self,
        phrase: &str,
        cancel: &CancellationToken,
        receive: &mut dyn FnMut(AudioFormat, Arc<[u8]>) -> Result<()>,
    ) -> Result<()> {
        let format = output_format();
        self.runtime.block_on(async {
            let stream = async {
                let line = serde_json::to_string(phrase)? + "\n";
                self.input.write_all(line.as_bytes()).await?;
                read_phrase(&mut self.output, &format, receive).await
            };
            tokio::select! {
                result = stream => result,
                _ = async {
                    while !cancel.is_cancelled() {
                        tokio::time::sleep(Duration::from_millis(20)).await;
                    }
                } => bail!("speech synthesis cancelled"),
            }
        })
    }

    fn cancel(&mut self) -> Result<()> {
        self.runtime.block_on(self.child.kill())?;
        Ok(())
    }
}

async fn read_phrase(
    output: &mut (impl AsyncRead + Unpin),
    format: &AudioFormat,
    receive: &mut dyn FnMut(AudioFormat, Arc<[u8]>) -> Result<()>,
) -> Result<()> {
    let mut received_audio = false;
    loop {
        let size = output
            .read_i32_le()
            .await
            .context("Spiel speech output ended unexpectedly")?;
        if size < 0 {
            anyhow::ensure!(size >= -4096, "Invalid Spiel error frame");
            let mut message = vec![0; (-size) as usize];
            output.read_exact(&mut message).await?;
            bail!("Desktop speech: {}", String::from_utf8_lossy(&message));
        }
        let size = size as usize;
        if size == 0 {
            anyhow::ensure!(received_audio, "Desktop speech returned no audio");
            return Ok(());
        }
        anyhow::ensure!(size.is_multiple_of(2), "Incomplete speech sample");
        let mut remaining = size;
        while remaining > 0 {
            let mut pcm = vec![0; remaining.min(super::audio::MAX_AUDIO_CHUNK_BYTES)];
            output.read_exact(&mut pcm).await?;
            remaining -= pcm.len();
            receive(format.clone(), pcm.into())?;
            received_audio = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn empty_phrase_is_an_error() {
        let end = 0_i32.to_le_bytes();
        let result = read_phrase(
            &mut end.as_slice(),
            &output_format(),
            &mut |_, _| unreachable!(),
        )
        .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Desktop speech returned no audio"
        );
    }

    #[test]
    #[ignore = "requires libspiel and a desktop speech provider on the session bus"]
    fn desktop_voice_streams_two_consecutive_phrases() {
        let mut speaker = SpielSpeaker::new().unwrap();
        let cancel = CancellationToken::default();
        for phrase in ["First phrase.", "Second phrase."] {
            let mut heard_audio = false;
            speaker
                .synthesize(phrase, &cancel, &mut |format, pcm| {
                    format.validate_chunk(&pcm)?;
                    heard_audio |= pcm.iter().any(|byte| *byte != 0);
                    Ok(())
                })
                .unwrap();
            assert!(heard_audio);
        }
    }
}
