use crate::ble::{Base64HexBytes, GoveeBlePacket, HumidifierAutoMode, NotifyHumidifierMode};
use crate::lan_api::{DeviceColor, DeviceStatus};
use crate::platform_api::from_json;
use crate::service::device::Device;
use crate::service::state::{Control, Dispatch, StateHandle};
use crate::undoc_api::{ms_timestamp, DeviceEntry, LoginAccountResponse, ParsedOneClick};
use crate::UndocApiArguments;
use anyhow::Context;
use async_channel::Receiver;
use chrono::Utc;
use mosquitto_rs::{Event, QoS};
use serde::Deserialize;
use std::time::Duration;
use tokio::time::timeout;

#[derive(Clone)]
pub struct IotClient {
    client: mosquitto_rs::Client,
    /// Tells this connection from a later one, so that ending it cannot
    /// retire its successor.
    session: u64,
}

static NEXT_IOT_SESSION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

#[cfg(test)]
impl IotClient {
    /// An IoT client over a broker the test controls.
    pub(crate) fn from_client(client: mosquitto_rs::Client) -> Self {
        Self {
            client,
            session: NEXT_IOT_SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        }
    }
}

impl IotClient {
    pub fn session(&self) -> u64 {
        self.session
    }

    pub fn is_device_compatible(&self, device: &DeviceEntry) -> bool {
        device.device_ext.device_settings.topic.is_some()
    }

    pub async fn request_status_update(&self, device: &DeviceEntry) -> anyhow::Result<()> {
        let device_topic = device.device_topic()?;

        self.client
            .publish(
                device_topic,
                serde_json::to_string(&serde_json::json!({
                    "msg": {
                        "cmd": "status",
                        "cmdVersion": 2,
                        "transaction": format!("v_{}000", ms_timestamp()),
                        "type": 0,
                    }
                }))?,
                QoS::AtMostOnce,
                false,
            )
            .await?;

        Ok(())
    }

    pub async fn activate_one_click(&self, item: &ParsedOneClick) -> anyhow::Result<()> {
        Dispatch::Untracked
            .bind(self)
            .activate_one_click(item)
            .await
    }
}

fn eligible_publication(topic: &str, payload_len: usize) -> bool {
    !topic.is_empty()
        && topic.len() <= u16::MAX as usize
        && payload_len <= 268_435_455
        && !topic.chars().any(|c| {
            c.is_control()
                || matches!(c, '+' | '#' | '\u{fdd0}'..='\u{fdef}')
                || c as u32 & 0xffff >= 0xfffe
        })
}

impl Control<'_, IotClient> {
    async fn publish_control(&self, topic: &str, payload: String) -> anyhow::Result<()> {
        if eligible_publication(topic, payload.len()) {
            self.dispatch.handoff(Some(topic)).await;
        }
        self.sender
            .client
            .publish(topic, payload, QoS::AtMostOnce, false)
            .await?;
        Ok(())
    }

    pub async fn set_power_state(&self, device: &DeviceEntry, on: bool) -> anyhow::Result<()> {
        log::trace!("set_power_state for {} to {on}", device.device);
        let device_topic = device.device_topic()?;

        fn pwr(is_on: bool, on: u8, off: u8) -> u8 {
            if is_on {
                on
            } else {
                off
            }
        }

        let power_state = match device.sku.as_str() {
            "H5080" | "H5083" => pwr(on, 17, 16),
            _ => pwr(on, 1, 0),
        };

        self.publish_control(
            device_topic,
            serde_json::to_string(&serde_json::json!({
                "msg": {
                    "cmd": "turn",
                    "data": {
                        "val": power_state,
                    },
                    "cmdVersion": 0,
                    "transaction": format!("v_{}000", ms_timestamp()),
                    "type": 1,
                }
            }))?,
        )
        .await
        .context("IotClient::set_power_state")?;
        Ok(())
    }

    pub async fn set_brightness(&self, device: &DeviceEntry, percent: u8) -> anyhow::Result<()> {
        log::trace!("set_brightness for {} to {percent}", device.device);
        let device_topic = device.device_topic()?;
        self.publish_control(
            device_topic,
            serde_json::to_string(&serde_json::json!({
                "msg": {
                    "cmd": "brightness",
                    "data": {
                        "val": percent,
                    },
                    "cmdVersion": 0,
                    "transaction": format!("v_{}000", ms_timestamp()),
                    "type": 1,
                }
            }))?,
        )
        .await
        .context("IotClient::set_brightness")?;
        Ok(())
    }

    pub async fn set_color_temperature(
        &self,
        device: &DeviceEntry,
        kelvin: u32,
    ) -> anyhow::Result<()> {
        log::trace!("set_color_temperature for {} to {kelvin}", device.device);
        let device_topic = device.device_topic()?;

        self.publish_control(
            device_topic,
            serde_json::to_string(&serde_json::json!({
                "msg": {
                    "cmd": "colorwc",
                    "data": {
                        "color": {
                            "r": 0,
                            "g": 0,
                            "b": 0,
                        },
                        "colorTemInKelvin": kelvin,
                    },
                    "cmdVersion": 0,
                    "transaction": format!("v_{}000", ms_timestamp()),
                    "type": 1,
                }
            }))?,
        )
        .await
        .context("IotClient::set_color_temperature")?;
        Ok(())
    }

    pub async fn set_color_rgb(
        &self,
        device: &DeviceEntry,
        r: u8,
        g: u8,
        b: u8,
    ) -> anyhow::Result<()> {
        log::trace!("set_color_rgb for {} to {r},{g},{b}", device.device);
        let device_topic = device.device_topic()?;

        self.publish_control(
            device_topic,
            serde_json::to_string(&serde_json::json!({
                "msg": {
                    "cmd": "colorwc",
                    "data": {
                        "color":{
                            "r": r,
                            "g": g,
                            "b": b,
                        },
                        "colorTemInKelvin": 0,
                    },
                    "cmdVersion": 0,
                    "transaction": format!("v_{}000", ms_timestamp()),
                    "type": 1,
                }
            }))?,
        )
        .await
        .context("IotClient::set_color_rgb")?;
        Ok(())
    }

    pub async fn send_real(
        &self,
        device: &DeviceEntry,
        commands: Vec<String>,
    ) -> anyhow::Result<()> {
        log::trace!("send_real for {} to {commands:?}", device.device);
        let device_topic = device.device_topic()?;

        self.publish_control(
            device_topic,
            serde_json::to_string(&serde_json::json!({
                "msg": {
                    "cmd": "ptReal",
                    "data": {
                        "command": commands,
                    },
                    "cmdVersion": 0,
                    "transaction": format!("v_{}000", ms_timestamp()),
                    "type": 1,
                }
            }))?,
        )
        .await
        .context("IotClient::send_real")?;
        Ok(())
    }

    pub async fn activate_one_click(&self, item: &ParsedOneClick) -> anyhow::Result<()> {
        for entry in &item.entries {
            for command in &entry.msgs {
                self.publish_control(entry.topic.as_str(), serde_json::to_string(command)?)
                    .await
                    .context("sending OneClick")?;
            }
        }
        Ok(())
    }
}

