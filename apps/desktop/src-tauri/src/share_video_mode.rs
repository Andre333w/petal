//! Video mode for Windows window and display shares: the shared picture is
//! scaled down to Full HD on the GPU before it is read back.
//!
//! A 4K frame is about 30 MB of BGRA, read back from the GPU and copied again
//! before it is converted; that alone keeps a playing video well below the
//! share's frame rate. Text wants the full resolution, so this is a switch and
//! not a default.
//!
//! Both sides can flip it. The sharer writes the per-token store directly; a
//! viewer sends a small request to the sharer, who applies it to a share that
//! is really running. The sharer's participant metadata is the only state a
//! viewer shows, so a refused or lost request never looks applied. A sharer
//! that publishes no entry does not support the mode and gets no button.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock, Mutex};

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::session::{RoomGeneration, SessionState};
use crate::share_capture_options::ShareCaptureOptions;
use crate::sync_ext::MutexExt;

pub const TOPIC: &str = "petal.share-video-mode";
const VERSION: u8 = 1;
const REMOTE_CHANGED_EVENT: &str = "remote-share-video-mode-changed";
/// The long edge a share is scaled to while the mode is on.
const MAX_LONG_EDGE: u32 = 1920;

static ENABLED: LazyLock<Mutex<HashSet<u32>>> = LazyLock::new(|| Mutex::new(HashSet::new()));
/// What each remote sharer last published, by (owner identity, window id).
static REMOTE: LazyLock<Mutex<HashMap<(String, u32), bool>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Request {
    v: u8,
    window_id: u32,
    enabled: bool,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct RemoteChanged {
    window_id: u32,
    owner_identity: String,
    enabled: Option<bool>,
}

/// The size a frame is scaled to, or `None` when it is already small enough.
/// Even dimensions, because the encoder works on 2x2 chroma blocks.
pub(crate) fn output_size(width: u32, height: u32) -> Option<(u32, u32)> {
    let long = width.max(height);
    if long <= MAX_LONG_EDGE || width == 0 || height == 0 {
        return None;
    }
    let scale = |edge: u32| {
        let scaled = u64::from(edge) * u64::from(MAX_LONG_EDGE) + u64::from(long) / 2;
        (((scaled / u64::from(long)) as u32 + 1) & !1).max(2)
    };
    Some((scale(width), scale(height)))
}

/// Petal View publishes its own canvas and has no video mode.
pub(crate) fn supported(token: u32) -> bool {
    crate::region_window::resolve(token).is_none()
}

pub(crate) fn enabled(token: u32) -> bool {
    ENABLED.lock_unpoisoned().contains(&token)
}

/// Returns whether the stored value changed.
fn set(token: u32, on: bool) -> bool {
    let mut enabled = ENABLED.lock_unpoisoned();
    if on {
        enabled.insert(token)
    } else {
        enabled.remove(&token)
    }
}

pub(crate) fn clear(token: u32) {
    set(token, false);
}

async fn apply(state: &SessionState, window_id: u32, on: bool) -> Result<(), String> {
    if !supported(window_id) {
        return Err(format!("window {window_id} has no video mode"));
    }
    if !set(window_id, on) {
        return Ok(());
    }
    log::info!("windows session: share {window_id} video mode={on}");
    // A static window delivers no frame of its own: wake the capture thread so
    // switching back does not leave the scaled picture on the viewers' screens.
    crate::windows_screen_capture::wake_capture(window_id);
    if state.is_share_active(window_id) {
        if let Some((connection, _)) = state.control_channel_snapshot() {
            connection.set_shared_video_mode(window_id, on).await;
        }
    }
    Ok(())
}

/// Sharer side: usable before a share starts and while it runs.
#[tauri::command]
pub async fn set_share_video_mode(
    state: tauri::State<'_, SessionState>,
    window_id: u32,
    enabled: bool,
) -> Result<ShareCaptureOptions, String> {
    apply(state.inner(), window_id, enabled).await?;
    crate::share_capture_options::share_capture_options_for_state(state.inner(), window_id)
}

/// Viewer side: the sharer's published value, `None` when it has no such mode.
#[tauri::command]
pub fn remote_share_video_mode(window_id: u32, owner_identity: String) -> Option<bool> {
    REMOTE
        .lock_unpoisoned()
        .get(&(owner_identity, window_id))
        .copied()
}

/// Viewer side: ask the sharer to switch the mode of one shared window.
#[tauri::command]
pub async fn request_share_video_mode(
    state: tauri::State<'_, SessionState>,
    window_id: u32,
    owner_identity: String,
    enabled: bool,
) -> Result<(), String> {
    if remote_share_video_mode(window_id, owner_identity.clone()).is_none() {
        return Err(format!("the sharer of window {window_id} has no video mode"));
    }
    let (connection, _) = state
        .control_channel_snapshot()
        .ok_or_else(|| "not in a room".to_string())?;
    let payload = serde_json::to_vec(&Request {
        v: VERSION,
        window_id,
        enabled,
    })
    .map_err(|error| error.to_string())?;
    connection
        .room()
        .local_participant()
        .publish_data(livekit::DataPacket {
            payload,
            topic: Some(TOPIC.to_string()),
            reliable: true,
            destination_identities: vec![livekit::prelude::ParticipantIdentity(owner_identity)],
        })
        .await
        .map_err(|error| error.to_string())
}

/// Viewer side: record what a sharer's metadata says about one window and tell
/// the remote window's header when it changed.
pub(crate) fn observe_remote(app: &AppHandle, owner: &str, window_id: u32, metadata: &str) {
    let published =
        crate::transport::publisher::shared_window_video_mode_from_metadata(metadata, window_id);
    let key = (owner.to_string(), window_id);
    let previous = {
        let mut remote = REMOTE.lock_unpoisoned();
        match published {
            Some(on) => remote.insert(key, on),
            None => remote.remove(&key),
        }
    };
    if previous == published {
        return;
    }
    let _ = app.emit(
        REMOTE_CHANGED_EVENT,
        RemoteChanged {
            window_id,
            owner_identity: owner.to_string(),
            enabled: published,
        },
    );
}

fn parse_request(payload: &[u8]) -> Option<Request> {
    serde_json::from_slice::<Request>(payload)
        .ok()
        .filter(|request| request.v == VERSION)
}

/// Sharer side: apply viewers' requests to windows this client is sharing.
pub fn start_receiver_for_room(
    app: &AppHandle,
    room: Arc<livekit::Room>,
    generation: RoomGeneration,
) {
    let mut events = room.subscribe();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        while let Some(event) = events.recv().await {
            if !generation.is_current() {
                break;
            }
            let livekit::RoomEvent::DataReceived {
                payload,
                topic,
                participant,
                ..
            } = event
            else {
                continue;
            };
            if topic.as_deref() != Some(TOPIC) {
                continue;
            }
            let Some(sender) = participant.map(|participant| participant.identity().to_string())
            else {
                log::warn!("share video mode: ignored request without a sender identity");
                continue;
            };
            let Some(request) = parse_request(&payload) else {
                log::warn!("share video mode: ignored malformed request from '{sender}'");
                continue;
            };
            let Some(state) = app.try_state::<SessionState>() else {
                continue;
            };
            if !state.is_share_active(request.window_id) {
                log::warn!(
                    "share video mode: ignored request from '{sender}' for window {}, which is not shared",
                    request.window_id
                );
                continue;
            }
            log::info!(
                "share video mode: '{sender}' asked for {} on window {}",
                request.enabled,
                request.window_id
            );
            if let Err(error) = apply(state.inner(), request.window_id, request.enabled).await {
                log::warn!("share video mode: request from '{sender}' refused: {error}");
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_frames_above_full_hd_are_scaled_and_keep_their_shape() {
        assert_eq!(output_size(1920, 1080), None);
        assert_eq!(output_size(1280, 1920), None);
        assert_eq!(output_size(0, 4000), None);
        assert_eq!(output_size(3840, 2160), Some((1920, 1080)));
        assert_eq!(output_size(3840, 1980), Some((1920, 990)));
        assert_eq!(output_size(2160, 3840), Some((1080, 1920)));
        for (width, height) in [(1949, 1078), (2561, 1441), (5120, 1440), (3839, 1977)] {
            let (w, h) = output_size(width, height).expect("larger than Full HD");
            assert!(w % 2 == 0 && h % 2 == 0 && w.max(h) == 1920, "{w}x{h}");
            // Viewers treat a 5% aspect change as a new source window.
            assert!(!crate::windows_compositor::decoded_frame_has_source_aspect_change(
                Some((width, height)),
                (w, h)
            ));
        }
        assert_eq!(output_size(8000, 1), Some((1920, 2)));
    }

    #[test]
    fn the_choice_is_per_window_and_cleared_with_the_share() {
        clear(7101);
        assert!(!enabled(7101));
        assert!(set(7101, true));
        assert!(!set(7101, true), "no change the second time");
        assert!(enabled(7101) && !enabled(7102));
        crate::share_capture_options::clear(7101);
        assert!(!enabled(7101));
    }

    #[test]
    fn requests_round_trip_and_other_versions_are_refused() {
        let request = Request {
            v: VERSION,
            window_id: 20,
            enabled: true,
        };
        let payload = serde_json::to_vec(&request).unwrap();
        assert_eq!(
            String::from_utf8(payload.clone()).unwrap(),
            r#"{"v":1,"windowId":20,"enabled":true}"#
        );
        assert_eq!(parse_request(&payload), Some(request));
        assert_eq!(parse_request(br#"{"v":2,"windowId":20,"enabled":true}"#), None);
        assert_eq!(parse_request(b"[]"), None);
    }
}
