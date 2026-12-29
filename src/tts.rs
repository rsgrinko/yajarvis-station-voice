use crate::{DEFAULT_VOICE, Result, transport};
use serde_json::{Value, json};
use std::{
    io::{self, Write},
    time::{Duration, Instant},
};
use tungstenite::{Message, WebSocket, error::ProtocolError, protocol::frame::coding::CloseCode};

const CHUNK: usize = 700;
const MAX_PCM: usize = crate::RATE as usize * 2 * 600;

#[derive(Clone, Copy)]
pub struct Limits {
    deadline: Instant,
    max_pcm: usize,
}
impl Limits {
    pub fn rpc() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(50),
            max_pcm: crate::RPC_PCM,
        }
    }
    pub fn cli() -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(600),
            max_pcm: MAX_PCM,
        }
    }
}

#[derive(Debug)]
enum Failure {
    Disconnected(String),
    Timeout,
    InvalidAudio,
    TooLarge,
    Rejected(String),
    Unattributed(String),
    Protocol(String),
    Output(String),
}
impl std::fmt::Display for Failure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Disconnected(s)
            | Self::Output(s)
            | Self::Rejected(s)
            | Self::Unattributed(s)
            | Self::Protocol(s) => s,
            Self::Timeout => "Синтез Яндекса не ответил вовремя",
            Self::InvalidAudio => "Синтез Яндекса вернул пустой или неполный звук",
            Self::TooLarge => "Синтез Яндекса вернул слишком длинную речь",
        })
    }
}
impl std::error::Error for Failure {}
impl Failure {
    fn closed(code: Option<CloseCode>) -> Self {
        match code {
            None
            | Some(CloseCode::Normal | CloseCode::Away | CloseCode::Restart | CloseCode::Status) => {
                Self::Disconnected("Синтез Яндекса закрыл соединение".into())
            }
            Some(CloseCode::Size) => Self::TooLarge,
            Some(code) => Self::Rejected(format!(
                "Синтез Яндекса отклонил запрос (WebSocket {})",
                u16::from(code)
            )),
        }
    }
}
impl From<tungstenite::Error> for Failure {
    fn from(error: tungstenite::Error) -> Self {
        use io::ErrorKind;
        use tungstenite::Error;
        match error {
            Error::Io(ref e) if matches!(e.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                Self::Timeout
            }
            Error::Io(ref e)
                if matches!(
                    e.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::BrokenPipe
                        | ErrorKind::UnexpectedEof
                        | ErrorKind::NotConnected
                ) =>
            {
                Self::Disconnected(format!("Обрыв соединения с синтезом Яндекса: {e}"))
            }
            Error::ConnectionClosed
            | Error::AlreadyClosed
            | Error::Protocol(ProtocolError::ResetWithoutClosingHandshake) => Self::closed(None),
            Error::Capacity(_) | Error::WriteBufferFull(_) => Self::TooLarge,
            _ => Self::Protocol(format!("Ошибка WebSocket синтеза Яндекса: {error}")),
        }
    }
}

type AudioResult<T> = std::result::Result<T, Failure>;

impl Limits {
    fn check(self) -> AudioResult<()> {
        if Instant::now() >= self.deadline {
            Err(Failure::Timeout)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests;

fn lang_tag(language: &str) -> &'static str {
    match language
        .trim()
        .split(['-', '_'])
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
        .as_str()
    {
        "en" => "en-US",
        "tr" => "tr-TR",
        "uk" => "uk-UA",
        "kk" => "kk-KZ",
        _ => "ru-RU",
    }
}

fn parts(text: &str) -> Vec<&str> {
    let text = text.trim();
    let text = &text[..text.char_indices().nth(8000).map_or(text.len(), |(i, _)| i)];
    let text = text.trim();
    let mut out = Vec::new();
    let mut start = 0;
    let mut count = 0;
    let mut end = 0;
    for sentence in text.split_inclusive(['.', '!', '?', '…', '\n']) {
        let n = sentence.chars().count();
        if n + count > CHUNK {
            let current = text[start..end].trim();
            if !current.is_empty() {
                out.push(current);
            }
            count = 0;
            start = end;
        }
        end += sentence.len();
        if n <= CHUNK {
            count += n;
            continue;
        }
        let mut rest = sentence.trim();
        let separators = [' ', ',', ';'];
        while let Some((limit, _)) = rest.char_indices().nth(CHUNK) {
            let cut = rest[..limit]
                .char_indices()
                .skip(CHUNK / 2 + 1)
                .filter(|(_, c)| separators.contains(c))
                .last()
                .map_or(limit, |(idx, _)| idx + 1);
            out.push(rest[..cut].trim());
            rest = rest[cut..].trim_start_matches(separators);
        }
        if !rest.trim().is_empty() {
            out.push(rest.trim());
        }
        start = end;
    }
    if !text[start..].trim().is_empty() {
        out.push(text[start..].trim());
    }
    out
}

fn message_id() -> Result<String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|e| e.to_string())?;
    let hex = format!("{:032x}", u128::from_be_bytes(bytes));
    Ok(format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    ))
}

