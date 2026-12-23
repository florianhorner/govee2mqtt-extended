//! The link to the MQTT broker: connecting at start-up and noticing a link that
//! does not come back.
//!
//! libmosquitto never gives up waiting for a CONNACK, and its message-loop thread
//! ends for good on a protocol error. The service must not depend on either, so
//! both ends are bounded here:
//!
//! * [`connect_to_broker`] puts a time limit on every connect attempt and builds a
//!   fresh client for each one;
//! * [`LinkWatch`] turns "disconnected for too long" into an error, which ends the
//!   process so that the Home Assistant Supervisor starts it again.

use async_channel::Receiver;
use mosquitto_rs::{Client, Event, QoS};
use std::time::Duration;
use tokio::time::Instant;

/// How long the link may stay down before [`LinkWatch`] reports it.
pub const LINK_DOWN_LIMIT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug)]
pub struct ConnectTiming {
    /// How many times to try before giving up.
    pub attempts: usize,
    /// How long to wait for the broker's CONNACK on one attempt. A broker on the
    /// local network answers in milliseconds.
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

/// A client with the session settings, not connected yet. Fails on settings the
/// library does not accept, such as a password without a username.
fn new_client(cfg: &BrokerConnect<'_>) -> anyhow::Result<Client> {
    let client = Client::with_id(cfg.client_id, true)?;
    client.set_last_will(cfg.will_topic, "offline", QoS::AtMostOnce, false)?;
    client.set_username_and_password(cfg.username, cfg.password)?;
    Ok(client)
}

/// One connect attempt.
async fn connect_once(client: &Client, cfg: &BrokerConnect<'_>) -> anyhow::Result<()> {
    let timing = cfg.timing;
    let status = tokio::time::timeout(
        timing.attempt_timeout,
        client.connect(
            cfg.host,
            cfg.port.into(),
            timing.keep_alive,
            cfg.bind_address,
        ),
    )
    .await
    .map_err(|_| {
        anyhow::anyhow!(
            "the broker did not answer within {} s",
            timing.attempt_timeout.as_secs_f32()
        )
    })??;
    log::info!(
        "Connected to mqtt broker {}:{}, status={status}",
        cfg.host,
        cfg.port
    );
    Ok(())
}

/// Connect to the broker, trying up to `timing.attempts` times.
///
/// An attempt fails when the connection is refused, when the broker rejects the
/// login, or when the broker does not answer within `timing.attempt_timeout`.
/// Settings the library does not accept are an error at once: no retry helps there.
///
/// Each attempt gets a new client. `Client::connect` parks its completion channel
/// inside the client, and a CONNACK that arrives after the attempt was given up on
/// makes the client disconnect itself and stop its message loop. A later `connect`
/// on that client waits for an answer that never comes. Dropping the client stops
/// its loop thread.
pub async fn connect_to_broker(cfg: &BrokerConnect<'_>) -> anyhow::Result<Client> {
    let attempts = cfg.timing.attempts;
    let mut last_error = None;
    for attempt in 1..=attempts {
        let client = new_client(cfg)?;
        log::info!(
            "Attempting connection to mqtt broker {}:{}...",
            cfg.host,
            cfg.port
        );
        match connect_once(&client, cfg).await {
            Ok(()) => return Ok(client),
            Err(err) => {
                drop(client);
                log::error!(
                    "Failed to connect to mqtt broker {}:{}: {err:#}",
                    cfg.host,
                    cfg.port
                );
                last_error = Some(err);
                if attempt < attempts {
                    tokio::time::sleep(cfg.timing.retry_delay).await;
                }
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| anyhow::anyhow!("no connection attempts were configured"))
        .context(format!(
            "Failed to connect to mqtt broker after {attempts} attempts"
        )))
}

/// Reads the client's events and reports a link that stays down.
///
/// The clock starts at the first `Disconnected` event and stops at the first
/// successful `Connected` one. Repeated `Disconnected` events and refused logins
/// do not restart it, and it also runs while no event arrives at all, which is how
/// a message loop that has ended shows itself.
pub struct LinkWatch {
    limit: Duration,
    down_since: Option<Instant>,
}

impl LinkWatch {
    pub fn new(limit: Duration) -> Self {
        Self {
            limit,
            down_since: None,
        }
    }

    /// The next event, or `None` once the channel is closed. Fails when the link
    /// has been down longer than the limit.
    pub async fn next_event(
        &mut self,
        subscriber: &Receiver<Event>,
    ) -> anyhow::Result<Option<Event>> {
        let received = match self.down_since {
            Some(since) => tokio::time::timeout_at(since + self.limit, subscriber.recv())
                .await
                .map_err(|_| {
                    anyhow::anyhow!(
                        "the MQTT broker connection has been down for more than {} s",
                        self.limit.as_secs()
                    )
                })?,
            None => subscriber.recv().await,
        };
        let Ok(event) = received else {
            return Ok(None);
        };
        match &event {
            Event::Disconnected(_) => {
                self.down_since.get_or_insert_with(Instant::now);
            }
            Event::Connected(status) if status.is_successful() => self.down_since = None,
            _ => {}
        }
        Ok(Some(event))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::mqtt_test_broker::{FakeBroker, Reply};
    use mosquitto_rs::{ConnectionStatus, ReasonCode};

    fn fast_timing(attempts: usize) -> ConnectTiming {
        ConnectTiming {
            attempts,
            attempt_timeout: Duration::from_millis(300),
            retry_delay: Duration::from_millis(20),
            keep_alive: Duration::from_secs(120),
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
    async fn within<T>(secs: u64, what: &str, future: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(Duration::from_secs(secs), future)
            .await
            .unwrap_or_else(|_| panic!("{what} did not finish within {secs} s"))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn silent_broker_is_a_failed_attempt_not_a_hang() {
        // The broker accepts the TCP connection and never sends a CONNACK.
        let broker = FakeBroker::start(Reply::Silent);
        let cfg = config(broker.port(), fast_timing(3));
        let err = within(10, "connect_to_broker", connect_to_broker(&cfg))
            .await
            .err()
            .expect("a broker that never answers is a failure");
        let text = format!("{err:#}");
        assert!(text.contains("after 3 attempts"), "{text}");
        assert!(text.contains("did not answer within"), "{text}");
        assert_eq!(broker.accepted(), 3, "every attempt reached the broker");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn connects_when_the_broker_answers_after_silent_attempts() {
        let broker = FakeBroker::start(Reply::Connack(0));
        broker.script([Reply::Silent, Reply::Silent]);
        let cfg = config(broker.port(), fast_timing(5));
        let client = within(10, "connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the third attempt is answered");
        assert_eq!(broker.accepted(), 3);
        // The connection that came out of it works.
        within(
            5,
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
        let mut broker = FakeBroker::start(Reply::Connack(0));
        let port = broker.port();
        broker.shut_down();
        let starter = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(500)).await;
            FakeBroker::listen(port, Reply::Connack(0))
        });
        let timing = ConnectTiming {
            retry_delay: Duration::from_secs(2),
            attempt_timeout: Duration::from_secs(3),
            ..fast_timing(10)
        };
        let cfg = config(port, timing);
        within(15, "connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the broker is found once it is up");
        let _broker = starter.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_answer_that_comes_after_the_time_limit_does_not_spoil_the_next_attempt() {
        // The first connection is answered 500 ms after the limit, while the service
        // is between two attempts.
        let broker = FakeBroker::start(Reply::Connack(0));
        broker.script([Reply::ConnackAfter(Duration::from_millis(800), 0)]);
        let timing = ConnectTiming {
            retry_delay: Duration::from_secs(1),
            ..fast_timing(3)
        };
        let cfg = config(broker.port(), timing);
        within(10, "connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the second attempt connects");
        assert_eq!(broker.accepted(), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_refused_login_counts_as_a_failed_attempt() {
        let broker = FakeBroker::start(Reply::Connack(0));
        broker.script([Reply::Connack(5), Reply::Connack(3)]);
        let cfg = config(broker.port(), fast_timing(5));
        within(10, "connect_to_broker", connect_to_broker(&cfg))
            .await
            .expect("the third attempt is accepted");
        assert_eq!(broker.accepted(), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn gives_up_after_the_attempt_limit() {
        let broker = FakeBroker::start(Reply::Close);
        let cfg = config(broker.port(), fast_timing(3));
        let err = within(10, "connect_to_broker", connect_to_broker(&cfg))
            .await
            .err()
            .expect("a broker that closes every connection is a failure");
        assert!(format!("{err:#}").contains("after 3 attempts"), "{err:#}");
        assert_eq!(broker.accepted(), 3);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn settings_the_library_refuses_fail_at_once() {
        let broker = FakeBroker::start(Reply::Connack(0));
        let cfg = BrokerConnect {
            password: Some("a password without a username"),
            ..config(broker.port(), fast_timing(3))
        };
        let err = within(10, "connect_to_broker", connect_to_broker(&cfg))
            .await
            .err()
            .expect("a password without a username is refused");
        assert!(!format!("{err:#}").contains("attempts"), "{err:#}");
        assert_eq!(broker.accepted(), 0, "no connection was tried");
    }

    fn disconnected() -> Event {
        Event::Disconnected(ReasonCode(7))
    }

    fn connected(code: i32) -> Event {
        Event::Connected(ConnectionStatus(code))
    }

    #[tokio::test]
    async fn watch_passes_events_through_and_stops_the_clock_on_a_successful_connect() {
        let (tx, rx) = async_channel::unbounded();
        let mut watch = LinkWatch::new(Duration::from_millis(300));
        tx.send(disconnected()).await.unwrap();
        tx.send(connected(0)).await.unwrap();
        assert!(matches!(
            watch.next_event(&rx).await.unwrap(),
            Some(Event::Disconnected(_))
        ));
        assert!(matches!(
            watch.next_event(&rx).await.unwrap(),
            Some(Event::Connected(_))
        ));
        // Connected: a quiet link is fine for much longer than the limit.
        let quiet = tokio::time::timeout(Duration::from_millis(900), watch.next_event(&rx)).await;
        assert!(quiet.is_err(), "no error while the link is up: {quiet:?}");
    }

    #[tokio::test]
    async fn watch_fails_when_the_link_stays_down_and_silent() {
        // What a message loop that has ended looks like: one Disconnected, then nothing.
        let (tx, rx) = async_channel::unbounded();
        let mut watch = LinkWatch::new(Duration::from_millis(300));
        tx.send(disconnected()).await.unwrap();
        watch.next_event(&rx).await.unwrap();
        let started = Instant::now();
        let err = within(5, "next_event", watch.next_event(&rx))
            .await
            .expect_err("the clock runs out");
        assert!(format!("{err:#}").contains("has been down"), "{err:#}");
        assert!(started.elapsed() >= Duration::from_millis(250));
        drop(tx);
    }

    #[tokio::test]
    async fn watch_is_not_restarted_by_repeated_disconnects_or_refused_logins() {
        // A broker that accepts and never answers: keep-alive disconnects keep coming.
        // A broker that keeps refusing the login: refused Connected events keep coming.
        let (tx, rx) = async_channel::unbounded();
        let feeder = tokio::spawn(async move {
            loop {
                if tx.send(disconnected()).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
                if tx.send(connected(5)).await.is_err() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        });
        let mut watch = LinkWatch::new(Duration::from_millis(400));
        let started = Instant::now();
        let result = within(5, "the watch", async {
            loop {
                if let Err(err) = watch.next_event(&rx).await {
                    break err;
                }
            }
        })
        .await;
        assert!(
            format!("{result:#}").contains("has been down"),
            "{result:#}"
        );
        assert!(
            started.elapsed() < Duration::from_millis(1500),
            "{:?}",
            started.elapsed()
        );
        drop(rx);
        let _ = feeder.await;
    }

    #[tokio::test]
    async fn watch_reports_a_closed_channel() {
        let (tx, rx) = async_channel::unbounded();
        let mut watch = LinkWatch::new(Duration::from_secs(1));
        drop(tx);
        assert!(watch.next_event(&rx).await.unwrap().is_none());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn watch_fires_when_the_library_ends_its_loop_after_a_protocol_error() {
        // After a session is lost, something that does not speak MQTT answers the
        // reconnect. libmosquitto treats that as a fatal protocol error and its loop
        // thread ends: no further reconnect and no Connected event, although a healthy
        // broker is listening again.
        let broker = FakeBroker::start(Reply::Connack(0));
        let cfg = config(broker.port(), fast_timing(3));
        let client = within(10, "connect_to_broker", connect_to_broker(&cfg))
            .await
            .unwrap();
        let rx = client.subscriber().unwrap();
        let mut watch = LinkWatch::new(Duration::from_secs(4));
        broker.script([Reply::Raw(vec![0x00, 0x00])]);
        broker.drop_connections();
        let mut lost = false;
        let err = within(15, "the watch", async {
            loop {
                match watch.next_event(&rx).await {
                    Ok(Some(Event::Connected(status))) => {
                        assert!(!lost, "no Connected event after the loss: {status}")
                    }
                    Ok(Some(Event::Disconnected(_))) => lost = true,
                    Ok(_) => {}
                    Err(err) => break err,
                }
            }
        })
        .await;
        assert!(format!("{err:#}").contains("has been down"), "{err:#}");
        assert_eq!(
            broker.accepted(),
            2,
            "the library made no third connection although the broker is healthy"
        );
    }
}
