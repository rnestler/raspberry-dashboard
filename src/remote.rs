//! HTTP server that lets Home Assistant (or anything else on the LAN)
//! drive the dashboard remotely.
//!
//! Routes:
//! - `POST /widget/<name>` — switch to the named widget
//! - `POST /blank/on`  — blank the screen
//! - `POST /blank/off` — unblank the screen
//! - `POST /blank/toggle` — toggle the blank state
//! - `POST /blank` with body `{"blanked": bool}` — explicit set (used by
//!   Home Assistant's `switch.rest` platform via `body_on`/`body_off`)
//! - `GET  /blank` → `{"blanked": bool}` — current state (used by
//!   Home Assistant's `switch.rest` polling)
//! - `POST /youtube/play` with body `{"url": "..."}` — play a shared video
//! - `POST /youtube/pause` — pause or resume the video
//! - `POST /youtube/stop` — stop the video
//!
//! Every request must carry `Authorization: Bearer <token>`.

use std::collections::HashMap;
use std::sync::Arc;

use axum::Router;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::Json;
use axum::routing::{get, post};
use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use crate::config::RemoteControlConfig;

#[derive(Clone)]
struct AppState {
    name_to_id: Arc<HashMap<String, i32>>,
    token: Arc<String>,
    dashboard: slint::Weak<crate::Dashboard>,
}

/// Spawn the remote-control HTTP server.  The caller is responsible for
/// resolving the bearer token (typically via
/// [`crate::config::remote_control_token`]); the controller wires this
/// up in [`crate::widget::WidgetController::spawn_remote_control`].
pub fn spawn(
    config: RemoteControlConfig,
    token: String,
    name_to_id: HashMap<String, i32>,
    dashboard: slint::Weak<crate::Dashboard>,
) {
    let state = AppState {
        name_to_id: Arc::new(name_to_id),
        token: Arc::new(token),
        dashboard,
    };
    let listen = config.listen;

    std::thread::spawn(move || {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        rt.block_on(async move {
            let app = Router::new()
                .route("/widget/:name", post(switch_widget))
                .route("/blank", get(get_blank).post(set_blank_body))
                .route("/blank/:action", post(set_blank))
                .route("/youtube/play", post(youtube_play))
                .route("/youtube/:action", post(youtube_control))
                .with_state(state);

            info!("Remote control: listening on http://{listen}");
            let listener = match tokio::net::TcpListener::bind(listen).await {
                Ok(l) => l,
                Err(e) => {
                    error!("Remote control: failed to bind {listen}: {e}");
                    return;
                }
            };
            if let Err(e) = axum::serve(listener, app).await {
                error!("Remote control: server error: {e}");
            }
        });
    });
}

/// Returns `Err(401)` if the request's `Authorization` header does not
/// match `Bearer <token>`.
fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), StatusCode> {
    let provided = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if provided == Some(state.token.as_str()) {
        Ok(())
    } else {
        warn!("Remote control: rejected request with missing/bad bearer token");
        Err(StatusCode::UNAUTHORIZED)
    }
}

async fn switch_widget(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<&'static str, StatusCode> {
    check_auth(&state, &headers)?;
    let Some(&id) = state.name_to_id.get(&name) else {
        warn!("Remote control: unknown widget '{name}'");
        return Err(StatusCode::NOT_FOUND);
    };
    info!("Remote control: switching to widget '{name}' (id={id})");
    let handle = state.dashboard.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(dashboard) = handle.upgrade() {
            dashboard.invoke_activate_widget(id);
        }
    });
    Ok("ok")
}

async fn set_blank(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(action): Path<String>,
) -> Result<&'static str, StatusCode> {
    check_auth(&state, &headers)?;
    let op = match action.as_str() {
        "on" => BlankOp::On,
        "off" => BlankOp::Off,
        "toggle" => BlankOp::Toggle,
        _ => {
            warn!("Remote control: unknown blank action '{action}'");
            return Err(StatusCode::NOT_FOUND);
        }
    };
    info!("Remote control: blank {action}");
    let handle = state.dashboard.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(dashboard) = handle.upgrade() {
            let value = match op {
                BlankOp::On => true,
                BlankOp::Off => false,
                BlankOp::Toggle => !dashboard.get_blanked(),
            };
            dashboard.set_blanked(value);
        }
    });
    Ok("ok")
}

enum BlankOp {
    On,
    Off,
    Toggle,
}