pub async fn start_iot_client(
    args: &UndocApiArguments,
    state: StateHandle,
    acct: Option<LoginAccountResponse>,
) -> anyhow::Result<()> {
    // One connection at a time: a second one would receive every update
    // twice and send every command alongside the first.
    anyhow::ensure!(
        state.get_iot_client().await.is_none(),
        "the IoT connection is already running"
    );
    let client = args.api_client()?;
    let acct = match acct {
        Some(a) => a,
        None => client.login_account_cached().await?,
    };
    let res = client.get_iot_key(&acct.token).await?;

    let key_bytes = data_encoding::BASE64.decode(res.p12.as_bytes())?;

    log::trace!("parsing IoT PFX key");
    let container = p12::PFX::parse(&key_bytes).context("PFX::parse")?;
    for key in container.key_bags(&res.p12_pass).context("key_bags")? {
        let priv_key = openssl::pkey::PKey::private_key_from_der(&key).context("from_der")?;
        let pem = priv_key
            .private_key_to_pem_pkcs8()
            .context("to_pem_pkcs8")?;
        std::fs::write(&args.govee_iot_key, &pem)?;
    }
    for cert in container.cert_bags(&res.p12_pass).context("cert_bags")? {
        let cert = openssl::x509::X509::from_der(&cert).context("x509 from der")?;
        let pem = cert.to_pem().context("cert.to_pem")?;
        std::fs::write(&args.govee_iot_cert, &pem)?;
    }

    let client = mosquitto_rs::Client::with_id(
        &format!(
            "AP/{account_id}/{id}",
            account_id = *acct.account_id,
            id = uuid::Uuid::new_v4().simple()
        ),
        true,
    )
    .context("new client")?;
    client
        .configure_tls(
            Some(&args.amazon_root_ca),
            None::<&std::path::Path>,
            Some(&args.govee_iot_cert),
            Some(&args.govee_iot_key),
            None,
        )
        .context("configure_tls")?;
    log::trace!("Connecting to IoT {} port 8883", res.endpoint);
    let status = connect_within(Duration::from_secs(60), &client, &res.endpoint, 8883)
        .await
        .with_context(|| format!("connecting to IoT {}:8883 in AWS", res.endpoint))?;
    log::info!("Connected to IoT: {}:8883 {status}", res.endpoint);

    install_iot_session(state, client, acct).await
}

/// Connect, or give up after `limit`.
///
/// The library opens the TCP connection with a blocking call, which no
/// timeout can interrupt: behind a firewall that drops packets it takes
/// minutes. It therefore runs on a thread of its own: the start waits for no
/// longer than `limit`, and the rest of a running bridge does not wait at
/// all. The same limit applies on that thread, so an attempt given up here
/// cannot connect unnoticed later.
async fn connect_within(
    limit: Duration,
    client: &mosquitto_rs::Client,
    host: &str,
    port: i32,
) -> anyhow::Result<mosquitto_rs::ConnectionStatus> {
    let (client, host) = (client.clone(), host.to_string());
    let runtime = tokio::runtime::Handle::current();
    let (done, connected) = tokio::sync::oneshot::channel();
    std::thread::Builder::new()
        .name("iot-connect".to_string())
        .spawn(move || {
            let connect = client.connect(&host, port, Duration::from_secs(120), None);
            let _ = done.send(runtime.block_on(async { timeout(limit, connect).await }));
        })?;
    Ok(timeout(limit, connected).await.context("timeout")????)
}

/// Make a connected client the bridge's IoT connection and run its
/// subscriber. The same step for a start at startup and a later one.
///
/// A connection says nothing about whether Govee granted the subscription
/// or a device acted: the library does not report the grant.
pub(crate) async fn install_iot_session(
    state: StateHandle,
    client: mosquitto_rs::Client,
    acct: LoginAccountResponse,
) -> anyhow::Result<()> {
    let subscriptions = client
        .subscriber()
        .context("the IoT client's subscriber is already taken")?;
    let session = NEXT_IOT_SESSION.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let installed = state
        .install_iot_client(IotClient {
            client: client.clone(),
            session,
        })
        .await;
    anyhow::ensure!(installed, "the IoT connection is already running");

    tokio::spawn(async move {
        if let Err(err) = run_iot_subscriber(subscriptions, state.clone(), client, acct).await {
            log::error!("IoT loop failed: {err:#}");
        }
        // The connection is finished. Retire this one only, so the next
        // account pass starts a new one instead of running beside it.
        state.retire_iot_client(session).await;
        log::info!("IoT loop terminated");
    });

    Ok(())
}

#[derive(Deserialize, Debug)]
#[allow(dead_code)]
struct Packet {
    sku: Option<String>,
    device: Option<String>,
    /// may actually be found in msg.cmd
    cmd: Option<String>,
    /// This is an embedded json string
    msg: Option<String>,
    state: StateUpdate,
    op: Option<OpData>,
}

