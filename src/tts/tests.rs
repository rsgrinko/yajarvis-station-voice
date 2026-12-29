use super::*;
use std::net::{TcpListener, TcpStream};
use std::time::Duration;

impl transport::DeadlineStream for TcpStream {
    fn set_deadline(&mut self, end: Instant) -> io::Result<()> {
        self.set_read_timeout(Some(end.saturating_duration_since(Instant::now())))
    }
}

#[test]
fn split_unicode_and_limit() {
    let text = "🙂".repeat(8001);
    let result = parts(&text);
    assert_eq!(result.concat().chars().count(), 8000);
    assert!(result.iter().all(|p| p.chars().count() <= 700));
    let phrase = format!("{}. Привет!", "я".repeat(699));
    assert_eq!(parts(&phrase), [&phrase[..1399], "Привет!"]);
    let clause = format!("{}, {}", "а".repeat(500), "б".repeat(300));
    assert_eq!(
        parts(&clause)
            .iter()
            .map(|p| p.chars().count())
            .collect::<Vec<_>>(),
        [501, 300]
    );
}

#[test]
fn languages() {
    for (s, expected) in [
        (" en_GB ", "en-US"),
        ("TR", "tr-TR"),
        ("uk", "uk-UA"),
        ("kk", "kk-KZ"),
        ("de", "ru-RU"),
    ] {
        assert_eq!(lang_tag(s), expected);
    }
}

#[test]
fn ignore_unrelated_messages_and_report_errors() {
    let mut chunk = Chunk::default();
    for msg in [
        Message::text("bad json"),
        Message::text(
            r#"{"directive":{"header":{"name":"Speak","streamId":2,"refMessageId":"other"}}}"#,
        ),
        Message::binary(vec![0, 0, 0, 2, 1, 2]),
        Message::text(r#"{"streamcontrol":{"streamId":2}}"#),
    ] {
        assert!(!chunk.accept(msg, "this", "voice").unwrap());
    }
    assert!(chunk.pcm.is_empty());
    let error = Message::text(
        r#"{"directive":{"header":{"name":"EventException"},"payload":{"error":{"message":"Unsupported voice"}}}}"#,
    );
    assert_eq!(
        chunk
            .accept(error, "this", "zahar")
            .unwrap_err()
            .to_string(),
        "Яндекс не знает голос «zahar»"
    );
    assert!(chunk.accept(Message::Close(None), "this", "voice").is_err());
}

fn mock_server(
    server: impl FnOnce(WebSocket<TcpStream>) + Send + 'static,
) -> (WebSocket<TcpStream>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = std::thread::spawn(move || {
        let stream = listener.accept().unwrap().0;
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        server(tungstenite::accept(stream).unwrap());
    });
    let stream = TcpStream::connect(addr).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(3)))
        .unwrap();
    (
        tungstenite::client("ws://localhost/uni.ws", stream)
            .unwrap()
            .0,
        handle,
    )
}

#[test]
fn two_chunks_share_one_connection() {
    let (mut ws, handle) = mock_server(|mut s| {
        let mut previous = Value::Null;
        for text in ["Первая", "Вторая"] {
            let msg = s.read().unwrap();
            let req: Value = serde_json::from_str(msg.to_text().unwrap()).unwrap();
            let event = &req["event"];
            assert_eq!(event["header"]["name"], "Generate");
            let id = &event["header"]["messageId"];
            assert_ne!(id, &previous);
            previous = id.clone();
            assert_eq!(
                event["payload"],
                json!({"voice":"shitova.us","speed":2.0,"lang":"ru-RU","format":"audio/x-pcm;bit=16;rate=24000","text":text})
            );
            s.send(Message::text(
                json!({"directive":{"header":{"name":"Speak","streamId":"42","refMessageId":id}}})
                    .to_string(),
            ))
            .unwrap();
            s.send(Message::binary(vec![0, 0, 0, 41, 9, 9])).unwrap();
            s.send(Message::binary(vec![0, 0, 0, 42, 1, 2])).unwrap();
            s.send(Message::text(
                r#"{"streamcontrol":{"streamId":42,"action":"0"}}"#,
            ))
            .unwrap();
        }
    });
    let result = generate(
        &mut ws,
        vec!["Первая", "Вторая"],
        DEFAULT_VOICE,
        "ru",
        9.,
        Limits::rpc(),
        Output::Rpc { reused: false },
    )
    .unwrap();
    assert_eq!(result, [1, 2, 1, 2]);
    handle.join().unwrap();
}

