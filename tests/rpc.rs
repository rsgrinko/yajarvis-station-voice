use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    process::{Command, Output, Stdio},
};

fn run(request: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_station-voice"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(request).unwrap();
    child.wait_with_output().unwrap()
}

fn frame(v: Value) -> Vec<u8> {
    let body = serde_json::to_vec(&v).unwrap();
    let mut bytes = (body.len() as u32).to_le_bytes().to_vec();
    bytes.extend(body);
    bytes
}

#[test]
fn invalid_init_and_lengths() {
    for data in [
        vec![0; 4],
        (4_194_305u32).to_le_bytes().to_vec(),
        vec![1, 0, 0, 0, b'{'],
        frame(json!({"method":"init","params":{"api":2}})),
        frame(json!({"method":"shutdown"})),
    ] {
        let result = run(&data);
        assert!(!result.status.success());
        assert!(result.stdout.is_empty());
    }
}

#[test]
fn session_survives_invalid_requests() {
    let input = [
        json!({"method":"init","params":{"api":1}}),
        json!({"method":"configure"}),
        json!({"method":"tts.speak","params":{"text":" "}}),
        json!({"method":"tts.speak","params":{"text":123}}),
        json!({"method":"tts.speak","params":{"text":"тест","voice":"BAD"}}),
        json!({"method":"tts.speak","params":{"text":"тест","voice":"missing"}}),
        json!({"method":"other"}),
        json!({"method":"tts.voices"}),
        json!({"method":"shutdown"}),
    ]
    .into_iter()
    .flat_map(frame)
    .collect::<Vec<_>>();
    let output = run(&input);
    assert!(output.status.success());
    let mut reader = output.stdout.as_slice();
    let mut replies = Vec::<Value>::new();
    while !reader.is_empty() {
        let mut header = [0u8; 4];
        reader.read_exact(&mut header).unwrap();
        let (body, rest) = reader.split_at(u32::from_le_bytes(header) as usize);
        replies.push(serde_json::from_slice(body).unwrap());
        reader = rest;
    }
    assert_eq!(replies.len(), 8);
    assert_eq!(replies[0], json!({"result":{"api":1,"tools":[]}}));
    assert_eq!(replies[1], json!({"result":null}));
    assert_eq!(replies[2]["error"], "Нечего озвучивать");
    assert_eq!(replies[3]["error"], "Некорректный запрос озвучки");
    assert_eq!(replies[4]["error"], "Некорректное имя голоса");
    assert_eq!(replies[5]["error"], "Яндекс не знает голос «missing»");
    assert_eq!(replies[6], replies[1]);
    let voices = replies[7]["result"].as_array().unwrap();
    assert_eq!(voices.len(), 13);
    assert_eq!(voices[0]["id"], "shitova.us");
    assert_eq!(voices[12]["id"], "good_oksana");
}