fn uint(value: &Value) -> Option<u32> {
    if let Some(s) = value.as_str() {
        return s.parse().ok();
    }
    let n = value.as_f64()?;
    (n.fract() == 0. && (0.0..=u32::MAX as f64).contains(&n)).then_some(n as u32)
}

#[derive(Default)]
struct Chunk {
    limit: usize,
    stream: Option<u32>,
    pcm: Vec<u8>,
}

impl Chunk {
    fn accept(&mut self, msg: Message, id: &str, voice: &str) -> AudioResult<bool> {
        match msg {
            Message::Text(text) => {
                let Ok(v) = serde_json::from_str::<Value>(&text) else {
                    return Ok(false);
                };
                let ctrl = &v["streamcontrol"];
                if ctrl.is_object() {
                    return Ok(
                        (ctrl.get("action").is_none() || uint(&ctrl["action"]) == Some(0))
                            && self.stream.is_some()
                            && self.stream == uint(&ctrl["streamId"]),
                    );
                }
                let directive = &v["directive"];
                let h = &directive["header"];
                match h["name"].as_str() {
                    Some("Speak") if h["refMessageId"] == id => {
                        if let Some(sid) = uint(&h["streamId"]) {
                            self.stream = Some(sid);
                        }
                    }
                    Some("EventException" | "Error") => {
                        let reference = h["refMessageId"].as_str().filter(|s| !s.is_empty());
                        if reference.is_some_and(|reference| reference != id) {
                            return Ok(false);
                        }
                        let error = directive["payload"]["error"]["message"]
                            .as_str()
                            .filter(|s| !s.is_empty())
                            .unwrap_or("ошибка синтеза");
                        if error.contains("Unsupported voice") {
                            return Err(Failure::Rejected(format!(
                                "Яндекс не знает голос «{voice}»"
                            )));
                        }
                        let reason = format!(
                            "Синтез Яндекса отклонил запрос: {}",
                            error.chars().take(200).collect::<String>()
                        );
                        return Err(if reference.is_none() && self.stream.is_none() {
                            Failure::Unattributed(reason)
                        } else {
                            Failure::Rejected(reason)
                        });
                    }
                    _ => {}
                }
            }
            Message::Binary(data) => {
                if let Some((sid, bytes)) = data.split_first_chunk::<4>()
                    && Some(u32::from_be_bytes(*sid)) == self.stream
                {
                    if bytes.len() > self.limit.saturating_sub(self.pcm.len()) {
                        return Err(Failure::TooLarge);
                    }
                    self.pcm.extend_from_slice(bytes);
                }
            }
            Message::Close(frame) => return Err(Failure::closed(frame.map(|f| f.code))),
            _ => {}
        }
        Ok(false)
    }

    fn receive(
        &mut self,
        ws: &mut WebSocket<impl transport::DeadlineStream>,
        id: &str,
        voice: &str,
        limits: Limits,
        reused: bool,
    ) -> AudioResult<()> {
        // A previous frame can straddle the idle probe. Only a matching Speak
        // can disambiguate an untagged error. Never resend on such an error.
        const GRACE: Duration = Duration::from_millis(750);
        self.stream = None;
        let mut pending = None;
        let mut deadline = limits.deadline;
        loop {
            let result = if Instant::now() >= deadline {
                Err(Failure::Timeout)
            } else {
                ws.read()
                    .map_err(Failure::from)
                    .and_then(|msg| self.accept(msg, id, voice))
            };
            match result {
                Ok(true) => return Ok(()),
                Ok(false) if self.stream.is_some() && pending.is_some() => {
                    ws.get_mut()
                        .set_deadline(limits.deadline)
                        .map_err(|_| Failure::Timeout)?;
                    deadline = limits.deadline;
                    pending = None;
                }
                Ok(false) => {}
                Err(Failure::Unattributed(reason)) if reused && pending.is_none() => {
                    deadline = deadline.min(Instant::now() + GRACE);
                    if ws.get_mut().set_deadline(deadline).is_err() {
                        return Err(Failure::Rejected(reason));
                    }
                    pending = Some(Failure::Rejected(reason));
                }
                Err(e @ (Failure::Disconnected(_) | Failure::Timeout)) => {
                    return Err(pending.unwrap_or(e));
                }
                Err(e) => return Err(e),
            }
        }
    }
}