#[derive(Deserialize, Serialize)]
struct BlankStatus {
    blanked: bool,
}

async fn get_blank(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<BlankStatus>, StatusCode> {
    check_auth(&state, &headers)?;
    let (tx, rx) = oneshot::channel();
    let handle = state.dashboard.clone();
    let _ = slint::invoke_from_event_loop(move || {
        let value = handle.upgrade().map(|d| d.get_blanked()).unwrap_or(false);
        let _ = tx.send(value);
    });
    let blanked = rx.await.unwrap_or(false);
    Ok(Json(BlankStatus { blanked }))
}

async fn set_blank_body(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<BlankStatus>,
) -> Result<&'static str, StatusCode> {
    check_auth(&state, &headers)?;
    info!("Remote control: blank set blanked={}", body.blanked);
    let handle = state.dashboard.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(dashboard) = handle.upgrade() {
            dashboard.set_blanked(body.blanked);
        }
    });
    Ok("ok")
}

#[derive(Deserialize)]
struct PlayRequest {
    /// Shared text containing a YouTube link.
    url: String,
}

/// Returns `Err(404)` if the YouTube widget is not enabled.
fn check_youtube(state: &AppState) -> Result<(), StatusCode> {
    if state.name_to_id.contains_key("youtube") {
        Ok(())
    } else {
        warn!("Remote control: YouTube widget is not enabled");
        Err(StatusCode::NOT_FOUND)
    }
}

async fn youtube_play(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PlayRequest>,
) -> Result<&'static str, StatusCode> {
    check_auth(&state, &headers)?;
    check_youtube(&state)?;
    // Only the ID is passed on, never the text itself.
    let Some(id) = crate::youtube_url::extract_video_id(&body.url) else {
        warn!("Remote control: no YouTube link in request");
        return Err(StatusCode::BAD_REQUEST);
    };
    let id = slint::SharedString::from(id);
    let handle = state.dashboard.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(dashboard) = handle.upgrade() {
            dashboard.invoke_play_video(id);
        }
    });
    Ok("ok")
}

async fn youtube_control(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(action): Path<String>,
) -> Result<&'static str, StatusCode> {
    check_auth(&state, &headers)?;
    check_youtube(&state)?;
    let run: fn(crate::Dashboard) = match action.as_str() {
        "pause" => |d| d.invoke_toggle_video_pause(),
        "stop" => |d| d.invoke_stop_video(),
        _ => {
            warn!("Remote control: unknown youtube action '{action}'");
            return Err(StatusCode::NOT_FOUND);
        }
    };
    let handle = state.dashboard.clone();
    let _ = slint::invoke_from_event_loop(move || {
        if let Some(dashboard) = handle.upgrade() {
            run(dashboard);
        }
    });
    Ok("ok")
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderMap;

    fn test_state(token: &str) -> AppState {
        AppState {
            name_to_id: Arc::new(HashMap::new()),
            token: Arc::new(token.to_string()),
            dashboard: slint::Weak::default(),
        }
    }

    #[test]
    fn check_youtube_requires_widget() {
        let mut state = test_state("secret");
        assert_eq!(check_youtube(&state), Err(StatusCode::NOT_FOUND));
        state.name_to_id = Arc::new(HashMap::from([("youtube".to_string(), 6)]));
        assert!(check_youtube(&state).is_ok());
    }

    #[test]
    fn check_auth_valid_token() {
        let state = test_state("secret");
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer secret".parse().unwrap(),
        );
        assert!(check_auth(&state, &headers).is_ok());
    }

    #[test]
    fn check_auth_invalid_token() {
        let state = test_state("secret");
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Bearer wrong".parse().unwrap(),
        );
        assert_eq!(check_auth(&state, &headers), Err(StatusCode::UNAUTHORIZED));
    }

    #[test]
    fn check_auth_missing_header() {
        let state = test_state("secret");
        let headers = HeaderMap::new();
        assert_eq!(check_auth(&state, &headers), Err(StatusCode::UNAUTHORIZED));
    }

    #[test]
    fn check_auth_wrong_scheme() {
        let state = test_state("secret");
        let mut headers = HeaderMap::new();
        headers.insert(
            axum::http::header::AUTHORIZATION,
            "Basic dXNlcjpwYXNz".parse().unwrap(),
        );
        assert_eq!(check_auth(&state, &headers), Err(StatusCode::UNAUTHORIZED));
    }
}
