//! The link to the MQTT broker: connecting at start-up and noticing a link that
//! cannot come back.
//!
//! libmosquitto never gives up waiting for a CONNACK, and its message-loop thread
//! ends for good on a protocol error. The service must not depend on either:
//!
//! * [`connect_to_broker`] puts a time limit on every connect attempt and builds a
//!   fresh client for each one;
//! * [`next_event`] turns a disconnect the library does not recover from into an
//!   error, which ends the process. While the library still reconnects by itself,
//!   the process waits, however long the broker is away: not every install starts
//!   it again after an exit.

use anyhow::Context;
use async_channel::{Receiver, TryRecvError};
use mosquitto_rs::{Client, Event, QoS, ReasonCode};
use std::future::Future;
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long the library waits before it reconnects by itself once a session is up.
/// This is its own default.
const RECONNECT_DELAY: Duration = Duration::from_secs(1);

/// The same while a connect attempt is being judged and after it has failed. The next
/// attempt has a client of its own, so a failed one stays quiet until it is dropped.
const PARKED_DELAY: Duration = Duration::from_secs(60 * 60);

/// How much longer than the keep-alive to wait for the library to close a connection.
const RELEASE_MARGIN: Duration = Duration::from_secs(30);

/// How long the library's thread gets to go to sleep after it sent `Disconnected`.
/// It sends the event from inside a callback, which is still running then.
const RELEASE_SETTLE: Duration = Duration::from_secs(1);

#[derive(Clone, Copy, Debug)]
pub struct ConnectTiming {
    /// How many refused attempts to accept before giving up, see [`Refused`].
    pub attempts: usize,
    /// How long to wait for the broker's CONNACK on one attempt, once the TCP
    /// connection is open. A broker on the local network answers in milliseconds.
    pub attempt_timeout: Duration,
    /// Pause between two attempts.
    pub retry_delay: Duration,
    /// MQTT keep-alive interval of the session.
    pub keep_alive: Duration,
}

impl Default for ConnectTiming {
    fn default() -> Self {
        Self {
            attempts: 30,
            attempt_timeout: Duration::from_secs(10),
            retry_delay: Duration::from_secs(2),
            keep_alive: Duration::from_secs(120),
        }
    }
}

pub struct BrokerConnect<'a> {
    pub host: &'a str,
    pub port: u16,
    pub username: Option<&'a str>,
    pub password: Option<&'a str>,
    pub bind_address: Option<&'a str>,
    pub client_id: &'a str,
    /// Topic that receives "offline" when the session ends without a DISCONNECT.
    pub will_topic: &'a str,
    pub timing: ConnectTiming,
}

/// A client with the session settings and its events, not connected yet. Fails on
/// settings the library does not accept, such as a password without a username.
fn new_client(cfg: &BrokerConnect<'_>) -> anyhow::Result<(Client, Receiver<Event>)> {
    let client = Client::with_id(cfg.client_id, true)?;
    client.set_last_will(cfg.will_topic, "offline", QoS::AtMostOnce, false)?;
    client.set_username_and_password(cfg.username, cfg.password)?;
    client.set_reconnect_delay(PARKED_DELAY, PARKED_DELAY, false)?;
    let events = client.subscriber().context("a new client has its events")?;
    Ok((client, events))
}

/// Wait up to `limit` for `connect`, not counting its first poll. That one looks up the
/// name and opens the TCP connection, and blocks until both are done.
async fn answer_within<T>(limit: Duration, connect: impl Future<Output = T>) -> Option<T> {
    let mut connect = std::pin::pin!(connect);
    tokio::select! {
        biased;
        answer = &mut connect => Some(answer),
        () = std::future::ready(()) => tokio::time::timeout(limit, connect).await.ok(),
    }
}

