use crate::{DEFAULT_VOICE, RATE, tts};
use serde_json::Value;
use std::{
    fs::File,
    io::{self, Seek, Write},
    process::exit,
};

fn usage(reason: &str) -> ! {
    eprintln!(
        "{reason}\nstation-voice -tts ТЕКСТ [-voice {DEFAULT_VOICE}] [-lang ru] [-speed 0.5..2.0] [-out station-voice.wav]"
    );
    exit(if reason.is_empty() { 0 } else { 2 })
}

pub fn run(voices: &Value) {
    let mut args = std::env::args().skip(1);
    let mut text = String::new();
    let mut voice = DEFAULT_VOICE.to_owned();
    let mut lang = "ru".to_owned();
    let mut speed = 1.;
    let mut path = "station-voice.wav".to_owned();
    while let Some(arg) = args.next() {
        if !arg.starts_with('-') || arg == "--" || arg == "-" {
            break;
        }
        let flag = arg.strip_prefix("--").unwrap_or(&arg[1..]);
        let (key, val) = flag
            .split_once('=')
            .map_or((flag, None), |(k, v)| (k, Some(v.to_owned())));
        if matches!(key, "h" | "help") {
            usage("");
        }
        let value = val
            .or_else(|| args.next())
            .unwrap_or_else(|| usage("Укажите значение параметра"));
        match key {
            "tts" => text = value,
            "voice" => voice = value,
            "lang" => lang = value,
            "speed" => {
                speed = value
                    .parse()
                    .unwrap_or_else(|_| usage("Некорректная скорость"))
            }
            "out" => path = value,
            _ => usage("Неизвестный параметр"),
        }
    }
    if text.trim().is_empty() {
        usage("укажите -tts «текст»");
    }
    let result = save_wav(std::path::Path::new(&path), |file| {
        tts::synthesize(
            &text,
            &voice,
            &lang,
            speed,
            voices,
            tts::Limits::cli(),
            Some(file),
        )
        .map(|_| ())
    });
    match result {
        Ok(n) => eprintln!("OK: {path} ({n} байт PCM, {RATE} Гц)"),
        Err(e) => {
            eprintln!("station-voice: {e}");
            exit(1);
        }
    }
}

// Do not replace an existing WAV if a later TTS chunk fails.
fn save_wav(
    path: &std::path::Path,
    synthesize: impl FnOnce(&mut File) -> Result<(), String>,
) -> Result<u32, String> {
    // A crash can leave a temporary file behind. PID reuse must not block
    // later exports, and we must not remove another process's temporary file.
    let mut nonce = [0; 8];
    getrandom::fill(&mut nonce).map_err(|e| e.to_string())?;
    let temp = path.with_file_name(format!(
        ".station-voice-{:016x}.tmp",
        u64::from_be_bytes(nonce)
    ));
    let mut file = File::create_new(&temp).map_err(|e| e.to_string())?;
    let result = (|| -> io::Result<u32> {
        write_header(&mut file, 0)?;
        synthesize(&mut file).map_err(io::Error::other)?;
        let n = u32::try_from(file.stream_position()? - 44).map_err(io::Error::other)?;
        file.rewind()?;
        write_header(&mut file, n)?;
        file.flush()?;
        drop(file);
        std::fs::rename(&temp, path)?;
        Ok(n)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(temp);
    }
    result.map_err(|e| e.to_string())
}

fn write_header(mut out: impl Write, n: u32) -> io::Result<()> {
    out.write_all(b"RIFF")?;
    out.write_all(&(36 + n).to_le_bytes())?;
    out.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x01\0")?;
    out.write_all(&RATE.to_le_bytes())?;
    out.write_all(&(RATE * 2).to_le_bytes())?;
    out.write_all(b"\x02\0\x10\0data")?;
    out.write_all(&n.to_le_bytes())
}

#[test]
fn wav_header() {
    let mut bytes = Vec::new();
    write_header(&mut bytes, 2).unwrap();
    bytes.extend([1, 2]);
    assert_eq!(bytes.len(), 46);
    assert_eq!(bytes[24..28], 24000u32.to_le_bytes());
    assert_eq!(&bytes[40..], &[2, 0, 0, 0, 1, 2]);
}

#[test]
fn wav_published_only_on_success() {
    let path = std::env::temp_dir().join(format!("test-voice-{}.wav", std::process::id()));
    save_wav(&path, |f| f.write_all(&[1, 2]).map_err(|e| e.to_string())).unwrap();
    assert!(save_wav(&path, |_| Err("interrupted".into())).is_err());
    let data = std::fs::read(&path).unwrap();
    assert_eq!(&data[40..], &[2, 0, 0, 0, 1, 2]);
    std::fs::remove_file(path).unwrap();
}
