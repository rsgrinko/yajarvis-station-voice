use crate::{MAX_FRAME, Result};
use base64::{Engine, engine::general_purpose::STANDARD};
use percent_encoding::percent_decode_str;
use rustls::{ClientConfig, ClientConnection, RootCertStore, StreamOwned};
use std::{
    env,
    io::{self, BufRead, BufReader, Read, Write},
    net::{TcpStream, ToSocketAddrs},
    sync::{Arc, Mutex, mpsc},
    thread::{JoinHandle, ThreadId},
    time::{Duration, Instant},
};
use tungstenite::{
    WebSocket,
    client::{IntoClientRequest, client_with_config},
    http::{HeaderValue, Uri},
    protocol::WebSocketConfig,
};

const HOST: &str = "uniproxy.alice.yandex.net";

#[test]
fn proxy_exclusions_match_domain_boundaries() {
    assert!(bypass("localhost, .YANDEX.NET:443"));
    assert!(bypass("*.alice.yandex.net"));
    assert!(bypass("*"));
    assert!(!bypass("andex.net,yandex.net:80"));
}
const WAIT: Duration = Duration::from_secs(10);

pub type Socket = WebSocket<StreamOwned<ClientConnection, TimedTcp>>;

pub trait DeadlineStream: Read + Write {
    fn set_deadline(&mut self, end: Instant) -> io::Result<()>;
}

impl DeadlineStream for StreamOwned<ClientConnection, TimedTcp> {
    fn set_deadline(&mut self, end: Instant) -> io::Result<()> {
        self.sock.deadline = end;
        Ok(())
    }
}

fn remaining(end: Instant) -> io::Result<Duration> {
    let left = end.saturating_duration_since(Instant::now());
    if left.is_zero() {
        Err(io::ErrorKind::TimedOut.into())
    } else {
        Ok(left)
    }
}

// Apply the remaining budget even when one WebSocket frame takes many TCP reads.
#[derive(Debug)]
pub struct TimedTcp {
    socket: TcpStream,
    deadline: Instant,
    read_bytes: usize,
}
impl Read for TimedTcp {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.socket
            .set_read_timeout(Some(remaining(self.deadline)?.min(Duration::from_secs(25))))?;
        let n = self.socket.read(buf)?;
        self.read_bytes = self.read_bytes.wrapping_add(n);
        Ok(n)
    }
}
impl Write for TimedTcp {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.socket
            .set_write_timeout(Some(remaining(self.deadline)?.min(WAIT)))?;
        self.socket.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.socket.flush()
    }
}

fn variable(key: &str) -> Option<String> {
    [key, &key.to_ascii_lowercase()]
        .into_iter()
        .find_map(|name| env::var(name).ok().filter(|v| !v.is_empty()))
}

fn bypass(list: &str) -> bool {
    list.split(',').any(|item| {
        let item = item.trim().to_ascii_lowercase();
        let domain = item.strip_suffix(":443").unwrap_or(&item);
        let domain = domain.strip_prefix("*.").unwrap_or(domain);
        domain == "*"
            || HOST == domain
            || HOST
                .strip_suffix(domain.trim_start_matches('.'))
                .is_some_and(|prefix| prefix.ends_with('.'))
    })
}

fn dial(host: &str, port: u16, deadline: Instant) -> io::Result<TimedTcp> {
    let mut error = io::Error::other("нет адресов");
    for addr in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&addr, remaining(deadline)?) {
            Ok(s) => {
                return Ok(TimedTcp {
                    socket: s,
                    deadline,
                    read_bytes: 0,
                });
            }
            Err(e) => error = e,
        }
    }
    Err(error)
}

fn proxy_connect(
    stream: &mut (impl Read + Write),
    credentials: Option<(&str, &str)>,
) -> io::Result<()> {
    write!(
        stream,
        "CONNECT {HOST}:443 HTTP/1.1\r\nHost: {HOST}:443\r\n"
    )?;
    if let Some((user, pass)) = credentials {
        write!(
            stream,
            "Proxy-Authorization: Basic {}\r\n",
            STANDARD.encode(format!("{user}:{pass}"))
        )?;
    }
    stream.write_all(b"\r\n")?;
    stream.flush()?;
    let mut input = BufReader::new(stream.take(16384));
    let mut line = String::new();
    input.read_line(&mut line)?;
    if line.split_whitespace().nth(1) != Some("200") {
        return Err(io::Error::other("прокси отклонил соединение"));
    }
    loop {
        line.clear();
        if input.read_line(&mut line)? == 0 {
            return Err(io::Error::other("неполный ответ прокси"));
        }
        if line == "\r\n" || line == "\n" {
            return Ok(());
        }
    }
}