/// One connect attempt.
async fn connect_once(
    client: &Client,
    events: &Receiver<Event>,
    cfg: &BrokerConnect<'_>,
) -> anyhow::Result<()> {
    let timing = cfg.timing;
    let connect = client.connect(
        cfg.host,
        cfg.port.into(),
        timing.keep_alive,
        cfg.bind_address,
    );
    let status = answer_within(timing.attempt_timeout, connect)
        .await
        .ok_or_else(|| {
            anyhow::anyhow!(
                "the broker did not answer within {} s",
                timing.attempt_timeout.as_secs_f32()
            )
        })??;
    hand_over(client, events, timing.attempt_timeout).await?;
    log::info!(
        "Connected to mqtt broker {}:{}, status={status}",
        cfg.host,
        cfg.port
    );
    Ok(())
}

/// Leave the session to the library, which from here on restores a lost connection after
/// a second.
///
/// If the connection has ended already, the library may have picked the long delay before
/// the short one was set. Then nothing more comes from it, and the attempt has failed. A
/// client given up on here may still log in once more. The next attempt ends that session,
/// because it brings the same client id.
async fn hand_over(
    client: &Client,
    events: &Receiver<Event>,
    limit: Duration,
) -> anyhow::Result<()> {
    client.set_reconnect_delay(RECONNECT_DELAY, RECONNECT_DELAY, false)?;
    // The first event is `Connected`. It stays for the caller when nothing follows it.
    if events.len() < 2 {
        return Ok(());
    }
    let session = async {
        let mut up = false;
        while !up || !events.is_empty() {
            match events.recv().await {
                Ok(Event::Connected(status)) => up = status.is_successful(),
                Ok(Event::Disconnected(_)) => up = false,
                Ok(Event::Message(_)) => {}
                Err(_) => return false,
            }
        }
        true
    };
    if !tokio::time::timeout(limit, session).await.unwrap_or(false) {
        client.set_reconnect_delay(PARKED_DELAY, PARKED_DELAY, false)?;
        anyhow::bail!("the broker closed the connection right after accepting it");
    }
    Ok(())
}

/// How a connect attempt failed.
#[derive(Debug, PartialEq, Eq)]
enum Failure {
    /// Nothing listens there, or the name is unknown. No connection was opened.
    NoConnection,
    /// The broker refused the login.
    LoginRefused,
    /// The broker accepted the connection and did not answer, or closed it.
    NoAnswer,
}

impl Failure {
    fn of(err: &anyhow::Error) -> Self {
        match err.downcast_ref() {
            Some(mosquitto_rs::Error::RejectedConnection(_)) => Self::LoginRefused,
            Some(_) => Self::NoConnection,
            None => Self::NoAnswer,
        }
    }
}

/// Counts the refused attempts.
///
/// Once the broker has accepted a connection and left it without an answer, it may still
/// be starting. From then on only a refused login counts, until the broker answers one.
#[derive(Default)]
struct Refused {
    count: usize,
    waiting: bool,
}

impl Refused {
    fn add(&mut self, failure: &Failure) {
        match failure {
            Failure::NoAnswer => self.waiting = true,
            Failure::NoConnection => self.count += usize::from(!self.waiting),
            Failure::LoginRefused => {
                self.waiting = false;
                self.count += 1;
            }
        }
    }
}

/// Drop the client of a failed attempt once the library has closed its connection.
///
/// Dropping a client cancels the library's thread. A thread that is cancelled while it
/// closes the socket leaves the closed descriptor in the client, and the drop closes it
/// again. By then it can belong to another connection. After `Disconnected` the socket
/// is closed and the thread sleeps for [`PARKED_DELAY`].
///
/// `limit` is longer than the keep-alive. When that runs out, the library closes a
/// connection nobody answers on. The client is dropped at the limit in any case.
fn release(client: Client, events: Receiver<Event>, limit: Duration) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let deadline = Instant::now() + limit;
        while Instant::now() < deadline {
            match events.try_recv() {
                Ok(Event::Disconnected(_)) | Err(TryRecvError::Closed) => break,
                Ok(_) => {}
                Err(TryRecvError::Empty) => std::thread::sleep(Duration::from_millis(100)),
            }
        }
        std::thread::sleep(RELEASE_SETTLE);
        drop(client);
    })
}

