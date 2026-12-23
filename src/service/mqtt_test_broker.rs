//! A scripted MQTT 3.1.1 broker for tests.
//!
//! It speaks just enough of the protocol for libmosquitto: it reads CONNECT and
//! answers with a CONNACK of the scripted return code, answers PINGREQ and
//! SUBSCRIBE, and records CONNECT and PUBLISH. Each accepted connection takes the next
//! entry of the script; when the script is empty the default is used. A connection
//! can also be scripted to stay silent, to close at once, or to answer with raw bytes.

use std::collections::VecDeque;
use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;

/// What the broker does with one accepted connection.
#[derive(Clone, Debug)]
pub enum Reply {
    /// Read CONNECT and answer with a CONNACK carrying this return code. Then behave
    /// as a broker until the client goes away when the code is 0, else close.
    Connack(u8),
    /// Accept the connection and read from it, but never answer.
    Silent,
    /// Close the connection as soon as it is accepted.
    Close,
    /// Read CONNECT, wait this long, then answer as `Connack` does.
    ConnackAfter(Duration, u8),
    /// Read CONNECT, then send these bytes instead of a CONNACK.
    Raw(Vec<u8>),
    /// Accept the login and close the connection right after it.
    AcceptThenClose,
}

/// What the broker has seen so far.
#[derive(Default)]
struct Seen {
    connects: Vec<Connect>,
    /// The topics of the PUBLISH packets.
    published: Vec<String>,
    subscriptions: usize,
    open: usize,
}

/// A CONNECT packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Connect {
    pub clean_session: bool,
    pub keep_alive: u16,
    pub client_id: String,
    pub will: Option<Will>,
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Will {
    pub topic: String,
    pub payload: String,
    pub qos: u8,
    pub retain: bool,
}

impl Connect {
    fn parse(body: &[u8]) -> Self {
        fn text(body: &[u8], at: &mut usize) -> String {
            let len = usize::from(u16::from_be_bytes([body[*at], body[*at + 1]]));
            let start = *at + 2;
            *at = start + len;
            String::from_utf8_lossy(&body[start..*at]).into_owned()
        }
        let mut at = 0;
        text(body, &mut at); // protocol name
        let flags = body[at + 1];
        let keep_alive = u16::from_be_bytes([body[at + 2], body[at + 3]]);
        at += 4;
        let client_id = text(body, &mut at);
        let will = (flags & 0x04 != 0).then(|| Will {
            topic: text(body, &mut at),
            payload: text(body, &mut at),
            qos: (flags >> 3) & 0b11,
            retain: flags & 0x20 != 0,
        });
        let username = (flags & 0x80 != 0).then(|| text(body, &mut at));
        let password = (flags & 0x40 != 0).then(|| text(body, &mut at));
        Self {
            clean_session: flags & 0x02 != 0,
            keep_alive,
            client_id,
            will,
            username,
            password,
        }
    }
}

pub struct FakeBroker {
    port: u16,
    script: Arc<Mutex<VecDeque<Reply>>>,
    conns: Arc<Mutex<Vec<TcpStream>>>,
    stop: Arc<AtomicBool>,
    accepted: Arc<AtomicUsize>,
    seen: Arc<Mutex<Seen>>,
    acceptor: Option<JoinHandle<()>>,
}

impl FakeBroker {
    /// Listen on a free loopback port.
    pub fn start(default: Reply) -> Self {
        Self::listen(0, default)
    }

    /// Listen on this loopback port, which must be free.
    pub fn listen(port: u16, default: Reply) -> Self {
        let listener = TcpListener::bind(("127.0.0.1", port)).expect("bind the fake broker");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let mut broker = Self {
            port,
            script: Arc::default(),
            conns: Arc::default(),
            stop: Arc::default(),
            accepted: Arc::default(),
            seen: Arc::default(),
            acceptor: None,
        };
        let acceptor = {
            let script = broker.script.clone();
            let conns = broker.conns.clone();
            let stop = broker.stop.clone();
            let accepted = broker.accepted.clone();
            let seen = broker.seen.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::SeqCst) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            accepted.fetch_add(1, Ordering::SeqCst);
                            let reply = script
                                .lock()
                                .unwrap()
                                .pop_front()
                                .unwrap_or_else(|| default.clone());
                            if let Ok(copy) = stream.try_clone() {
                                conns.lock().unwrap().push(copy);
                            }
                            let stop = stop.clone();
                            let seen = seen.clone();
                            seen.lock().unwrap().open += 1;
                            std::thread::spawn(move || {
                                let mut stream = stream;
                                serve(&mut stream, reply, &stop, &seen);
                                seen.lock().unwrap().open -= 1;
                                // `conns` holds a copy of the socket, so dropping this
                                // one would not close the connection.
                                let _ = stream.shutdown(Shutdown::Both);
                            });
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(10)),
                    }
                }
                // The listener is dropped here, so the port refuses connections.
            })
        };
        broker.acceptor = Some(acceptor);
        broker
    }

    pub fn port(&self) -> u16 {
        self.port
    }

    /// Replies for the next connections, in order.
    pub fn script(&self, replies: impl IntoIterator<Item = Reply>) {
        self.script.lock().unwrap().extend(replies);
    }

    /// How many connections have been accepted so far.
    pub fn accepted(&self) -> usize {
        self.accepted.load(Ordering::SeqCst)
    }

    /// How many connections neither side has closed yet.
    pub fn open(&self) -> usize {
        self.seen.lock().unwrap().open
    }

    /// The CONNECT packets so far, in order.
    pub fn connects(&self) -> Vec<Connect> {
        self.seen.lock().unwrap().connects.clone()
    }

    /// How many topic filters have been subscribed to so far.
    pub fn subscriptions(&self) -> usize {
        self.seen.lock().unwrap().subscriptions
    }

    /// Whether anything was published to `topic`.
    pub fn has_published(&self, topic: &str) -> bool {
        let seen = self.seen.lock().unwrap();
        seen.published.iter().any(|seen| seen == topic)
    }

    /// Close every connection that is open now, as a crashing broker does.
    pub fn drop_connections(&self) {
        for conn in self.conns.lock().unwrap().drain(..) {
            let _ = conn.shutdown(Shutdown::Both);
        }
    }

    /// Stop listening and close everything. The port then refuses connections.
    pub fn shut_down(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        self.drop_connections();
        if let Some(acceptor) = self.acceptor.take() {
            let _ = acceptor.join();
        }
    }
}