fn tcp(deadline: Instant) -> io::Result<TimedTcp> {
    let Some(proxy) =
        variable("HTTPS_PROXY").filter(|_| !bypass(&variable("NO_PROXY").unwrap_or_default()))
    else {
        return dial(HOST, 443, deadline);
    };
    let url = if proxy.contains("://") {
        proxy
    } else {
        format!("http://{proxy}")
    };
    let invalid = || io::Error::other("некорректный адрес прокси");
    let uri: Uri = url.parse().map_err(|_| invalid())?;
    let host = uri.host().ok_or_else(invalid)?.trim_matches(['[', ']']);
    let auth = uri
        .authority()
        .and_then(|a| a.as_str().rsplit_once('@'))
        .map(|(user, _)| percent_decode_str(user).decode_utf8_lossy());
    let credentials = auth.as_deref().and_then(|s| s.split_once(':'));
    match uri.scheme_str() {
        Some("http") => {
            let mut stream = dial(host, uri.port_u16().unwrap_or(80), deadline)?;
            proxy_connect(&mut stream, credentials)?;
            Ok(stream)
        }
        Some("socks5") => {
            let mut stream = dial(host, uri.port_u16().unwrap_or(1080), deadline)?;
            socks5(&mut stream, credentials)?;
            Ok(stream)
        }
        _ => Err(invalid()),
    }
}

// Owned by the single connector thread. Never cache a failed load.
#[derive(Default)]
struct TlsCache(Option<(Instant, Arc<ClientConfig>)>);

impl TlsCache {
    fn get(&mut self) -> Result<Arc<ClientConfig>> {
        if let Some((loaded, config)) = &self.0
            && loaded.elapsed() < Duration::from_secs(3600)
        {
            return Ok(Arc::clone(config));
        }
        let config = Arc::new(load_config()?);
        self.0 = Some((Instant::now(), Arc::clone(&config)));
        Ok(config)
    }
}

fn load_config() -> Result<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    if roots.is_empty() {
        return Err("не найдены корневые сертификаты".into());
    }
    #[expect(
        deprecated,
        reason = "ring is the selected provider for small ARM builds of rustls 0.23"
    )]
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_root_certificates(roots)
            .with_no_client_auth();
    Ok(config)
}

fn handshake(end: Instant, cache: &mut TlsCache) -> Result<Socket> {
    let socket = tcp(end).map_err(|e| e.to_string())?;
    socket.socket.set_nodelay(true).map_err(|e| e.to_string())?;
    let tls = ClientConnection::new(
        cache.get()?,
        HOST.try_into().map_err(|_| "некорректный адрес")?,
    )
    .map_err(|e| e.to_string())?;
    let stream = StreamOwned::new(tls, socket);
    let mut request = format!("wss://{HOST}/uni.ws")
        .into_client_request()
        .map_err(|e| e.to_string())?;
    request
        .headers_mut()
        .insert("User-Agent", HeaderValue::from_static("YaJarvis"));
    let config = WebSocketConfig::default()
        .max_frame_size(Some(MAX_FRAME))
        .max_message_size(Some(MAX_FRAME))
        .read_buffer_size(16384)
        .write_buffer_size(4096);
    let (ws, _) = client_with_config(request, stream, Some(config)).map_err(|e| match e {
        tungstenite::HandshakeError::Failure(tungstenite::Error::Http(response)) => format!(
            "Синтез Яндекса недоступен (HTTP {})",
            response.status().as_u16()
        ),
        other => other.to_string(),
    })?;

    Ok(ws)
}

// A returned socket and its next request can be in flight together.
const IDLE: Duration = Duration::from_secs(15);
enum Job {
    Connect {
        end: Instant,
        reply: mpsc::SyncSender<Result<(Socket, bool)>>,
    },
    Recycle(Box<Socket>),
}

// Probe through WebSocket and TLS so even a frame buffered during the
// last synthesis is noticed. A partial new read is not safe to reuse either.
fn quiet(stream: &mut WebSocket<impl Read + Write>) -> bool {
    matches!(stream.read(), Err(tungstenite::Error::Io(e)) if e.kind() == io::ErrorKind::WouldBlock)
}

fn reusable(ws: &mut Socket, end: Instant) -> bool {
    let tcp = &mut ws.get_mut().sock;
    tcp.deadline = end;
    let before = tcp.read_bytes;
    if tcp.socket.set_nonblocking(true).is_err() {
        return false;
    }
    let clean = quiet(ws);
    let tcp = &ws.get_ref().sock;
    tcp.socket.set_nonblocking(false).is_ok() && clean && tcp.read_bytes == before
}