/// Connect to the broker. Returns the client and its events.
///
/// Gives up after `timing.attempts` refused attempts: nothing listens there, the name is
/// unknown, or the broker rejects the login. It waits for a broker that has accepted a
/// connection without answering within `timing.attempt_timeout`, see [`Refused`], because
/// not every install starts the bridge again after an exit.
/// Settings the library does not accept are an error at once: no retry helps there.
///
/// Each attempt gets a new client. `Client::connect` parks its completion channel
/// inside the client, and a CONNACK that arrives after the attempt was given up on
/// makes the client disconnect itself and stop its message loop. A later `connect`
/// on that client waits for an answer that never comes.
pub async fn connect_to_broker(
    cfg: &BrokerConnect<'_>,
) -> anyhow::Result<(Client, Receiver<Event>)> {
    let mut attempts = 0;
    let mut refused = Refused::default();
    loop {
        attempts += 1;
        let (client, events) = new_client(cfg)?;
        log::info!(
            "Attempting connection to mqtt broker {}:{}...",
            cfg.host,
            cfg.port
        );
        let Err(err) = connect_once(&client, &events, cfg).await else {
            return Ok((client, events));
        };
        let failure = Failure::of(&err);
        if failure == Failure::NoConnection {
            drop(client);
        } else {
            release(client, events, cfg.timing.keep_alive + RELEASE_MARGIN);
        }
        log::error!(
            "Failed to connect to mqtt broker {}:{}: {err:#}",
            cfg.host,
            cfg.port
        );
        refused.add(&failure);
        if refused.count >= cfg.timing.attempts {
            return Err(err.context(format!(
                "Failed to connect to mqtt broker after {attempts} attempts"
            )));
        }
        tokio::time::sleep(cfg.timing.retry_delay).await;
    }
}

/// Whether the library stops reconnecting after a disconnect with this reason.
///
/// These are the error codes after which `mosquitto_loop_forever` returns (libmosquitto
/// 2.0.9, `lib/loop.c`). After the others, such as a lost connection (7) or a missed
/// keep-alive (19), it tries again every second. A disconnect the client asked for (0)
/// also ends the thread, and closes the event channel.
fn library_gave_up(reason: ReasonCode) -> bool {
    matches!(
        reason.0,
        1 | 2 | 3 | 6 | 8 | 9 | 10 | 11 | 12 | 13 | 15 | 16
    )
}

