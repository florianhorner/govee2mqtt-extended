// Every handler here returns `Result<Response, Response>`, the idiomatic axum
// shape: the error arm is an already-rendered HTTP response, not an error value
// waiting to be formatted. `result_large_err` measures that arm against a
// 128-byte budget and flags all 13 handlers. Boxing an `axum::response::Response`
// to satisfy it would add an allocation and a deref to every request path while
// changing nothing a user can observe, so the lint is allowed for this module.
//
// The lint began firing when CI's `dtolnay/rust-toolchain@stable` rolled from
// 1.94 to 1.98; the code it flags is unchanged and predates that.
#![allow(clippy::result_large_err)]

use crate::service::coordinator::Coordinator;
use crate::service::device::{Device, DeviceState};
use crate::service::state::StateHandle;
use anyhow::Context;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Serialize;
use std::net::IpAddr;
use tower_http::services::ServeDir;

fn response_with_code<T: ToString + std::fmt::Display>(code: StatusCode, err: T) -> Response {
    if !code.is_success() {
        log::error!("err: {err:#}");
    }

    let mut response = Json(serde_json::json!({
        "code": code.as_u16(),
        "msg": format!("{err:#}")
    }))
    .into_response();
    *response.status_mut() = code;
    response
}

fn generic<T: ToString + std::fmt::Display>(err: T) -> Response {
    response_with_code(StatusCode::INTERNAL_SERVER_ERROR, err)
}

fn not_found<T: ToString + std::fmt::Display>(err: T) -> Response {
    response_with_code(StatusCode::NOT_FOUND, err)
}

fn bad_request<T: ToString + std::fmt::Display>(err: T) -> Response {
    response_with_code(StatusCode::BAD_REQUEST, err)
}

async fn resolve_device_for_control(
    state: &StateHandle,
    id: &str,
) -> Result<Coordinator, Response> {
    state
        .resolve_device_for_control(id)
        .await
        .map_err(not_found)
}

async fn resolve_device_read_only(state: &StateHandle, id: &str) -> Result<Device, Response> {
    state.resolve_device_read_only(id).await.map_err(not_found)
}

/// Returns a json array of device information
async fn list_devices(State(state): State<StateHandle>) -> Result<Response, Response> {
    let mut devices = state.devices().await;
    devices.sort_by_key(|d| (d.room_name().map(|name| name.to_string()), d.name()));
    let mqtt_connected = state.get_hass_client().await.is_some();

    #[derive(Serialize)]
    struct DeviceItem {
        pub sku: String,
        pub id: String,
        pub name: String,
        pub room: Option<String>,
        pub ip: Option<IpAddr>,
        pub state: Option<DeviceState>,
        pub mqtt_connected: bool,
        pub api_available: bool,
        pub lan_active: bool,
        pub cloud_online: Option<bool>,
    }

    let devices: Vec<_> = devices
        .into_iter()
        .map(|d| {
            let device_state = d.device_state();
            let cloud_online = device_state.as_ref().and_then(|state| state.online);
            let api_available = d.http_device_info.is_some();
            let ip = d.ip_addr();
            DeviceItem {
                name: d.name(),
                room: d.room_name().map(|r| r.to_string()),
                ip,
                state: device_state,
                mqtt_connected,
                api_available,
                lan_active: ip.is_some(),
                cloud_online,
                sku: d.sku,
                id: d.id,
            }
        })
        .collect();

    Ok(Json(devices).into_response())
}