#[derive(Deserialize, Debug)]
struct StateUpdate {
    #[serde(rename = "onOff")]
    pub on_off: Option<u8>,
    pub brightness: Option<u8>,
    pub color: Option<DeviceColor>,
    #[serde(rename = "colorTemInKelvin")]
    pub color_temperature_kelvin: Option<u32>,
    /// Active work mode number, present in `cmd:"status"` messages
    /// from (at least) light devices. SKU-specific meaning.
    #[serde(default)]
    pub mode: Option<i64>,
    pub sku: Option<String>,
    pub device: Option<String>,
}

#[derive(Deserialize, Debug)]
#[allow(unused)]
struct OpData {
    #[serde(default)]
    command: Vec<Base64HexBytes>,

    // The next 4 fields are sourced from H6199
    // <https://github.com/wez/govee2mqtt/issues/36>
    #[serde(rename = "modeValue", default)]
    mode_value: Vec<Base64HexBytes>,
    #[serde(rename = "sleepValue", default)]
    sleep_value: Vec<Base64HexBytes>,
    #[serde(rename = "wakeupValue", default)]
    wakeup_value: Vec<Base64HexBytes>,
    #[serde(rename = "timerValue", default)]
    timer_value: Vec<Base64HexBytes>,
}

impl Packet {
    /// The sku can be in a couple of different places(!)
    fn sku(&self) -> Option<&str> {
        if let Some(sku) = self.sku.as_deref() {
            return Some(sku);
        }
        self.state.sku.as_deref()
    }
    fn device(&self) -> Option<&str> {
        if let Some(device) = self.device.as_deref() {
            return Some(device);
        }
        self.state.device.as_deref()
    }

    fn sku_and_device(&self) -> Option<(&str, &str)> {
        let sku = self.sku()?;
        let device = self.device()?;
        Some((sku, device))
    }
}

/// Merge one IoT packet into the device's cached IoT status.
///
/// Extracted from the subscriber loop so tests can drive it with real
/// payloads. One subtlety lives here rather than in `set_iot_device_status`:
/// that setter re-stamps `last_iot_device_status_update` for every packet,
/// including mode-less ones whose merge merely carries the cached `mode`
/// forward. The mode observation time is therefore stamped at this merge,
/// and only when the packet explicitly carries `state.mode`.
fn merge_iot_packet(device: &mut Device, sku: &str, packet: &Packet) {
    let mut state = match device.iot_device_status.clone() {
        Some(state) => state,
        None => match device.device_state() {
            Some(state) => DeviceStatus {
                on: state.on,
                brightness: state.brightness,
                color: state.color,
                color_temperature_kelvin: state.kelvin,
                mode: state.mode,
            },
            None => DeviceStatus::default(),
        },
    };

    if let Some(v) = packet.state.brightness {
        state.brightness = v;
        state.on = v != 0;
    }
    if let Some(v) = packet.state.color {
        state.color = v;
        state.on = true;
    }
    if let Some(v) = packet.state.color_temperature_kelvin {
        state.color_temperature_kelvin = v;
        state.on = true;
    }
    if let Some(v) = packet.state.mode {
        state.mode = Some(v);
        device.last_iot_mode_update = Some(Utc::now());
    }

    if let Some(op) = &packet.op {
        for cmd in &op.command {
            let decoded = cmd.decode_for_sku(sku);
            log::debug!("Decoded: {decoded:?} for {sku}");
            match decoded {
                GoveeBlePacket::NotifyHumidifierNightlight(nl) => {
                    state.brightness = nl.brightness;
                    state.color = DeviceColor {
                        r: nl.r,
                        g: nl.g,
                        b: nl.b,
                    };
                    device.set_nightlight_state(nl);
                }
                GoveeBlePacket::NotifyHumidifierAutoMode(HumidifierAutoMode {
                    target_humidity,
                }) => {
                    device.set_target_humidity(target_humidity.as_percent());
                }
                GoveeBlePacket::NotifyHumidifierMode(NotifyHumidifierMode { mode, param }) => {
                    device.set_humidifier_work_mode_and_param(mode, param);
                }
                GoveeBlePacket::NotifyRiceCookerActiveProgram(rc) => {
                    device.set_rice_cooker_program(rc.program);
                }
                GoveeBlePacket::NotifyRiceCookerProgramPhase(rc) => {
                    device.set_rice_cooker_program_phase(rc.program, rc.phase);
                }
                GoveeBlePacket::NotifyRiceCookerProgramParams(rc) => {
                    device.set_rice_cooker_params(rc);
                }
                GoveeBlePacket::Generic(_) => {
                    // Ignore packets that we can't decode
                }
                GoveeBlePacket::SetHumidifierMode(_)
                | GoveeBlePacket::SetHumidifierNightlight(_) => {
                    // Ignore packets that are essentially echoing
                    // commands sent to the device
                }
                _ => {
                    // But warn about the ones we could decode and
                    // aren't handling here
                    log::warn!("Taking no action for {decoded:?} for {sku}");
                }
            }
        }
    }

    // Check on/off last, as we can synthesize "on"
    // if the other fields are present
    if let Some(on_off) = packet.state.on_off {
        state.on = on_off != 0;
    }

    // `set_iot_device_status` re-stamps every packet, including ones whose
    // merge only carries the cached power or colour forward. Note when the
    // packet itself observed them.
    let carries_color =
        packet.state.color.is_some() || packet.state.color_temperature_kelvin.is_some();
    if carries_color || packet.state.on_off.is_some() || packet.state.brightness.is_some() {
        device.last_iot_power_update = Some(Utc::now());
    }
    if carries_color {
        device.last_iot_color_update = Some(Utc::now());
    }
    device.set_iot_device_status(state);
}

