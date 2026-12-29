mod cli;
mod transport;
mod tts;

use base64::{engine::general_purpose::STANDARD, write::EncoderWriter};
use serde_json::{Value, json};
use std::io::{self, Read, Write};

const RATE: u32 = 24_000;
const MAX_FRAME: usize = 4 << 20;
const PREFIX: &str = "{\"result\":{\"audio\":\"";
const SUFFIX: &str = "\",\"rate\":24000}}";
const RPC_PCM: usize = ((MAX_FRAME - PREFIX.len() - SUFFIX.len()) / 4 * 3) & !1;
const DEFAULT_VOICE: &str = "shitova.us";
type Result<T> = std::result::Result<T, String>;

fn main() {
    let voices: Value =
        serde_json::from_str(include_str!("voices.json")).expect("invalid embedded voice catalog");
    if std::env::args_os().len() > 1 {
        cli::run(&voices);
        return;
    }
    if let Err(e) = serve(io::stdin().lock(), io::stdout().lock(), &voices) {
        eprintln!("station-voice: {e}");
        std::process::exit(1);
    }
}

fn read_frame(input: &mut impl Read) -> io::Result<Value> {
    let mut h = [0; 4];
    input.read_exact(&mut h)?;
    let n = u32::from_le_bytes(h) as usize;
    if !(1..=MAX_FRAME).contains(&n) {
        return Err(io::Error::other("некорректная длина кадра плагина"));
    }
    let mut data = vec![0; n];
    input.read_exact(&mut data)?;
    let v: Value = serde_json::from_slice(&data)?;
    if !v.is_object() || !(v["method"].is_string() || v["method"].is_null()) {
        return Err(io::Error::other("некорректный JSON плагина"));
    }
    Ok(v)
}

fn write_frame(out: &mut impl Write, data: &[u8]) -> io::Result<()> {
    if data.len() > MAX_FRAME {
        return Err(io::Error::other("ответ плагина слишком большой"));
    }
    out.write_all(&(data.len() as u32).to_le_bytes())?;
    out.write_all(data)?;
    out.flush()
}

fn speak(p: Option<&Value>, voices: &Value) -> Result<Vec<u8>> {
    let invalid = "Некорректный запрос озвучки";
    let p = p.ok_or(invalid)?;
    if !(p.is_object() || p.is_null()) {
        return Err(invalid.into());
    }
    let field = |key: &str| {
        if p[key].is_null() {
            Ok("")
        } else {
            p[key].as_str().ok_or(invalid)
        }
    };
    let speed = if p["speed"].is_null() {
        1.
    } else {
        p["speed"].as_f64().ok_or(invalid)?
    };
    tts::synthesize(
        field("text")?,
        field("voice")?,
        field("language")?,
        speed,
        voices,
        tts::Limits::rpc(),
        None,
    )
}

fn write_audio(out: &mut impl Write, pcm: &[u8]) -> io::Result<()> {
    if pcm.len() > RPC_PCM {
        return Err(io::Error::other("ответ плагина слишком большой"));
    }
    let size = PREFIX.len() + pcm.len().div_ceil(3) * 4 + SUFFIX.len();
    out.write_all(&(size as u32).to_le_bytes())?;
    out.write_all(PREFIX.as_bytes())?;
    // No second, full-size Base64 allocation. Only publish a complete synthesis.
    let mut encoder = EncoderWriter::new(&mut *out, &STANDARD);
    encoder.write_all(pcm)?;
    let out = encoder.finish()?;
    out.write_all(SUFFIX.as_bytes())?;
    out.flush()
}

fn serve(mut input: impl Read, mut out: impl Write, voices: &Value) -> io::Result<()> {
    let first = read_frame(&mut input)?;
    if first["method"] != "init" {
        return Err(io::Error::other("ожидался кадр init"));
    }
    if first["params"]["api"] != 1 {
        return Err(io::Error::other("неподдерживаемый протокол плагина"));
    }
    write_frame(&mut out, br#"{"result":{"api":1,"tools":[]}}"#)?;
    loop {
        let call = match read_frame(&mut input) {
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(()),
            other => other?,
        };
        let reply = match call["method"].as_str().unwrap_or_default() {
            "shutdown" => return Ok(()),
            "tts.voices" => json!({"result":voices}).to_string(),
            "tts.speak" => match speak(call.get("params"), voices) {
                Ok(pcm) => {
                    write_audio(&mut out, &pcm)?;
                    continue;
                }
                Err(e) => json!({"error":e}).to_string(),
            },
            _ => r#"{"result":null}"#.into(),
        };
        write_frame(&mut out, reply.as_bytes())?;
    }
}

#[test]
fn audio_frame_length_and_payload() {
    use base64::Engine;
    for n in [2, 4, 6, 8192, RPC_PCM] {
        let pcm = vec![173; n];
        let mut data = Vec::new();
        write_audio(&mut data, &pcm).unwrap();
        assert_eq!(
            u32::from_le_bytes(data[..4].try_into().unwrap()) as usize,
            data.len() - 4
        );
        assert!(data.len() <= MAX_FRAME + 4);
        let v: Value = serde_json::from_slice(&data[4..]).unwrap();
        assert_eq!(v["result"]["rate"], RATE);
        assert_eq!(
            STANDARD
                .decode(v["result"]["audio"].as_str().unwrap())
                .unwrap(),
            pcm
        );
    }
    let mut empty = Vec::new();
    assert!(write_audio(&mut empty, &vec![0; RPC_PCM + 2]).is_err());
    assert!(empty.is_empty());
}