/// The next event, or `None` once the channel is closed. Fails on a disconnect after
/// which the library does not reconnect.
pub async fn next_event(subscriber: &Receiver<Event>) -> anyhow::Result<Option<Event>> {
    let Ok(event) = subscriber.recv().await else {
        return Ok(None);
    };
    if let Event::Disconnected(reason) = &event {
        anyhow::ensure!(
            !library_gave_up(*reason),
            "the MQTT library has ended the broker connection and will not reconnect \
             (libmosquitto error {})",
            reason.0
        );
    }
    Ok(Some(event))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::mqtt_test_broker::{FakeBroker, Reply, Will};
    use mosquitto_rs::ConnectionStatus;

    /// Long enough for any machine. Only a hang reaches it.
    const HANG: Duration = Duration::from_secs(90);

    /// For attempts that are meant to time out.
    fn fast_timing(attempts: usize) -> ConnectTiming {
        ConnectTiming {
            attempts,
            attempt_timeout: Duration::from_secs(1),
            retry_delay: Duration::from_millis(20),
            keep_alive: Duration::from_secs(120),
        }
    }

    /// For attempts that are meant to be answered, however slow the machine is.
    fn patient_timing(attempts: usize) -> ConnectTiming {
        ConnectTiming {
            attempt_timeout: HANG,
            ..fast_timing(attempts)
        }
    }

    fn config(port: u16, timing: ConnectTiming) -> BrokerConnect<'static> {
        BrokerConnect {
            host: "127.0.0.1",
            port,
            username: None,
            password: None,
            bind_address: None,
            client_id: "govee2mqtt/test",
            will_topic: "gv2mqtt/availability",
            timing,
        }
    }

    /// Fail the test, instead of hanging it, when `future` does not finish.
    async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
        tokio::time::timeout(HANG, future)
            .await
            .unwrap_or_else(|_| panic!("{what} did not finish within {HANG:?}"))
    }

    async fn eventually(what: &str, mut holds: impl FnMut() -> bool) {
        within(what, async {
            while !holds() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
    }

    async fn finished<T>(what: &str, thread: JoinHandle<T>) -> T {
        eventually(what, || thread.is_finished()).await;
        thread.join().unwrap()
    }

    #[test]
    fn the_bridge_waits_10_s_for_an_answer_and_gives_up_after_30_attempts() {
        let timing = ConnectTiming::default();
        assert_eq!(timing.attempts, 30);
        assert_eq!(timing.attempt_timeout, Duration::from_secs(10));
        assert_eq!(timing.retry_delay, Duration::from_secs(2));
        assert_eq!(timing.keep_alive, Duration::from_secs(120));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silent_broker_is_a_failed_attempt_not_a_hang() {
        // The broker accepts the TCP connection and sends no CONNACK, or closes it. That
        // happens more often than refused attempts are accepted.
        let broker = FakeBroker::start(Reply::Connack(0));
        broker.script([Reply::Silent, Reply::Close, Reply::Silent, Reply::Close]);
        let cfg = config(broker.port(), fast_timing(1));
        within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the bridge does not give up on it");
        assert!(broker.accepted() >= 5, "{}", broker.accepted());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connects_when_the_broker_answers_after_silent_attempts() {
        let broker = FakeBroker::start(Reply::Connack(0));
        broker.script([Reply::Silent, Reply::Silent]);
        // A slow machine can miss the time limit on an answered attempt as well. It then
        // needs one more attempt.
        let cfg = config(broker.port(), fast_timing(1));
        let (client, _events) = within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("an attempt after the silent ones is answered");
        assert!(broker.accepted() >= 3, "{}", broker.accepted());
        // The connection that came out of it works.
        within(
            "subscribe",
            client.subscribe("gv2mqtt/test/#", QoS::AtMostOnce),
        )
        .await
        .expect("the session is usable");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn finds_a_broker_that_starts_between_two_attempts() {
        // The broker host comes up while the service is already retrying. With a
        // client kept across attempts, its own reconnect thread can complete the
        // connection between two attempts and end up unable to deliver the answer.
        // The port is below the range that other tests are given ports from.
        let first = 20_000 + (std::process::id() % 10_000) as u16;
        let port = (first..32_000)
            .find(|port| std::net::TcpListener::bind(("127.0.0.1", *port)).is_ok())
            .expect("a free port");
        let starter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            FakeBroker::listen(port, Reply::Connack(0))
        });
        let timing = ConnectTiming {
            retry_delay: Duration::from_secs(2),
            ..patient_timing(1000)
        };
        let cfg = config(port, timing);
        within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the broker is found once it is up");
        let _broker = starter.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_that_comes_after_the_time_limit_does_not_spoil_the_next_attempt() {
        // The first connection is answered 500 ms after the limit, while the service
        // is between two attempts.
        let timing = ConnectTiming {
            retry_delay: Duration::from_secs(1),
            ..fast_timing(1)
        };
        within("an answer after the limit", async {
            loop {
                let broker = FakeBroker::start(Reply::Connack(0));
                broker.script([Reply::ConnackAfter(Duration::from_millis(1500), 0)]);
                let cfg = config(broker.port(), timing);
                let (client, _events) = connect_to_broker(&cfg)
                    .await
                    .expect("a later attempt connects");
                client
                    .subscribe("gv2mqtt/test/#", QoS::AtMostOnce)
                    .await
                    .expect("the session is usable");
                // A slow machine can notice the limit only when the answer is there.
                if broker.accepted() > 1 {
                    break;
                }
            }
        })
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_login_counts_as_a_failed_attempt() {
        let broker = FakeBroker::start(Reply::Connack(0));
        broker.script([Reply::Connack(5), Reply::Connack(3)]);
        let cfg = config(broker.port(), patient_timing(5));
        within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the third attempt is accepted");
        assert_eq!(broker.accepted(), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gives_up_after_the_attempt_limit() {
        let broker = FakeBroker::start(Reply::Connack(5));
        let cfg = config(broker.port(), patient_timing(3));
        let err = within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .err()
            .expect("a broker that refuses every login is a failure");
        assert!(format!("{err:#}").contains("after 3 attempts"), "{err:#}");
        assert_eq!(broker.accepted(), 3);

        // Nothing listens on this port.
        let cfg = config(1, fast_timing(3));
        let err = within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .err()
            .expect("a broker that is not there is a failure");
        assert!(format!("{err:#}").contains("after 3 attempts"), "{err:#}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_the_library_refuses_fail_at_once() {
        let broker = FakeBroker::start(Reply::Connack(0));
        let cfg = BrokerConnect {
            password: Some("a password without a username"),
            ..config(broker.port(), fast_timing(3))
        };
        let err = within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .err()
            .expect("a password without a username is refused");
        assert!(!format!("{err:#}").contains("attempts"), "{err:#}");
        assert_eq!(broker.accepted(), 0, "no connection was tried");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn every_attempt_brings_the_login_and_the_last_will() {
        let broker = FakeBroker::start(Reply::Connack(0));
        broker.script([Reply::Connack(5)]);
        let cfg = BrokerConnect {
            username: Some("bridge"),
            password: Some("fixture-password"),
            ..config(broker.port(), patient_timing(5))
        };
        within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the second attempt is accepted");
        let connects = broker.connects();
        assert_eq!(connects.len(), 2);
        for connect in connects {
            assert!(connect.clean_session);
            assert_eq!(connect.keep_alive, 120);
            // One id for all attempts: the broker then ends an abandoned session when
            // the next one starts, and its last will cannot come later than that.
            assert_eq!(connect.client_id, "govee2mqtt/test");
            assert_eq!(connect.username.as_deref(), Some("bridge"));
            assert_eq!(connect.password.as_deref(), Some("fixture-password"));
            assert_eq!(
                connect.will,
                Some(Will {
                    topic: "gv2mqtt/availability".to_string(),
                    payload: "offline".to_string(),
                    qos: 0,
                    retain: false,
                })
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_closed_right_after_the_login_does_not_stay_dead() {
        let broker = FakeBroker::start(Reply::Connack(0));
        broker.script([Reply::AcceptThenClose]);
        let cfg = config(broker.port(), fast_timing(1));
        let (client, _events) = within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the broker accepts the login");
        // Either the attempt noticed the end, or the library reconnects a second later.
        within("a usable session", async {
            while client
                .subscribe("gv2mqtt/test/#", QoS::AtMostOnce)
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
        .await;
    }

    #[tokio::test]
    async fn the_time_limit_starts_after_the_connection_is_open() {
        // Stands in for `Client::connect`: it blocks for longer than the limit, as a slow
        // name lookup does, and the answer takes a moment after that.
        let connect = async {
            std::thread::sleep(Duration::from_millis(300));
            tokio::time::sleep(Duration::from_millis(50)).await;
            "answer"
        };
        let answer = answer_within(Duration::from_millis(100), connect).await;
        assert_eq!(answer, Some("answer"));

        let never = answer_within(Duration::from_millis(100), std::future::pending::<()>());
        assert_eq!(within("the time limit", never).await, None);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_client_is_not_dropped_before_its_connection_is_closed() {
        let broker = FakeBroker::start(Reply::Silent);
        let cfg = config(broker.port(), fast_timing(1));
        let (client, events) = new_client(&cfg).unwrap();
        let err = within("the attempt", connect_once(&client, &events, &cfg))
            .await
            .expect_err("the broker does not answer");
        assert!(
            format!("{err:#}").contains("did not answer within"),
            "{err:#}"
        );
        assert_eq!(Failure::of(&err), Failure::NoAnswer);
        let released = release(client, events, HANG);
        eventually("the connection at the broker", || broker.open() == 1).await;
        // Longer than a drop that does not wait for the library needs. The library
        // itself closes the connection only when the keep-alive of 120 s runs out.
        tokio::time::sleep(2 * RELEASE_SETTLE).await;
        assert_eq!(broker.open(), 1, "the client was dropped too early");
        broker.drop_connections();
        finished("the release", released).await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_client_does_not_outlive_the_limit() {
        let cfg = config(1, fast_timing(1));
        let (client, events) = new_client(&cfg).unwrap();
        // Never connected, so there is no event.
        let released = release(client, events, Duration::from_millis(300));
        finished("the release", released).await;
    }

    /// A client the broker has just accepted, before the bridge takes over.
    async fn accepted_client(broker: &FakeBroker) -> (Client, Receiver<Event>) {
        let cfg = config(broker.port(), patient_timing(1));
        let (client, events) = new_client(&cfg).unwrap();
        let connect = client.connect(cfg.host, cfg.port.into(), cfg.timing.keep_alive, None);
        within("the login", connect)
            .await
            .expect("the broker accepts the login");
        (client, events)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_that_has_ended_is_not_taken_for_a_session() {
        let broker = FakeBroker::start(Reply::Silent);
        broker.script([Reply::AcceptThenClose]);
        let (client, events) = accepted_client(&broker).await;
        // `Connected` and `Disconnected`. The library now waits out the long delay.
        eventually("the end of the connection", || events.len() == 2).await;
        let err = hand_over(&client, &events, Duration::from_secs(3))
            .await
            .expect_err("the connection is gone");
        assert_eq!(Failure::of(&err), Failure::NoAnswer);
        finished(
            "the release",
            release(client, events, Duration::from_millis(300)),
        )
        .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_connection_the_library_restores_at_once_is_kept() {
        let broker = FakeBroker::start(Reply::Connack(0));
        let (client, events) = accepted_client(&broker).await;
        client
            .set_reconnect_delay(RECONNECT_DELAY, RECONNECT_DELAY, false)
            .unwrap();
        broker.drop_connections();
        eventually("the end of the connection", || events.len() >= 2).await;
        hand_over(&client, &events, HANG)
            .await
            .expect("the library reconnects");
        // No other client logs in, which would end this session at the broker.
        assert_eq!(broker.accepted(), 2);
        within(
            "subscribe",
            client.subscribe("gv2mqtt/test/#", QoS::AtMostOnce),
        )
        .await
        .expect("the session is usable");
    }

    #[test]
    fn refused_connections_count_until_the_broker_has_accepted_one() {
        use Failure::*;
        let mut refused = Refused::default();
        let mut after = |failures: &[Failure]| {
            failures.iter().for_each(|failure| refused.add(failure));
            refused.count
        };
        assert_eq!(after(&[NoConnection, NoConnection]), 2);
        // The broker host is up, and goes down again for a long time.
        assert_eq!(after(&[NoAnswer, NoConnection, NoConnection, NoAnswer]), 2);
        // A login the broker refuses counts in any case. After that the broker is known
        // to answer, and refused connections count again.
        assert_eq!(after(&[LoginRefused, NoConnection]), 4);
    }

    #[tokio::test]
    async fn a_message_right_after_the_login_is_not_the_end_of_the_connection() {
        let (tx, events) = async_channel::unbounded();
        for event in [
            Event::Connected(ConnectionStatus(0)),
            Event::Message(mosquitto_rs::Message::default()),
        ] {
            tx.try_send(event).unwrap();
        }
        let cfg = config(1, fast_timing(1));
        let (client, _) = new_client(&cfg).unwrap();
        hand_over(&client, &events, HANG)
            .await
            .expect("the session is up");
    }

    /// Counts the library's threads and the open files of the whole process, so it runs
    /// its checks in a process of its own.
    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn failed_attempts_leave_no_client_behind() {
        const CHILD: &str = "GOVEE_TEST_FAILED_ATTEMPTS";
        if std::env::var_os(CHILD).is_none() {
            let test = "service::mqtt_link::tests::failed_attempts_leave_no_client_behind";
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", test, "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let text = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success(), "{output:?}");
            assert!(text.contains("1 passed"), "the child ran the test: {text}");
            return;
        }

        fn library_threads() -> usize {
            let tasks = std::fs::read_dir("/proc/self/task").unwrap();
            tasks
                .filter_map(|task| std::fs::read_to_string(task.ok()?.path().join("comm")).ok())
                .filter(|name| name.trim_end() == "mosquitto loop")
                .count()
        }
        fn open_files() -> usize {
            std::fs::read_dir("/proc/self/fd").unwrap().count()
        }

        let broker = FakeBroker::start(Reply::Connack(0));
        let first = config(broker.port(), patient_timing(1));
        let _first = within("connect_to_broker", connect_to_broker(&first))
            .await
            .unwrap();
        eventually("the first session", || broker.open() == 1).await;
        let files = open_files();

        let refusing = FakeBroker::start(Reply::Connack(5));
        let refused = config(refusing.port(), patient_timing(20));
        within("connect_to_broker", connect_to_broker(&refused))
            .await
            .err()
            .expect("every login is refused");
        drop(refusing);
        let nothing_listens = config(1, fast_timing(20));
        within("connect_to_broker", connect_to_broker(&nothing_listens))
            .await
            .err()
            .expect("every connection is refused");

        eventually("the end of the failed clients", || library_threads() == 1).await;
        eventually("the end of their files", || open_files() == files).await;
    }

    #[test]
    fn the_library_gives_up_after_these_errors_only() {
        // The list in `mosquitto_loop_forever`, by the names in `mosquitto.h`: NOMEM,
        // PROTOCOL, INVAL, NOT_FOUND, TLS, PAYLOAD_SIZE, NOT_SUPPORTED, AUTH, ACL_DENIED,
        // UNKNOWN, EAI, PROXY.
        let fatal = [1, 2, 3, 6, 8, 9, 10, 11, 12, 13, 15, 16];
        for code in -4..=40 {
            assert_eq!(
                library_gave_up(ReasonCode(code)),
                fatal.contains(&code),
                "{code}"
            );
        }
    }

    #[tokio::test]
    async fn events_pass_through_and_only_a_final_disconnect_is_an_error() {
        // What a broker looks like that is away, silent or refusing the login for a
        // long time: none of it is a reason to stop waiting.
        let (tx, rx) = async_channel::unbounded();
        for _ in 0..1000 {
            for reason in [7, 19, 5, 14] {
                tx.send(Event::Disconnected(ReasonCode(reason)))
                    .await
                    .unwrap();
            }
            tx.send(Event::Connected(ConnectionStatus(5)))
                .await
                .unwrap();
        }
        for _ in 0..1000 {
            for _ in 0..4 {
                assert!(matches!(
                    next_event(&rx).await.unwrap(),
                    Some(Event::Disconnected(_))
                ));
            }
            assert!(matches!(
                next_event(&rx).await.unwrap(),
                Some(Event::Connected(_))
            ));
        }
        tx.send(Event::Disconnected(ReasonCode(2))).await.unwrap();
        let err = next_event(&rx)
            .await
            .expect_err("a protocol error is final");
        assert!(format!("{err:#}").contains("will not reconnect"), "{err:#}");
    }

    #[tokio::test]
    async fn a_closed_channel_ends_the_events() {
        let (tx, rx) = async_channel::unbounded();
        drop(tx);
        assert!(next_event(&rx).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_library_reports_a_protocol_error_and_recovers_from_a_lost_connection() {
        // The codes above are only right if the library behaves like this.
        let broker = FakeBroker::start(Reply::Connack(0));
        let cfg = config(broker.port(), patient_timing(1));
        let (_client, events) = within("connect_to_broker", connect_to_broker(&cfg))
            .await
            .unwrap();
        within("the first session", next_event(&events))
            .await
            .unwrap();

        // Lost, closed at once on the reconnect, refused on the next, then accepted.
        broker.script([Reply::Close, Reply::Connack(5)]);
        broker.drop_connections();
        within("the reconnect", async {
            loop {
                match next_event(&events).await.expect("the library retries") {
                    Some(Event::Connected(status)) if status.is_successful() => break,
                    Some(_) => {}
                    None => panic!("the library has ended"),
                }
            }
        })
        .await;
        assert_eq!(broker.accepted(), 4);

        // Something that does not speak MQTT answers the reconnect. The library treats
        // that as a fatal protocol error, and its loop thread ends.
        broker.script([Reply::Raw(vec![0x00, 0x00])]);
        broker.drop_connections();
        within("the end", async {
            while next_event(&events).await.is_ok() {}
        })
        .await;
        assert_eq!(broker.accepted(), 5);
    }
}
