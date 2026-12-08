//! Run the production recognizer on little-endian 16 kHz mono PCM test clips.
use anyhow::{Context, Result, ensure};
use mercury_native_speech::{Recognizer, wake_command};
use std::{path::Path, time::Instant};

fn main() -> Result<()> {
    let mut args = std::env::args().skip(1);
    let model = args
        .next()
        .context("usage: wake_probe MODEL_DIR PHRASE CLIP.pcm ...")?;
    let phrase = args.next().context("missing wake phrase")?;
    let now = Instant::now();
    let mut recognizer = Recognizer::load(Path::new(&model))?;
    eprintln!("Model load: {} ms", now.elapsed().as_millis());
    for file in args {
        let bytes = std::fs::read(&file)?;
        ensure!(bytes.len() % 2 == 0, "Odd PCM byte length: {file}");
        let pcm: Vec<_> = bytes
            .chunks_exact(2)
            .map(|s| i16::from_le_bytes([s[0], s[1]]))
            .collect();
        let now = Instant::now();
        let text = recognizer.transcribe(&pcm, "en", || false)?;
        println!(
            "{}",
            serde_json::json!({
                "clip": file, "ms": now.elapsed().as_millis(), "hit": wake_command(&phrase, &text).is_some(), "text": text
            })
        );
    }
    Ok(())
}