struct Worker {
    tx: mpsc::SyncSender<Job>,
    handle: JoinHandle<()>,
}

#[derive(Default)]
struct Connector {
    active: Option<Worker>,
    draining: [Option<JoinHandle<()>>; 2],
}
static CONNECTOR: Mutex<Connector> = Mutex::new(Connector {
    active: None,
    draining: [None, None],
});

impl Connector {
    fn submit(&mut self, job: Job, start: impl FnOnce() -> io::Result<Worker>) -> Result<ThreadId> {
        use mpsc::TrySendError;
        let job = if let Some(worker) = &self.active {
            match worker.tx.try_send(job) {
                Ok(()) => return Ok(worker.handle.thread().id()),
                Err(TrySendError::Full(_)) => {
                    return Err("Нет связи с синтезом Яндекса: подключение занято".into());
                }
                Err(TrySendError::Disconnected(job)) => job,
            }
        } else {
            job
        };
        for slot in &mut self.draining {
            if slot.as_ref().is_some_and(JoinHandle::is_finished) {
                *slot = None;
            }
        }
        if self.draining.iter().all(Option::is_some) {
            return Err("Нет связи с синтезом Яндекса: подключение занято".into());
        }
        // Do not cache spawn failures. A later RPC can try again.
        self.active = None;
        let worker = start().map_err(|e| format!("Не удалось запустить подключение: {e}"))?;
        let id = worker.handle.thread().id();
        worker
            .tx
            .try_send(job)
            .map_err(|_| "Обработчик подключения завершился")?;
        self.active = Some(worker);
        Ok(id)
    }

    fn retire(&mut self, id: ThreadId) {
        // DNS cannot be cancelled. Disconnect even the replacement on timeout
        // so no new job queues behind it. Either thread can free a slot.
        if self
            .active
            .as_ref()
            .is_some_and(|w| w.handle.thread().id() == id)
            && let Some(slot) = self.draining.iter_mut().find(|slot| slot.is_none())
        {
            *slot = self.active.take().map(|worker| worker.handle);
        }
    }
}

fn next_job<S>(
    recv: &mpsc::Receiver<Job>,
    idle: &mut Option<S>,
    timeout: Duration,
    close: impl FnOnce(&mut S),
) -> Option<Job> {
    if idle.is_some() {
        match recv.recv_timeout(timeout) {
            Ok(job) => return Some(job),
            Err(mpsc::RecvTimeoutError::Disconnected) => return None,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if let Some(mut socket) = idle.take() {
                    close(&mut socket);
                }
            }
        }
    }
    recv.recv().ok()
}

fn start_worker() -> io::Result<Worker> {
    let (tx, recv) = mpsc::sync_channel::<Job>(2);
    let handle = std::thread::Builder::new().spawn(move || {
        let mut cache = TlsCache::default();
        let mut idle = None;
        while let Some(job) = next_job(&recv, &mut idle, IDLE, close) {
            match job {
                Job::Recycle(socket) => idle = Some(*socket),
                Job::Connect { end, reply } if Instant::now() < end => {
                    let result = match idle
                        .take()
                        .and_then(|mut ws| reusable(&mut ws, end).then_some(ws))
                    {
                        Some(socket) => Ok((socket, true)),
                        None => handshake(end, &mut cache).map(|ws| (ws, false)),
                    };
                    let _ = reply.send(result);
                }
                Job::Connect { .. } => {}
            }
        }
    })?;
    Ok(Worker { tx, handle })
}

pub fn close(socket: &mut Socket) {
    use tungstenite::protocol::{CloseFrame, frame::coding::CloseCode};
    socket.get_mut().sock.deadline = Instant::now() + Duration::from_millis(250);
    let _ = socket.close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "".into(),
    }));
}

pub fn recycle(ws: Socket) {
    if let Ok(connector) = CONNECTOR.lock()
        && let Some(worker) = &connector.active
    {
        let _ = worker.tx.try_send(Job::Recycle(Box::new(ws)));
    }
}