impl Drop for FakeBroker {
    fn drop(&mut self) {
        self.shut_down();
    }
}

/// Read one MQTT packet: the first byte and the body. None when the peer is gone
/// or the broker is stopping.
fn read_packet(stream: &mut TcpStream, stop: &AtomicBool) -> Option<(u8, Vec<u8>)> {
    fn read_exact(stream: &mut TcpStream, stop: &AtomicBool, buf: &mut [u8]) -> Option<()> {
        let mut done = 0;
        while done < buf.len() {
            if stop.load(Ordering::SeqCst) {
                return None;
            }
            match stream.read(&mut buf[done..]) {
                Ok(0) => return None,
                Ok(n) => done += n,
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::WouldBlock
                            | std::io::ErrorKind::TimedOut
                            | std::io::ErrorKind::Interrupted
                    ) => {}
                Err(_) => return None,
            }
        }
        Some(())
    }

    let mut first = [0u8; 1];
    read_exact(stream, stop, &mut first)?;
    let mut remaining = 0usize;
    let mut shift = 0;
    loop {
        let mut byte = [0u8; 1];
        read_exact(stream, stop, &mut byte)?;
        remaining |= ((byte[0] & 0x7f) as usize) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    let mut body = vec![0u8; remaining];
    read_exact(stream, stop, &mut body)?;
    Some((first[0], body))
}

fn serve(stream: &mut TcpStream, reply: Reply, stop: &AtomicBool, seen: &Mutex<Seen>) {
    stream
        .set_read_timeout(Some(Duration::from_millis(100)))
        .unwrap();
    match reply {
        Reply::Close => return,
        Reply::Silent => {
            while read_packet(stream, stop).is_some() {}
            return;
        }
        Reply::Raw(bytes) => {
            if read_packet(stream, stop).is_none() {
                return;
            }
            let _ = stream.write_all(&bytes);
            while read_packet(stream, stop).is_some() {}
            return;
        }
        Reply::Connack(_) | Reply::ConnackAfter(..) | Reply::AcceptThenClose => {
            let (delay, code) = match reply {
                Reply::ConnackAfter(delay, code) => (delay, code),
                Reply::Connack(code) => (Duration::ZERO, code),
                _ => (Duration::ZERO, 0),
            };
            match read_packet(stream, stop) {
                Some((0x10, body)) => seen.lock().unwrap().connects.push(Connect::parse(&body)),
                _ => return,
            }
            std::thread::sleep(delay);
            if stream.write_all(&[0x20, 0x02, 0x00, code]).is_err()
                || code != 0
                || matches!(reply, Reply::AcceptThenClose)
            {
                return;
            }
        }
    }

    while let Some((first, body)) = read_packet(stream, stop) {
        let answer: Option<Vec<u8>> = match first >> 4 {
            // PINGREQ
            12 => Some(vec![0xd0, 0x00]),
            // SUBSCRIBE: one granted QoS 0 per topic filter
            8 => {
                let mut granted = 0u8;
                let mut at = 2;
                while at + 2 <= body.len() {
                    let len = ((body[at] as usize) << 8) | body[at + 1] as usize;
                    at += 2 + len + 1;
                    granted += 1;
                }
                seen.lock().unwrap().subscriptions += usize::from(granted);
                let mut suback = vec![0x90, 2 + granted, body[0], body[1]];
                suback.extend(std::iter::repeat(0u8).take(granted as usize));
                Some(suback)
            }
            // PUBLISH, which the bridge sends with QoS 0
            3 => {
                let end = 2 + usize::from(u16::from_be_bytes([body[0], body[1]]));
                let topic = String::from_utf8_lossy(&body[2..end]).into_owned();
                seen.lock().unwrap().published.push(topic);
                None
            }
            // DISCONNECT
            14 => return,
            _ => None,
        };
        if let Some(answer) = answer {
            if stream.write_all(&answer).is_err() {
                return;
            }
        }
    }
}