enum Output<'a> {
    Rpc { reused: bool },
    Wav(&'a mut dyn Write),
}

fn generate(
    ws: &mut WebSocket<impl transport::DeadlineStream>,
    texts: Vec<&str>,
    voice: &str,
    language: &str,
    speed: f64,
    limits: Limits,
    mut output: Output<'_>,
) -> AudioResult<Vec<u8>> {
    let speed = if !speed.is_finite() || speed == 0. {
        1.
    } else {
        speed.clamp(0.5, 2.)
    };
    let lang = lang_tag(language);
    let mut chunk = Chunk {
        limit: limits.max_pcm,
        ..Chunk::default()
    };
    if texts.is_empty() {
        return Err(Failure::InvalidAudio);
    }
    let mut reused = matches!(output, Output::Rpc { reused: true });
    for text in texts {
        limits.check()?;
        let id = message_id().map_err(Failure::Rejected)?;
        let event = json!({"event":{
            "header":{"namespace":"TTS","name":"Generate","messageId":id},
            "payload":{"text":text,"voice":voice,"lang":lang,"speed":speed,"format":"audio/x-pcm;bit=16;rate=24000"}
        }});
        ws.send(Message::text(event.to_string()))?;
        let before = chunk.pcm.len();
        chunk.receive(ws, &id, voice, limits, reused)?;
        reused = true;
        let added = chunk.pcm.len() - before;
        if added == 0 || !added.is_multiple_of(2) {
            return Err(Failure::InvalidAudio);
        }
        if let Output::Wav(file) = &mut output {
            file.write_all(&chunk.pcm)
                .map_err(|e| Failure::Output(e.to_string()))?;
            chunk.pcm.clear();
        }
    }
    Ok(chunk.pcm)
}

pub fn synthesize(
    text: &str,
    voice: &str,
    language: &str,
    speed: f64,
    voices: &Value,
    limits: Limits,
    wav: Option<&mut dyn Write>,
) -> Result<Vec<u8>> {
    if text.trim().is_empty() {
        return Err("Нечего озвучивать".into());
    }
    let voice = match voice.trim() {
        "" => DEFAULT_VOICE,
        v => v,
    };
    if voice.len() > 48
        || !voice
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"._-".contains(&b))
    {
        return Err("Некорректное имя голоса".into());
    }
    if !voices
        .as_array()
        .is_some_and(|items| items.iter().any(|v| v["id"] == voice))
    {
        return Err(format!("Яндекс не знает голос «{voice}»"));
    }

    if let Some(file) = wav {
        let (mut ws, _) = transport::connect(limits.deadline)?;
        let result = generate(
            &mut ws,
            parts(text),
            voice,
            language,
            speed,
            limits,
            Output::Wav(file),
        );
        transport::close(&mut ws);
        return result.map_err(|e| e.to_string());
    }

    let (pcm, ws) = rpc_with_retry(limits, transport::connect, |ws, reused| {
        generate(
            ws,
            parts(text),
            voice,
            language,
            speed,
            limits,
            Output::Rpc { reused },
        )
    })?;
    transport::recycle(ws);
    Ok(pcm)
}

// Retry a stale socket once with a fresh request ID. Nothing has been
// written to stdout yet, so a partial response cannot duplicate playback.
fn rpc_with_retry<S>(
    limits: Limits,
    mut connect: impl FnMut(Instant) -> Result<(S, bool)>,
    mut run: impl FnMut(&mut S, bool) -> AudioResult<Vec<u8>>,
) -> Result<(Vec<u8>, S)> {
    const MIN_REMAINING: Duration = Duration::from_secs(15);
    const FAST_FAILURE: Duration = Duration::from_secs(10);
    let started = Instant::now();
    let (mut socket, reused) = connect(limits.deadline)?;
    match run(&mut socket, reused) {
        Ok(pcm) => Ok((pcm, socket)),
        Err(Failure::Disconnected(_) | Failure::InvalidAudio)
            if reused
                && started.elapsed() < FAST_FAILURE
                && limits.deadline.saturating_duration_since(Instant::now()) >= MIN_REMAINING =>
        {
            drop(socket);
            let (mut fresh, _) = connect(limits.deadline)?;
            let pcm = run(&mut fresh, false).map_err(|e| e.to_string())?;
            Ok((pcm, fresh))
        }
        Err(e) => Err(e.to_string()),
    }
}