#[test]
fn broken_connection() {
    let (mut ws, handle) = mock_server(|mut s| {
        s.read().unwrap();
    });
    assert!(
        generate(
            &mut ws,
            vec!["test"],
            DEFAULT_VOICE,
            "en",
            1.,
            Limits::rpc(),
            Output::Rpc { reused: false },
        )
        .is_err()
    );
    handle.join().unwrap();
}

#[test]
fn timeout_without_response() {
    let (tx, rx) = std::sync::mpsc::channel();
    let (mut ws, handle) = mock_server(move |mut s| {
        s.read().unwrap();
        let _ = rx.recv_timeout(Duration::from_secs(3));
    });
    ws.get_ref()
        .set_read_timeout(Some(Duration::from_millis(50)))
        .unwrap();
    let error = generate(
        &mut ws,
        vec!["test"],
        DEFAULT_VOICE,
        "en",
        1.,
        Limits::rpc(),
        Output::Rpc { reused: false },
    )
    .unwrap_err();
    tx.send(()).unwrap();
    handle.join().unwrap();
    assert_eq!(error.to_string(), "Синтез Яндекса не ответил вовремя");
}

#[test]
fn malformed_control_and_foreign_errors_are_ignored() {
    let mut chunk = Chunk {
        stream: Some(4),
        limit: 4,
        ..Default::default()
    };
    for value in [json!(null), json!("bad"), json!(-1), json!(1)] {
        let ctrl = json!({"streamcontrol":{"streamId":4,"action":value}});
        assert!(
            !chunk
                .accept(Message::text(ctrl.to_string()), "current", "voice")
                .unwrap()
        );
    }
    let foreign = json!({"directive":{"header":{"name":"Error","refMessageId":"old"}}});
    assert!(
        !chunk
            .accept(Message::text(foreign.to_string()), "current", "voice")
            .unwrap()
    );
    // The original protocol also accepts an omitted zero-valued action.
    assert!(
        chunk
            .accept(
                Message::text(r#"{"streamcontrol":{"streamId":4}}"#),
                "current",
                "voice"
            )
            .unwrap()
    );
}

fn reply(s: &mut WebSocket<TcpStream>, audio: &[u8]) {
    let request = s.read().unwrap();
    let event: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
    let id = &event["event"]["header"]["messageId"];
    reply_to(s, id, audio);
}

fn reply_to(s: &mut WebSocket<TcpStream>, id: &Value, audio: &[u8]) {
    let speak = json!({"directive":{"header":{"name":"Speak","refMessageId":id,"streamId":17}}});
    s.send(Message::text(speak.to_string())).unwrap();
    let mut bytes = 17u32.to_be_bytes().to_vec();
    bytes.extend_from_slice(audio);
    s.send(Message::binary(bytes)).unwrap();
    let _ = s.send(Message::text(
        r#"{"streamcontrol":{"action":0,"streamId":17}}"#,
    ));
}

#[test]
fn reject_missing_or_odd_audio_and_excess_total_pcm() {
    for second in [vec![], vec![1], vec![1, 2, 3, 4]] {
        let too_large = second.len() == 4;
        let (mut ws, handle) = mock_server(move |mut s| {
            reply(&mut s, &[1, 2]);
            reply(&mut s, &second);
        });
        let limits = Limits {
            max_pcm: 4,
            ..Limits::rpc()
        };
        let e = generate(
            &mut ws,
            vec!["a", "b"],
            DEFAULT_VOICE,
            "ru",
            1.,
            limits,
            Output::Rpc { reused: false },
        )
        .unwrap_err();
        if too_large {
            assert!(matches!(e, Failure::TooLarge));
        } else {
            assert!(matches!(e, Failure::InvalidAudio));
        }
        handle.join().unwrap();
    }
}

#[test]
fn unrelated_frames_do_not_extend_deadline() {
    let (mut ws, handle) = mock_server(|mut s| {
        s.read().unwrap();
        for _ in 0..100 {
            if s.send(Message::text("{}")).is_err() {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    });
    let limits = Limits {
        deadline: Instant::now() + Duration::from_millis(70),
        ..Limits::rpc()
    };
    let e = generate(
        &mut ws,
        vec!["a"],
        DEFAULT_VOICE,
        "ru",
        1.,
        limits,
        Output::Rpc { reused: false },
    )
    .unwrap_err();
    assert!(matches!(e, Failure::Timeout));
    drop(ws);
    handle.join().unwrap();
}

#[test]
fn wav_writes_each_chunk_and_resets_its_budget() {
    let (mut ws, handle) = mock_server(|mut s| {
        reply(&mut s, &[1, 2]);
        reply(&mut s, &[3, 4]);
    });
    let mut bytes = Vec::new();
    let limits = Limits {
        max_pcm: 2,
        ..Limits::cli()
    };
    let collected = generate(
        &mut ws,
        vec!["a", "b"],
        DEFAULT_VOICE,
        "ru",
        1.,
        limits,
        Output::Wav(&mut bytes),
    )
    .unwrap();
    assert!(collected.is_empty());
    assert_eq!(bytes, [1, 2, 3, 4]);
    handle.join().unwrap();
}

#[test]
fn reconnect_after_partial_reply_restarts_only_unpublished_rpc() {
    let (first, a) = mock_server(|mut s| {
        reply(&mut s, &[1, 2]);
        s.read().unwrap();
        // Drop without finishing the second part.
    });
    let (second, b) = mock_server(|mut s| {
        reply(&mut s, &[3, 4]);
        reply(&mut s, &[5, 6]);
    });
    let mut sockets = [(first, true), (second, false)].into_iter();
    let limits = Limits::rpc();
    let (pcm, _) = rpc_with_retry(
        limits,
        |end| {
            assert_eq!(end, limits.deadline);
            Ok(sockets.next().unwrap())
        },
        |ws, reused| {
            generate(
                ws,
                vec!["a", "b"],
                DEFAULT_VOICE,
                "ru",
                1.,
                limits,
                Output::Rpc { reused },
            )
        },
    )
    .unwrap();
    assert_eq!(pcm, [3, 4, 5, 6]);
    a.join().unwrap();
    b.join().unwrap();
}

#[test]
fn reconnect_is_bounded_and_rejections_are_not_replayed() {
    for (reused, rejected, expected) in [(true, false, 2), (true, true, 1), (false, false, 1)] {
        let mut calls = 0;
        let result = rpc_with_retry(
            Limits::rpc(),
            |_| {
                calls += 1;
                Ok(((), reused))
            },
            |_, _| {
                Err(if rejected {
                    Failure::Rejected("error".into())
                } else {
                    Failure::Disconnected("closed".into())
                })
            },
        );
        assert!(result.is_err());
        assert_eq!(calls, expected);
    }
}

#[test]
fn close_policy_and_capacity_are_final_on_a_reused_socket() {
    use tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    for close in [Some(CloseCode::Policy), Some(CloseCode::Size), None] {
        let (mut ws, peer) = mock_server(move |mut s| {
            s.read().unwrap();
            if let Some(code) = close {
                s.close(Some(CloseFrame {
                    code,
                    reason: "denied".into(),
                }))
                .unwrap();
            } else {
                s.send(Message::binary(vec![0; 1025])).unwrap();
            }
        });
        ws.set_config(|cfg| cfg.max_message_size = Some(1024));
        let mut ws = Some(ws);
        let mut attempts = 0;
        let limits = Limits::rpc();
        let result = rpc_with_retry(
            limits,
            |_| {
                attempts += 1;
                Ok((ws.take().ok_or("unexpected retry")?, true))
            },
            |ws, reused| {
                generate(
                    ws,
                    vec!["test"],
                    DEFAULT_VOICE,
                    "ru",
                    1.,
                    limits,
                    Output::Rpc { reused },
                )
            },
        );
        peer.join().unwrap();
        assert!(result.is_err());
        assert_eq!(attempts, 1, "close={close:?}");
    }
}

#[test]
fn no_retry_after_timeout_or_with_little_time_left() {
    for short_budget in [true, false] {
        let mut attempts = 0;
        let mut limits = Limits::rpc();
        if short_budget {
            limits.deadline = Instant::now() + Duration::from_secs(3);
        }
        let result = rpc_with_retry(
            limits,
            |_| {
                attempts += 1;
                Ok(((), true))
            },
            |_, _| {
                Err(if short_budget {
                    Failure::Disconnected("closed".into())
                } else {
                    Failure::Timeout
                })
            },
        );
        assert!(result.is_err());
        assert_eq!(attempts, 1);
    }
}

const LATE_ERROR: &str =
    r#"{"directive":{"header":{"name":"Error"},"payload":{"error":{"message":"old"}}}}"#;

#[test]
fn split_error_before_current_speak_does_not_discard_valid_audio() {
    use tungstenite::protocol::Role;
    for prefix in [0, 1, 12] {
        let mut frame = vec![0x81, LATE_ERROR.len() as u8];
        frame.extend_from_slice(LATE_ERROR.as_bytes());
        let tail = frame.split_off(prefix);
        let (ws, peer) = mock_server(move |mut s| {
            let request = s.read().unwrap();
            let event: Value = serde_json::from_str(request.to_text().unwrap()).unwrap();
            s.get_mut().write_all(&tail).unwrap();
            s.send(Message::text(
                r#"{"directive":{"header":{"name":"Speak","refMessageId":"old","streamId":42}}}"#,
            ))
            .unwrap();
            s.send(Message::binary(vec![0, 0, 0, 42, 9, 9])).unwrap();
            reply_to(&mut s, &event["event"]["header"]["messageId"], &[1, 2]);
        });
        let mut ws = WebSocket::from_partially_read(ws.into_inner(), frame, Role::Client, None);
        ws.get_ref().set_nonblocking(true).unwrap();
        assert!(
            matches!(ws.read(), Err(tungstenite::Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock)
        );
        ws.get_ref().set_nonblocking(false).unwrap();
        let pcm = generate(
            &mut ws,
            vec!["test"],
            DEFAULT_VOICE,
            "ru",
            1.,
            Limits::rpc(),
            Output::Rpc { reused: true },
        )
        .unwrap();
        assert_eq!(pcm, [1, 2]);
        assert!(ws.get_ref().read_timeout().unwrap().unwrap() > Duration::from_secs(1));
        peer.join().unwrap();
    }
}

#[test]
fn unconfirmed_error_survives_disconnect_or_deadline_without_retry() {
    for disconnect in [false, true] {
        let (done, wait) = std::sync::mpsc::channel::<()>();
        let (ws, peer) = mock_server(move |mut s| {
            s.read().unwrap();
            s.send(Message::text(LATE_ERROR)).unwrap();
            if !disconnect {
                let _ = wait.recv_timeout(Duration::from_secs(3));
            }
        });
        let mut ws = Some(ws);
        let limits = Limits::rpc();
        let started = Instant::now();
        let reason = rpc_with_retry(
            limits,
            |_| Ok((ws.take().expect("unexpected retry"), true)),
            |ws, reused| {
                generate(
                    ws,
                    vec!["test"],
                    DEFAULT_VOICE,
                    "ru",
                    1.,
                    limits,
                    Output::Rpc { reused },
                )
            },
        )
        .unwrap_err();
        drop(done);
        peer.join().unwrap();
        assert!(reason.ends_with("old"), "{reason}");
        assert!(started.elapsed() < Duration::from_secs(2));
    }
}

#[test]
fn fresh_tagged_and_post_speak_errors_are_final() {
    let (mut ws, peer) = mock_server(|mut s| {
        s.send(Message::text(LATE_ERROR)).unwrap();
        reply_to(&mut s, &json!("current"), &[1, 2]);
    });
    let mut chunk = Chunk {
        limit: 2,
        ..Chunk::default()
    };
    let reason = chunk
        .receive(&mut ws, "current", "voice", Limits::rpc(), false)
        .unwrap_err();
    assert!(reason.to_string().ends_with("old"));
    peer.join().unwrap();
    let tagged =
        Message::text(r#"{"directive":{"header":{"name":"Error","refMessageId":"current"}}}"#);
    assert!(matches!(
        chunk.accept(tagged, "current", "voice"),
        Err(Failure::Rejected(_))
    ));
    chunk.stream = Some(17);
    assert!(matches!(
        chunk.accept(Message::text(LATE_ERROR), "current", "voice"),
        Err(Failure::Rejected(_))
    ));
}