/// Turns on a given device
async fn device_power_on(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_power_on(&device, true)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Turns off a given device
async fn device_power_off(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_power_on(&device, false)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Sets the brightness level of a given device
async fn device_set_brightness(
    State(state): State<StateHandle>,
    Path((id, level)): Path<(String, u8)>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_brightness(&device, level)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Sets the color temperature of a given device
async fn device_set_color_temperature(
    State(state): State<StateHandle>,
    Path((id, kelvin)): Path<(String, u32)>,
) -> Result<Response, Response> {
    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_color_temperature(&device, kelvin)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Sets the RGB color of a given device
async fn device_set_color(
    State(state): State<StateHandle>,
    Path((id, color)): Path<(String, String)>,
) -> Result<Response, Response> {
    let color = csscolorparser::parse(&color)
        .map_err(|err| bad_request(format!("error parsing color '{color}': {err}")))?;
    let [r, g, b, _a] = color.to_rgba8();

    let device = resolve_device_for_control(&state, &id).await?;

    state
        .device_set_color_rgb(&device, r, g, b)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Activates the named scene for a given device
async fn device_set_scene(
    State(state): State<StateHandle>,
    Path((id, scene)): Path<(String, String)>,
) -> Result<Response, Response> {
    let device = state
        .coordinate_device_control(&id)
        .await
        .map_err(not_found)?;

    state
        .device_set_scene(&device, &scene)
        .await
        .map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

/// Returns a JSON array of the available scenes with category structure preserved
async fn device_list_scenes_categorized(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_read_only(&state, &id).await?;

    let catalog = state
        .device_list_scenes_categorized(&device)
        .await
        .map_err(generic)?;

    Ok(Json(catalog).into_response())
}

/// Returns a JSON array of the available scene names for a given device
async fn device_list_scenes(
    State(state): State<StateHandle>,
    Path(id): Path<String>,
) -> Result<Response, Response> {
    let device = resolve_device_read_only(&state, &id).await?;

    let scenes = state.device_list_scenes(&device).await.map_err(generic)?;

    Ok(Json(scenes).into_response())
}

async fn list_one_clicks(State(state): State<StateHandle>) -> Result<Response, Response> {
    let undoc = state
        .get_undoc_client()
        .await
        .ok_or_else(|| {
            anyhow::anyhow!("Govee cloud API unavailable: is your email/password configured?")
        })
        .map_err(generic)?;
    let items = undoc.parse_one_clicks().await.map_err(generic)?;

    Ok(Json(items).into_response())
}

async fn activate_one_click(
    State(state): State<StateHandle>,
    Path(name): Path<String>,
) -> Result<Response, Response> {
    let undoc = state
        .get_undoc_client()
        .await
        .ok_or_else(|| {
            anyhow::anyhow!("Govee cloud API unavailable: is your email/password configured?")
        })
        .map_err(generic)?;
    let items = undoc.parse_one_clicks().await.map_err(generic)?;
    let item = items
        .iter()
        .find(|item| item.name == name)
        .ok_or_else(|| anyhow::anyhow!("didn't find item {name}"))
        .map_err(not_found)?;

    state.activate_one_click(item).await.map_err(generic)?;

    Ok(response_with_code(StatusCode::OK, "ok"))
}

async fn redirect_to_index() -> Response {
    axum::response::Redirect::to("/assets/index.html").into_response()
}

fn build_router(state: StateHandle) -> Router {
    Router::new()
        .route("/api/devices", get(list_devices))
        .route("/api/device/{id}/power/on", get(device_power_on))
        .route("/api/device/{id}/power/off", get(device_power_off))
        .route(
            "/api/device/{id}/brightness/{level}",
            get(device_set_brightness),
        )
        .route(
            "/api/device/{id}/colortemp/{kelvin}",
            get(device_set_color_temperature),
        )
        .route("/api/device/{id}/color/{color}", get(device_set_color))
        .route("/api/device/{id}/scene/{scene}", get(device_set_scene))
        .route("/api/device/{id}/scenes", get(device_list_scenes))
        .route(
            "/api/device/{id}/scene-catalog",
            get(device_list_scenes_categorized),
        )
        .route("/api/oneclicks", get(list_one_clicks))
        .route("/api/oneclick/activate/{scene}", get(activate_one_click))
        .route("/", get(redirect_to_index))
        .nest_service("/assets", ServeDir::new("assets"))
        .with_state(state)
}

#[cfg(test)]
#[tokio::test]
async fn incomplete_light_metadata_does_not_cancel_a_pending_power_off() {
    use crate::service::hass::tests::{assert_power_only_retry, dark_strip_left_lit};
    let id = "AA:BB:CC:DD:EE:FF:42:2A";
    for (control, expected) in [
        ("brightness", "unexpected parameter type for brightness"),
        ("rgb", "device has no colorRgb"),
        ("kelvin", "device has no colorTemperatureK"),
        ("on", "device has no powerSwitch"),
        ("off", "device has no powerSwitch"),
        (
            "bad range",
            "unexpected parameter type for colorTemperatureK",
        ),
        ("bad enum", "powerSwitch has no on/off"),
    ] {
        let (state, captured, fail_power) = dark_strip_left_lit().await;
        let original = state.device_by_id(id).await.unwrap().video_power_off;
        let instance = match control {
            "bad range" => "colorTemperatureK",
            "bad enum" => "powerSwitch",
            _ => "brightness",
        };
        let info = serde_json::from_value(serde_json::json!({
            "device":id, "sku":"H605C", "type":"devices.types.light",
            "capabilities":[{"type":"devices.capabilities.range","instance":instance}]
        }))
        .unwrap();
        state
            .device_mut("H605C", id)
            .await
            .set_http_device_info(info);
        let handle = State(state.clone());
        let result = match control {
            "brightness" => device_set_brightness(handle, Path((id.into(), 42))).await,
            "rgb" => device_set_color(handle, Path((id.into(), "red".into()))).await,
            "kelvin" | "bad range" => {
                device_set_color_temperature(handle, Path((id.into(), 3000))).await
            }
            "on" | "bad enum" => device_power_on(handle, Path(id.into())).await,
            _ => device_power_off(handle, Path(id.into())).await,
        };
        let body = axum::body::to_bytes(result.unwrap_err().into_body(), 4096)
            .await
            .unwrap();
        let message = String::from_utf8_lossy(&body);
        assert!(message.contains(expected), "{control}: {message}");
        assert_power_only_retry(&state, &captured, &fail_power, original).await;
    }
}

#[cfg(test)]
#[tokio::test]
async fn unsupported_http_brightness_keeps_the_owed_power_off() {
    use crate::service::device::VideoPowerOff;
    let state = StateHandle::new(crate::service::state::State::new());
    let fixture = crate::platform_api::test::SceneCatalogFixture::new(&[], vec![]).await;
    let id = "AA:BB:CC:DD:EE:FF:42:2A";
    let retry = VideoPowerOff::Retry(std::time::Instant::now());
    {
        let mut device = state.device_mut("H605C", id).await;
        device.set_http_device_info(fixture.info.clone());
        device.set_video_mode(false);
        device.video_power_off = retry;
    }
    state.set_platform_client(fixture.client.clone()).await;
    let response = device_set_brightness(State(state.clone()), Path((id.into(), 42)))
        .await
        .unwrap_err();
    let body = axum::body::to_bytes(response.into_body(), 4096)
        .await
        .unwrap();
    assert!(String::from_utf8_lossy(&body).contains("no brightness"));
    assert_eq!(state.device_by_id(id).await.unwrap().video_power_off, retry);
}

#[cfg(test)]
async fn activate_and_read_error(state: StateHandle, name: String) -> Result<(), String> {
    match activate_one_click(State(state), Path(name)).await {
        Ok(response) => {
            assert_eq!(response.status(), StatusCode::OK);
            Ok(())
        }
        Err(response) => {
            assert_eq!(response.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            Err(String::from_utf8_lossy(&body).into_owned())
        }
    }
}

#[cfg(test)]
#[tokio::test]
async fn late_strip_retry_is_cleared_by_its_own_http_shortcut_message() {
    use crate::service::hass::tests::check_shortcut_clears_the_strips_it_reaches;
    check_shortcut_clears_the_strips_it_reaches(activate_and_read_error).await;
}

#[cfg(test)]
#[tokio::test]
async fn late_strip_keeps_its_retry_when_the_http_shortcut_stops_before_it() {
    use crate::service::hass::tests::check_shortcut_stopped_before_a_late_strip;
    check_shortcut_stopped_before_a_late_strip(activate_and_read_error).await;
}

#[cfg(test)]
#[test]
fn test_build_router() {
    // axum has a history of chaning the URL syntax across
    // semver bumps; while that is OK, the syntax changes
    // are not caught at compile time, so we need a runtime
    // check to verify that the syntax is still good.
    // This next line will panic if axum decides that
    // the syntax is bad.
    let _ = build_router(StateHandle::default());
}

pub async fn run_http_server(state: StateHandle, port: u16) -> anyhow::Result<()> {
    let app = build_router(state);
    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .with_context(|| format!("run_http_server: binding to port {port}"))?;
    let addr = listener.local_addr()?;
    log::info!("http server addr is {addr:?}");
    if let Err(err) = axum::serve(listener, app).await {
        log::error!("http server stopped: {err:#}");
    }

    Ok(())
}