pub fn connect(deadline: Instant) -> Result<(Socket, bool)> {
    let end = deadline.min(Instant::now() + WAIT);
    let (reply, rx) = mpsc::sync_channel(1);
    let id = CONNECTOR
        .lock()
        .map_err(|_| "Сбой обработчика подключения")?
        .submit(Job::Connect { end, reply }, start_worker)?;
    let (mut ws, reused) = match rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        Ok(result) => result.map_err(|e| format!("Нет связи с синтезом Яндекса: {e}"))?,
        Err(mpsc::RecvTimeoutError::Timeout) => {
            if let Ok(mut connector) = CONNECTOR.lock() {
                connector.retire(id);
            }
            return Err("Нет связи с синтезом Яндекса: истекло время ожидания подключения".into());
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            return Err("Обработчик подключения не вернул ответ".into());
        }
    };
    ws.get_mut().sock.deadline = deadline;
    Ok((ws, reused))
}

// SOCKS5 CONNECT for the fixed TTS endpoint. Use the already timed TCP stream
// for every step, including proxy method selection and password authentication.
fn socks5(s: &mut (impl Read + Write), auth: Option<(&str, &str)>) -> io::Result<()> {
    let invalid = || io::Error::other("ошибка подключения SOCKS5");
    s.write_all(if auth.is_some() {
        &[5, 2, 0, 2]
    } else {
        &[5, 1, 0]
    })?;
    let mut response = [0; 2];
    s.read_exact(&mut response)?;
    match (response, auth) {
        ([5, 0], _) => {}
        ([5, 2], Some((user, password))) => {
            s.write_all(&[1])?;
            for value in [user, password] {
                s.write_all(&[u8::try_from(value.len()).map_err(|_| invalid())?])?;
                s.write_all(value.as_bytes())?;
            }
            s.read_exact(&mut response)?;
            if response != [1, 0] {
                return Err(invalid());
            }
        }
        _ => return Err(invalid()),
    }
    s.write_all(&[5, 1, 0, 3, HOST.len() as u8])?;
    s.write_all(HOST.as_bytes())?;
    s.write_all(&443u16.to_be_bytes())?;
    let mut h = [0; 4];
    s.read_exact(&mut h)?;
    let len = match h {
        [5, 0, 0, 1] => 4,
        [5, 0, 0, 4] => 16,
        [5, 0, 0, 3] => {
            let mut n = [0];
            s.read_exact(&mut n)?;
            n[0] as usize
        }
        _ => return Err(invalid()),
    };
    s.read_exact(&mut [0; 257][..len + 2])
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn pair() -> (TimedTcp, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let socket = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let peer = listener.accept().unwrap().0;
        peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        (
            TimedTcp {
                socket,
                read_bytes: 0,
                deadline: Instant::now() + Duration::from_secs(2),
            },
            peer,
        )
    }

    #[test]
    fn stalled_proxy_releases_connection() {
        let (mut client, mut peer) = pair();
        client.deadline = Instant::now() + Duration::from_millis(80);
        let err = socks5(&mut client, None).unwrap_err();
        assert!(matches!(
            err.kind(),
            io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
        ));
        drop(client);
        let mut received = Vec::new();
        peer.read_to_end(&mut received).unwrap();
        assert_eq!(received, [5, 1, 0]);
    }

    #[test]
    fn socks5_connect_with_and_without_authentication() {
        for auth in [None, Some(("user", "pass"))] {
            let (mut client, mut peer) = pair();
            let server = std::thread::spawn(move || {
                let mut greeting = [0; 3];
                peer.read_exact(&mut greeting).unwrap();
                if auth.is_some() {
                    assert_eq!(greeting, [5, 2, 0]);
                    peer.read_exact(&mut [0]).unwrap();
                    peer.write_all(&[5, 2]).unwrap();
                    let mut credentials = [0; 11];
                    peer.read_exact(&mut credentials).unwrap();
                    assert_eq!(&credentials, b"\x01\x04user\x04pass");
                    peer.write_all(&[1, 0]).unwrap();
                } else {
                    assert_eq!(greeting, [5, 1, 0]);
                    peer.write_all(&[5, 0]).unwrap();
                }
                let mut req = vec![0; 7 + HOST.len()];
                peer.read_exact(&mut req).unwrap();
                assert_eq!(&req[..5], &[5, 1, 0, 3, HOST.len() as u8]);
                assert_eq!(&req[5..req.len() - 2], HOST.as_bytes());
                assert_eq!(&req[req.len() - 2..], 443u16.to_be_bytes());
                peer.write_all(&[5, 0, 0, 1, 127, 0, 0, 1, 0, 80]).unwrap();
            });
            socks5(&mut client, auth).unwrap();
            server.join().unwrap();
        }
    }

    #[test]
    fn quiet_socket_rejects_queued_error_and_close() {
        use tungstenite::{Message, protocol::Role};
        for msg in [
            Message::text(
                r#"{"directive":{"header":{"name":"Error"},"payload":{"error":{"message":"old"}}}}"#,
            ),
            Message::Close(None),
        ] {
            let (client, peer) = pair();
            let mut ws = WebSocket::from_raw_socket(client.socket, Role::Client, None);
            let mut server = WebSocket::from_raw_socket(peer, Role::Server, None);
            ws.get_ref().set_nonblocking(true).unwrap();
            assert!(quiet(&mut ws));
            ws.get_ref().set_nonblocking(false).unwrap();
            server.send(msg).unwrap();
            ws.get_ref()
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            assert_eq!(ws.get_ref().peek(&mut [0]).unwrap(), 1);
            ws.get_ref().set_nonblocking(true).unwrap();
            assert!(!quiet(&mut ws));
        }
    }

    fn request() -> Job {
        let (reply, _) = mpsc::sync_channel(1);
        Job::Connect {
            end: Instant::now() + WAIT,
            reply,
        }
    }

    #[test]
    fn connector_recovers_after_spawn_failure_and_stopped_worker() {
        let mut connector = Connector::default();
        assert!(
            connector
                .submit(request(), || Err(io::Error::other("no thread")))
                .is_err()
        );
        assert!(connector.active.is_none());
        let (tx, rx) = mpsc::sync_channel(1);
        drop(rx);
        connector.active = Some(Worker {
            tx,
            handle: std::thread::spawn(|| {}),
        });
        let (tx, rx) = mpsc::sync_channel(1);
        connector
            .submit(request(), || {
                Ok(Worker {
                    tx,
                    handle: std::thread::spawn(|| {}),
                })
            })
            .unwrap();
        assert!(matches!(rx.try_recv(), Ok(Job::Connect { .. })));
    }

    #[test]
    fn stalled_resolver_has_at_most_one_replacement_and_bounded_queue() {
        fn stalled() -> (Worker, mpsc::Sender<()>) {
            let (tx, rx) = mpsc::sync_channel(2);
            let (resume, wait) = mpsc::channel();
            let handle = std::thread::spawn(move || {
                let _ = wait.recv_timeout(Duration::from_secs(3));
                drop(rx);
            });
            (Worker { tx, handle }, resume)
        }
        for first_finishes in [true, false] {
            let mut connector = Connector::default();
            let (first, release_first) = stalled();
            let id = connector.submit(request(), || Ok(first)).unwrap();
            connector.retire(id);
            let (second, release_second) = stalled();
            let next = connector.submit(request(), || Ok(second)).unwrap();
            assert_ne!(id, next);
            connector.retire(id); // A stale timeout must not disconnect the new worker.
            assert_eq!(
                connector
                    .submit(request(), || panic!("unexpected worker"))
                    .unwrap(),
                next
            );
            assert!(
                connector
                    .submit(request(), || panic!("queue overflow"))
                    .is_err()
            );
            connector.retire(next);
            for _ in 0..3 {
                assert!(
                    connector
                        .submit(request(), || panic!("third worker"))
                        .is_err()
                );
            }

            let (resume, blocked, index) = if first_finishes {
                (release_first, release_second, 0)
            } else {
                (release_second, release_first, 1)
            };
            resume.send(()).unwrap();
            let until = Instant::now() + Duration::from_secs(2);
            while !connector.draining[index].as_ref().unwrap().is_finished() {
                assert!(Instant::now() < until);
                std::thread::yield_now();
            }

            let (tx, rx) = mpsc::sync_channel(1);
            connector
                .submit(request(), || {
                    Ok(Worker {
                        tx,
                        handle: std::thread::spawn(|| {}),
                    })
                })
                .unwrap();
            assert!(matches!(rx.try_recv(), Ok(Job::Connect { .. })));
            blocked.send(()).unwrap();
            connector.draining[1 - index]
                .take()
                .unwrap()
                .join()
                .unwrap();
            connector.active.take().unwrap().handle.join().unwrap();
        }
    }

    #[test]
    fn idle_timeout_releases_socket_before_next_request() {
        let (tx, rx) = mpsc::sync_channel(1);
        let (notify, closed) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            let mut idle = Some(42);
            let next = next_job(&rx, &mut idle, Duration::from_millis(20), |s| {
                notify.send(*s).unwrap()
            });
            assert!(idle.is_none());
            assert!(matches!(next, Some(Job::Connect { .. })));
        });
        assert_eq!(closed.recv_timeout(Duration::from_secs(2)).unwrap(), 42);
        tx.send(request()).unwrap();
        worker.join().unwrap();
    }
}