async fn run_iot_subscriber(
    subscriptions: Receiver<Event>,
    state: StateHandle,
    client: mosquitto_rs::Client,
    acct: LoginAccountResponse,
) -> anyhow::Result<()> {
    while let Ok(event) = subscriptions.recv().await {
        match event {
            Event::Message(msg) => {
                let payload = String::from_utf8_lossy(&msg.payload);
                log::trace!("{} -> {payload}", msg.topic);

                match from_json::<Packet, _>(&msg.payload) {
                    Ok(packet) => {
                        log::debug!("{packet:?}");
                        if let Some((sku, device_id)) = packet.sku_and_device() {
                            {
                                let mut device = state.device_mut(sku, device_id).await;
                                merge_iot_packet(&mut device, sku, &packet);
                            }
                            // One device's discovery or state publish failing
                            // must not end IoT updates for every other device.
                            if let Err(err) = state.notify_of_state_change(device_id).await {
                                log::error!("Updating {device_id} after IoT packet: {err:#}");
                            }
                        }
                    }
                    Err(err) => {
                        log::error!("Decoding IoT Packet: {err:#} {payload}");
                    }
                }
            }
            Event::Disconnected(reason) => {
                log::warn!("IoT disconnected with reason {reason}");
            }
            Event::Connected(status) => {
                log::info!("IoT (re)connected with status {status}");

                client
                    .subscribe(&acct.topic, mosquitto_rs::QoS::AtMostOnce)
                    .await
                    .context("subscribe to account topic")?;
                // This logic tries to subscribe to the same data that is
                // being sent to the individual devices, but the server
                // will close the connection on us when we try this.
                if false {
                    let devices = state.devices().await;
                    for d in devices {
                        if let Some(undoc) = &d.undoc_device_info {
                            if let Ok(topic) = undoc.entry.device_topic() {
                                client
                                    .subscribe(topic, mosquitto_rs::QoS::AtMostOnce)
                                    .await
                                    .with_context(|| {
                                        format!("subscribe to device topic {topic}")
                                    })?;
                            }
                        }
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod test {
    use super::*;

    /// A message as the loopback broker saw it published.
    #[derive(Clone, Debug, PartialEq)]
    pub(crate) struct Published {
        pub topic: String,
        pub payload: Vec<u8>,
        pub retained: bool,
    }

    type Subscribers = std::sync::Arc<std::sync::Mutex<Vec<(Vec<String>, std::net::TcpStream)>>>;

    /// A loopback MQTT 3.1.1 broker, just enough for the bridge's clients:
    /// CONNECT, SUBSCRIBE, PUBLISH at QoS 0 and PING. It delivers a message
    /// to the connections whose filter matches (exact, or a trailing `#`)
    /// and keeps a log of everything published. Nothing leaves the host.
    pub(crate) struct LoopbackBroker {
        pub port: u16,
        log: std::sync::Arc<std::sync::Mutex<Vec<Published>>>,
    }

    fn filter_matches(filter: &str, topic: &str) -> bool {
        match filter.strip_suffix('#') {
            Some(prefix) => topic.starts_with(prefix),
            None => filter == topic,
        }
    }

    fn read_packet(stream: &mut std::net::TcpStream) -> std::io::Result<(u8, Vec<u8>)> {
        use std::io::Read;
        let mut byte = [0u8; 1];
        stream.read_exact(&mut byte)?;
        let header = byte[0];
        let (mut length, mut shift) = (0usize, 0);
        loop {
            stream.read_exact(&mut byte)?;
            length |= ((byte[0] & 0x7f) as usize) << shift;
            if byte[0] & 0x80 == 0 {
                break;
            }
            shift += 7;
        }
        let mut body = vec![0u8; length];
        stream.read_exact(&mut body)?;
        Ok((header, body))
    }

    fn publish_packet(topic: &str, payload: &[u8]) -> Vec<u8> {
        let mut body = (topic.len() as u16).to_be_bytes().to_vec();
        body.extend_from_slice(topic.as_bytes());
        body.extend_from_slice(payload);
        let mut packet = vec![0x30];
        let mut length = body.len();
        loop {
            let digit = (length % 128) as u8;
            length /= 128;
            packet.push(if length > 0 { digit | 0x80 } else { digit });
            if length == 0 {
                break;
            }
        }
        packet.extend(body);
        packet
    }

    fn serve_connection(
        mut stream: std::net::TcpStream,
        subscribers: Subscribers,
        log: std::sync::Arc<std::sync::Mutex<Vec<Published>>>,
    ) -> std::io::Result<()> {
        use std::io::Write;
        let slot = {
            let mut subscribers = subscribers.lock().unwrap();
            subscribers.push((vec![], stream.try_clone()?));
            subscribers.len() - 1
        };
        loop {
            let (header, body) = read_packet(&mut stream)?;
            match header >> 4 {
                1 => stream.write_all(&[0x20, 0x02, 0x00, 0x00])?,
                3 => {
                    let topic_len = u16::from_be_bytes([body[0], body[1]]) as usize;
                    let topic = String::from_utf8_lossy(&body[2..2 + topic_len]).to_string();
                    let qos = (header >> 1) & 0x03;
                    let payload_at = 2 + topic_len + if qos > 0 { 2 } else { 0 };
                    let payload = body[payload_at..].to_vec();
                    if qos > 0 {
                        stream.write_all(&[
                            0x40,
                            0x02,
                            body[2 + topic_len],
                            body[3 + topic_len],
                        ])?;
                    }
                    log.lock().unwrap().push(Published {
                        topic: topic.clone(),
                        payload: payload.clone(),
                        retained: header & 0x01 == 1,
                    });
                    let packet = publish_packet(&topic, &payload);
                    for (filters, peer) in subscribers.lock().unwrap().iter_mut() {
                        if filters.iter().any(|filter| filter_matches(filter, &topic)) {
                            let _ = peer.write_all(&packet);
                        }
                    }
                }
                8 => {
                    let mut filters = vec![];
                    let mut at = 2;
                    while at < body.len() {
                        let len = u16::from_be_bytes([body[at], body[at + 1]]) as usize;
                        filters
                            .push(String::from_utf8_lossy(&body[at + 2..at + 2 + len]).to_string());
                        at += 2 + len + 1;
                    }
                    let mut ack = vec![0x90, 2 + filters.len() as u8, body[0], body[1]];
                    ack.extend(std::iter::repeat_n(0u8, filters.len()));
                    subscribers.lock().unwrap()[slot].0.extend(filters);
                    stream.write_all(&ack)?;
                }
                10 => stream.write_all(&[0xb0, 0x02, body[0], body[1]])?,
                12 => stream.write_all(&[0xd0, 0x00])?,
                _ => return Ok(()),
            }
        }
    }

    impl LoopbackBroker {
        pub(crate) fn start() -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind broker");
            let port = listener.local_addr().unwrap().port();
            let log = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
            let subscribers: Subscribers = Default::default();
            let served = log.clone();
            std::thread::spawn(move || {
                for stream in listener.incoming().flatten() {
                    let (subscribers, log) = (subscribers.clone(), served.clone());
                    std::thread::spawn(move || {
                        let _ = serve_connection(stream, subscribers, log);
                    });
                }
            });
            Self { port, log }
        }

        pub(crate) fn published(&self) -> Vec<Published> {
            self.log.lock().unwrap().clone()
        }

        /// A client connected to this broker and subscribed to `filters`.
        pub(crate) async fn client(
            &self,
            filters: &[&str],
        ) -> (mosquitto_rs::Client, Receiver<Event>) {
            let client = mosquitto_rs::Client::with_auto_id().unwrap();
            client
                .connect("127.0.0.1", self.port.into(), Duration::from_secs(60), None)
                .await
                .expect("connect to the loopback broker");
            let events = client.subscriber().unwrap();
            for filter in filters {
                client.subscribe(filter, QoS::AtMostOnce).await.unwrap();
            }
            (client, events)
        }
    }

    /// A server that never completes the connection, like a firewall that drops
    /// packets: the attempt ends at its limit, and the bridge goes on
    /// meanwhile.
    #[tokio::test]
    async fn an_iot_server_that_never_answers_does_not_hold_up_the_bridge() {
        // The queue of this listener is full, so Linux drops further
        // connection requests.
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
        let listener = socket.listen(1).unwrap();
        let addr = listener.local_addr().unwrap();
        let queued: Vec<_> = (0..4)
            .map(|_| {
                let socket = tokio::net::TcpSocket::new_v4().unwrap();
                tokio::spawn(socket.connect(addr))
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(100)).await;

        let client = mosquitto_rs::Client::with_auto_id().unwrap();
        let started = std::time::Instant::now();
        let mut ticks = 0;
        let connect = connect_within(
            Duration::from_millis(600),
            &client,
            "127.0.0.1",
            addr.port().into(),
        );
        tokio::pin!(connect);
        let result = loop {
            tokio::select! {
                result = &mut connect => break result,
                _ = tokio::time::sleep(Duration::from_millis(50)) => ticks += 1,
            }
        };
        assert!(result.is_err());
        assert!(ticks > 3, "other work went on: {ticks}");
        assert!(started.elapsed() < Duration::from_secs(5));
        queued.iter().for_each(|task| task.abort());
    }

    /// Wait until `check` holds, for at most five seconds.
    pub(crate) async fn eventually<F: FnMut() -> bool>(what: &str, mut check: F) {
        for _ in 0..250 {
            if check() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting until {what}");
    }

    fn account(topic: &str) -> LoginAccountResponse {
        serde_json::from_value(serde_json::json!({
            "A": "fixture", "B": "fixture", "accountId": 1, "client": "fixture",
            "isSavvyUser": false, "token": "fixture-token", "tokenExpireCycle": 3600,
            "topic": topic,
        }))
        .unwrap()
    }

    /// An account-only device as the account list gives it: no LAN route,
    /// no Platform entry, and an IoT topic of its own.
    async fn account_only_device(state: &StateHandle, id: &str, device_topic: &str) -> Device {
        let list: crate::undoc_api::DevicesResponse =
            from_json(include_str!("../../test-data/undoc-device-list.json")).unwrap();
        let mut entry = list
            .devices
            .into_iter()
            .find(|entry| entry.sku == "H6072")
            .unwrap();
        entry.device = id.to_string();
        let mut settings = serde_json::Map::new();
        settings.insert("wifiName".into(), "fixture".into());
        settings.insert("topic".into(), device_topic.into());
        entry.device_ext.device_settings =
            serde_json::from_value(serde_json::Value::Object(settings)).unwrap();
        let mut device = state.device_mut("H6072", id).await;
        device.set_undoc_device_info(entry, Some("Fixture room"));
        device.clone()
    }

    /// The IoT connection started late, the way the account retry starts
    /// it: a command for a device known only from the account reaches that
    /// device's topic and no other, and what the device then reports is
    /// taken as its state. The broker is a loopback stand-in; this shows
    /// the bridge's routing, not that Govee grants a subscription or that
    /// a real device acts.
    #[tokio::test]
    async fn a_late_iot_session_carries_a_command_to_one_device_and_its_report_back() {
        const ID: &str = "AA:BB:CC:DD:EE:FF:22:33";
        const DEVICE_TOPIC: &str = "GD/fixture-device";
        const ACCOUNT_TOPIC: &str = "GA/fixture-account";
        let broker = LoopbackBroker::start();
        let state: StateHandle = std::sync::Arc::new(crate::service::state::State::new());
        let device = account_only_device(&state, ID, DEVICE_TOPIC).await;
        assert!(device.iot_api_supported());
        assert!(device.lan_device.is_none() && device.http_device_info.is_none());

        // Before the connection exists, the command has no route.
        assert!(state.device_power_on(&device, true).await.is_err());
        assert!(broker.published().is_empty());

        let (fake_device, at_device) = broker.client(&[DEVICE_TOPIC]).await;
        let (_bystander, at_bystander) = broker.client(&["GD/another-device"]).await;
        let (bridge, _) = {
            let client = mosquitto_rs::Client::with_auto_id().unwrap();
            client
                .connect(
                    "127.0.0.1",
                    broker.port.into(),
                    Duration::from_secs(60),
                    None,
                )
                .await
                .unwrap();
            (client, ())
        };
        install_iot_session(state.clone(), bridge, account(ACCOUNT_TOPIC))
            .await
            .unwrap();
        assert!(state.get_iot_client().await.is_some());

        let started = Utc::now();
        state.device_power_on(&device, true).await.unwrap();
        let command = loop {
            match timeout(Duration::from_secs(5), at_device.recv()).await {
                Ok(Ok(Event::Message(message))) => break message,
                Ok(Ok(_)) => continue,
                other => panic!("the device received no command: {other:?}"),
            }
        };
        assert_eq!(command.topic, DEVICE_TOPIC);
        let sent: serde_json::Value = serde_json::from_slice(&command.payload).unwrap();
        assert_eq!(sent["msg"]["cmd"], "turn");
        assert_eq!(sent["msg"]["data"]["val"], 1);
        let commands: Vec<_> = broker
            .published()
            .into_iter()
            .filter(|message| message.topic.starts_with("GD/"))
            .collect();
        assert_eq!(commands.len(), 1, "one command, to one topic: {commands:?}");
        while let Ok(event) = at_bystander.try_recv() {
            assert!(
                !matches!(event, Event::Message(_)),
                "no other device hears the command"
            );
        }

        // The device answers on the account topic, as Govee's devices do.
        // The bridge subscribed to it when the connection came up.
        let report = serde_json::json!({
            "sku": "H6072", "device": ID, "cmd": "status",
            "state": {"onOff": 1, "brightness": 42},
        })
        .to_string();
        let mut observed = None;
        for _ in 0..250 {
            fake_device
                .publish(ACCOUNT_TOPIC, report.as_bytes(), QoS::AtMostOnce, false)
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            observed = state
                .device_by_id(ID)
                .await
                .unwrap()
                .device_state()
                .filter(|state| state.brightness == 42);
            if observed.is_some() {
                break;
            }
        }
        let observed = observed.expect("the device's report becomes its state");
        assert!(observed.on);
        assert_eq!(observed.source, "AWS IoT API");
        assert!(observed.updated >= started, "the observation is fresh");
    }

    #[tokio::test]
    async fn one_iot_session_at_a_time_and_a_finished_one_retires_only_itself() {
        let state: StateHandle = std::sync::Arc::new(crate::service::state::State::new());
        let first = mosquitto_rs::Client::with_auto_id().unwrap();
        install_iot_session(state.clone(), first, account("GA/fixture-account"))
            .await
            .unwrap();
        let session = state.get_iot_client().await.unwrap().session();

        let second = mosquitto_rs::Client::with_auto_id().unwrap();
        assert!(
            install_iot_session(state.clone(), second, account("GA/fixture-account"))
                .await
                .is_err(),
            "no second connection beside a running one"
        );
        assert_eq!(state.get_iot_client().await.unwrap().session(), session);

        // Another session ending does not retire this one.
        state.retire_iot_client(session + 1).await;
        assert!(state.get_iot_client().await.is_some());
        state.retire_iot_client(session).await;
        assert!(state.get_iot_client().await.is_none());

        // With the finished one retired, the next start is admitted.
        let third = mosquitto_rs::Client::with_auto_id().unwrap();
        install_iot_session(state.clone(), third, account("GA/fixture-account"))
            .await
            .unwrap();
        assert_ne!(state.get_iot_client().await.unwrap().session(), session);
    }

    /// A subscription the broker cannot be asked for ends the session, and
    /// the ended session leaves no connection behind for a retry to run
    /// beside.
    #[tokio::test]
    async fn a_session_whose_subscriber_ends_is_retired() {
        let broker = LoopbackBroker::start();
        let state: StateHandle = std::sync::Arc::new(crate::service::state::State::new());
        let client = mosquitto_rs::Client::with_auto_id().unwrap();
        client
            .connect(
                "127.0.0.1",
                broker.port.into(),
                Duration::from_secs(60),
                None,
            )
            .await
            .unwrap();
        // An account topic no broker accepts: a wildcard in the middle.
        install_iot_session(state.clone(), client, account("GA/#/invalid"))
            .await
            .unwrap();
        for _ in 0..250 {
            if state.get_iot_client().await.is_none() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the failed session was not retired");
    }

    #[tokio::test]
    async fn publication_eligibility_matches_local_topic_rejections() {
        let client = mosquitto_rs::Client::with_auto_id().unwrap();
        let limit = format!("{}x", "é".repeat(32_767));
        let too_long = "é".repeat(32_768);
        for topic in [
            "test/strip",
            &limit,
            "",
            "test/+",
            "#",
            "a\0b",
            "\u{1f}",
            "\u{7f}",
            "\u{9f}",
            "\u{fdd0}",
            "\u{fdef}",
            "\u{fffe}",
            "\u{10ffff}",
            &too_long,
        ] {
            let eligible = topic == "test/strip" || topic == limit;
            let error = client
                .publish(topic, "{}", QoS::AtMostOnce, false)
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string().contains("MOSQ_ERR_NO_CONN"),
                eligible,
                "{error}"
            );
            assert_eq!(eligible_publication(topic, 2), eligible);
        }
        assert!(eligible_publication("test", 268_435_455));
        assert!(!eligible_publication("test", 268_435_456));
    }

    #[test]
    fn purifier_mode_packet_does_not_turn_its_nightlight_off() {
        for nightlight_on in [false, true] {
            let fixture: serde_json::Value =
                serde_json::from_str(include_str!("../../test-data/purifier-h7124.json")).unwrap();
            let info: crate::platform_api::HttpDeviceInfo =
                serde_json::from_value(fixture["data"][0].clone()).unwrap();
            let mut device = Device::new(&info.sku, &info.device);
            device.set_http_device_info(info);
            device.set_http_device_state(crate::platform_api::HttpDeviceState {
                sku: device.sku.clone(),
                device: device.id.clone(),
                capabilities: vec![crate::platform_api::DeviceCapabilityState {
                    kind: crate::platform_api::DeviceCapabilityKind::OnOff,
                    instance: "nightlightToggle".to_string(),
                    state: serde_json::json!({"value": i32::from(nightlight_on)}),
                }],
            });
            let observed = device.last_http_device_state_update.unwrap();
            let packet: Packet = serde_json::from_value(serde_json::json!({
                "sku": "H7124", "device": device.id, "cmd": "status",
                "state": {"onOff": 1, "mode": 5}
            }))
            .unwrap();

            merge_iot_packet(&mut device, "H7124", &packet);
            device.last_iot_device_status_update = Some(observed + chrono::Duration::seconds(1));
            let state = device.device_state().unwrap();
            assert_eq!(state.source, "AWS IoT API");
            assert!(state.on);
            assert_eq!(state.light_on, Some(nightlight_on));
            assert_eq!(state.mode, Some(5));
            assert_eq!(device.last_http_device_state_update, Some(observed));
        }
    }

    /// Trimmed from a live H607C `cmd:"status"` push (2026-08-04 capture,
    /// proof/pr38-runtime-iot-trace.log): `mode` rides at the top level of
    /// `state`, next to onOff/brightness/color. 5 = manual colour on this SKU.
    const STATUS_WITH_MODE: &str = r#"{
        "proType": 2,
        "sku": "H607C",
        "device": "30:F2:AA:BB:CC:DD:EE:FF",
        "cmd": "status",
        "type": 0,
        "transaction": "o_1785886845822",
        "pactType": 2,
        "pactCode": 1,
        "state": {
            "onOff": 0,
            "brightness": 100,
            "color": {"r": 255, "g": 0, "b": 0},
            "colorTemInKelvin": 0,
            "mode": 5,
            "sta": {"stc": "0_0_49_703425_-703_0_0_400004_38"},
            "result": 1
        },
        "op": {"command": ["qgUVAAAAAAAAAAAAAAAAAAAAALo="]}
    }"#;

    #[test]
    fn parses_top_level_mode_from_status_push() {
        let packet: Packet = serde_json::from_str(STATUS_WITH_MODE).unwrap();
        assert_eq!(packet.state.mode, Some(5));
        assert_eq!(packet.state.on_off, Some(0));
        assert_eq!(packet.state.brightness, Some(100));
    }

    /// Payloads without the field (e.g. relayed devStatus shapes) must not
    /// invent one: `mode` stays `None` rather than defaulting to a number.
    #[test]
    fn missing_mode_parses_as_none() {
        let packet: Packet = serde_json::from_str(
            r#"{"sku":"H6000","device":"AA","cmd":"status",
                "state":{"onOff":1,"brightness":50}}"#,
        )
        .unwrap();
        assert_eq!(packet.state.mode, None);
    }

    /// A mode-bearing packet followed by a mode-less one: the merge carries
    /// the cached mode forward and re-stamps the status time, but the mode
    /// observation time must stay pinned to the packet that actually
    /// carried `state.mode` — otherwise every projection would present an
    /// hours-old mode as freshly observed.
    #[test]
    fn mode_less_packet_keeps_mode_observation_time_pinned() {
        let mut device = Device::new("H607C", "30:F2:AA:BB:CC:DD:EE:FF");

        let with_mode: Packet = serde_json::from_str(STATUS_WITH_MODE).unwrap();
        merge_iot_packet(&mut device, "H607C", &with_mode);
        let observed = device
            .last_iot_mode_update
            .expect("mode observation stamped");

        let mode_less: Packet = serde_json::from_str(
            r#"{"sku":"H607C","device":"30:F2:AA:BB:CC:DD:EE:FF","cmd":"status",
                "state":{"onOff":1,"brightness":42}}"#,
        )
        .unwrap();
        merge_iot_packet(&mut device, "H607C", &mode_less);

        let status = device.iot_device_status.as_ref().expect("cached status");
        assert_eq!(status.mode, Some(5), "cached mode carries forward");
        assert_eq!(device.last_iot_mode_update, Some(observed), "stamp pinned");
        assert!(
            device
                .last_iot_device_status_update
                .expect("status stamped")
                >= observed,
            "the mode-less packet still refreshes the status time"
        );

        let state = device.device_state().expect("device state");
        assert_eq!(state.mode, Some(5));
        assert_eq!(state.mode_updated, Some(observed));
    }

    /// Verbatim H7180 `multiSync` push from the 2026-09-01 capture,
    /// 07:10:32: program 3 was started from the
    /// Govee app with a 113.00°F (45°C) set temperature. Only the
    /// device id and transaction are anonymized; the frames are real.
    const H7180_PROGRAM_3_MULTISYNC: &str = r#"{
        "proType": 2,
        "sku": "H7180",
        "device": "16:03:AA:BB:CC:DD:EE:FF",
        "softVersion": "1.00.23",
        "wifiSoftVersion": "1.00.23",
        "cmd": "multiSync",
        "type": 0,
        "transaction": "u_0",
        "pactType": 2,
        "pactCode": 1,
        "state": {"result": 1},
        "op": {"command": [
            "qgUAAwAAAAAAAAAAAAAAAAAAAKw=",
            "qgUDAEYAAAEsJALQAQAAAAABADE=",
            "qhkDAQAAAAAAAAAAAAAAAAAAALE="
        ]}
    }"#;

    #[test]
    fn rice_cooker_multisync_populates_program_state() {
        let mut device = Device::new("H7180", "16:03:AA:BB:CC:DD:EE:FF");

        let packet: Packet = serde_json::from_str(H7180_PROGRAM_3_MULTISYNC).unwrap();
        merge_iot_packet(&mut device, "H7180", &packet);

        assert_eq!(device.rice_cooker_program, Some(3));
        assert_eq!(device.rice_cooker_phase, Some(1));
        let params = device.rice_cooker_params.expect("program params decoded");
        assert_eq!(params.program, 3);
        assert_eq!(params.set_temperature_centi_fahrenheit(), Some(11300));
    }

    /// Verbatim idle `cmd:"status"` reply from the same capture
    /// (07:09:35): nine report frames, most of which are still
    /// undecoded families — they must merge without effect while the
    /// program/phase frames land, and `onOff:0` must flow through.
    #[test]
    fn rice_cooker_idle_status_reports_standby() {
        let payload = r#"{
            "proType": 2,
            "sku": "H7180",
            "device": "16:03:AA:BB:CC:DD:EE:FF",
            "softVersion": "1.00.23",
            "wifiSoftVersion": "1.00.23",
            "cmd": "status",
            "type": 0,
            "transaction": "x_0",
            "pactType": 2,
            "pactCode": 1,
            "state": {"onOff": 0, "sta": {"stc": "19_0_55_669620"}, "result": 1},
            "op": {"command": [
                "qhcAAAAAAAAAAAAAAAAAAAAAAL0=",
                "qgUAAAAAAAAAAAAAAAAAAAAAAK8=",
                "qgUAAAAAAAAAAAAAAAAAAAAAAK8=",
                "qhkAAAAAAAAAAAAAAAAAAAAAALM=",
                "qhYA/////wEAAAAAAAAAAAAAAL0=",
                "qiIAMywC0AAAAAAAAAAAAAAAAEU=",
                "qiMAAAABAAAAAAAAAAAAAAAAAIg=",
                "qiQAAAAAAAAAAAAAAAAAAAAAAI4=",
                "qiUAAAAAAAAAAAAAAAAAAAAAAI8="
            ]}
        }"#;
        let mut device = Device::new("H7180", "16:03:AA:BB:CC:DD:EE:FF");

        let packet: Packet = serde_json::from_str(payload).unwrap();
        merge_iot_packet(&mut device, "H7180", &packet);

        assert_eq!(device.rice_cooker_program, Some(0));
        assert_eq!(device.rice_cooker_phase, Some(0));
        assert!(device.rice_cooker_params.is_none());
        let status = device.iot_device_status.as_ref().expect("status cached");
        assert!(!status.on);
    }

    /// Stop sequence (07:09:39 burst): after a program was active, a
    /// standby push must reset both program and phase.
    #[test]
    fn rice_cooker_standby_push_clears_active_program() {
        let mut device = Device::new("H7180", "16:03:AA:BB:CC:DD:EE:FF");

        let running: Packet = serde_json::from_str(H7180_PROGRAM_3_MULTISYNC).unwrap();
        merge_iot_packet(&mut device, "H7180", &running);

        let standby = r#"{
            "proType": 2,
            "sku": "H7180",
            "device": "16:03:AA:BB:CC:DD:EE:FF",
            "softVersion": "1.00.23",
            "wifiSoftVersion": "1.00.23",
            "cmd": "multiSync",
            "type": 0,
            "transaction": "u_1",
            "pactType": 2,
            "pactCode": 1,
            "state": {"result": 1},
            "op": {"command": [
                "qhkAAAAAAAAAAAAAAAAAAAAAALM=",
                "qgUAAAAAAAAAAAAAAAAAAAAAAK8="
            ]}
        }"#;
        let packet: Packet = serde_json::from_str(standby).unwrap();
        merge_iot_packet(&mut device, "H7180", &packet);

        assert_eq!(device.rice_cooker_program, Some(0));
        assert_eq!(device.rice_cooker_phase, Some(0));
        // The last program's parameter block remains as a residual
        // report, exactly as the device itself keeps sending it.
        assert!(device.rice_cooker_params.is_some());
    }

    /// Keep Warm is program 0 with phase 8. These push payloads are not
    /// verbatim captures: each frame is the idle frame of the 07:09:35
    /// capture with the phase byte set to 8 and the XOR checksum recomputed.
    /// Whichever order the two frames arrive in, after a program has run the
    /// device must end up on program 0, phase 8.
    #[test]
    fn rice_cooker_keep_warm_push_sets_phase_8_in_either_order() {
        const PHASE_8: &str = "qhkACAAAAAAAAAAAAAAAAAAAALs=";
        const PROGRAM_0: &str = "qgUAAAAAAAAAAAAAAAAAAAAAAK8=";

        for frames in [[PHASE_8, PROGRAM_0], [PROGRAM_0, PHASE_8]] {
            let mut device = Device::new("H7180", "16:03:AA:BB:CC:DD:EE:FF");
            let running: Packet = serde_json::from_str(H7180_PROGRAM_3_MULTISYNC).unwrap();
            merge_iot_packet(&mut device, "H7180", &running);
            assert_eq!(device.rice_cooker_program, Some(3));

            let keep_warm = format!(
                r#"{{
                "proType": 2,
                "sku": "H7180",
                "device": "16:03:AA:BB:CC:DD:EE:FF",
                "softVersion": "1.00.23",
                "wifiSoftVersion": "1.00.23",
                "cmd": "multiSync",
                "type": 0,
                "transaction": "u_2",
                "pactType": 2,
                "pactCode": 1,
                "state": {{"result": 1}},
                "op": {{"command": ["{}", "{}"]}}
            }}"#,
                frames[0], frames[1]
            );
            let packet: Packet = serde_json::from_str(&keep_warm).unwrap();
            merge_iot_packet(&mut device, "H7180", &packet);

            assert_eq!(device.rice_cooker_program, Some(0), "{frames:?}");
            assert_eq!(device.rice_cooker_phase, Some(8), "{frames:?}");
        }
    }

    /// A packet that carries no power (here: mode only) re-stamps the status
    /// time while the merge carries the cached `on` forward. That must not
    /// look like a newer report of power than a command the bridge sent
    /// after the last real one; a packet that does carry power still wins.
    #[test]
    fn a_packet_without_power_does_not_hide_a_pending_power_command() {
        let mut device = Device::new("H605C", "30:F2:AA:BB:CC:DD:EE:FF");
        let packet = |state: &str| -> Packet {
            serde_json::from_str(&format!(
                r#"{{"sku":"H605C","device":"30:F2:AA:BB:CC:DD:EE:FF","cmd":"status",
                    "state":{state}}}"#
            ))
            .unwrap()
        };

        merge_iot_packet(
            &mut device,
            "H605C",
            &packet(r#"{"onOff":1,"brightness":50}"#),
        );
        device.set_power_command(false);
        merge_iot_packet(&mut device, "H605C", &packet(r#"{"mode":5}"#));

        assert_eq!(
            device.device_state().map(|state| state.on),
            Some(true),
            "the carried-forward state still reads on"
        );
        assert_eq!(
            device.is_powered_off(),
            Some(true),
            "a packet without power must not drop the pending power-off"
        );

        merge_iot_packet(&mut device, "H605C", &packet(r#"{"onOff":1}"#));
        assert_eq!(
            device.is_powered_off(),
            Some(false),
            "a report of power after the command wins"
        );
    }
}
