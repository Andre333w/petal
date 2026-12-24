//! Drop files onto a remote share (file transfer, stage 1): the wiring between
//! the pure rules in [crate::remote_file_transfer] and the room.
//!
//! Wire protocol, all on the byte-stream topic
//! [rft::REMOTE_FILE_TRANSFER_TOPIC], told apart by the `kind` attribute:
//!
//! 1. viewer -> host `request`: JSON [DropRequest] (names + sizes), with
//!    `windowId` and the viewer's active remote-control `grantToken`.
//! 2. host -> viewer `answer`: JSON [DropAnswer]. The host asks its user ONCE
//!    per request, with the whole list, in the control-consent panel
//!    ([ControlConsentPromptKind::FileDrop]). A 30 s timeout denies.
//! 3. viewer -> host `file`: one stream per accepted file (`operationId`,
//!    `index`, `grantToken`), exactly the declared size.
//!
//! Pulling files (feature 2) is a lazy clipboard like RDP's and lives in
//! [super::file_pull]; it shares this topic and its helpers. After a
//! controller's remote Copy of files the host sends only a manifest
//! (`offer`); the controller's local paste sends `fetch` per file, the host
//! asks its user once per offer at the first `fetch` and then streams that
//! file as a `file` stream. `revoke` drops an offer the controller no longer
//! holds.
//!
//! Every host step re-checks that the sender still holds the control grant
//! for the shared window. Files land in the host's Downloads/Petal through a
//! temporary file and a no-overwrite link, under a name from
//! [rft::unique_destination]; the remote name is never joined unchecked.
//! Logs carry counts and closed reason codes only, never names or paths.

use std::path::PathBuf;

use livekit::StreamWriter;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::remote_file_transfer::{
    self as rft, DropDestination, DropFile, DropPoint, DropRequest, FileTransferError,
    IncomingFile,
};

const KIND_REQUEST: &str = "request";
const KIND_ANSWER: &str = "answer";
const KIND_FILE: &str = "file";
/// host -> viewer: what became of one file of a drop (saved or why not).
const KIND_RESULT: &str = "result";
/// receiver -> sender of a file: how much of it was consumed (flow control).
const KIND_ACK: &str = "ack";
/// Flow control version this build speaks.
pub(crate) const FLOW_VERSION: u32 = 1;
/// At most this many bytes of one file may be sent and not yet acknowledged.
/// The SFU drops a receiver whose data channel buffer overflows, and file
/// bytes share the reliable channel with clicks and keys, so the window is
/// kept small: it bounds both.
pub(crate) const FLOW_WINDOW: u64 = 1024 * 1024;
/// A receiver acknowledges at least every this many bytes, and at the end.
pub(crate) const FLOW_ACK_EVERY: u64 = 256 * 1024;
/// A sender gives up when no acknowledgement arrives for this long.
const FLOW_STALL_TIMEOUT: Duration = Duration::from_secs(30);
pub(super) const KIND_OFFER: &str = "offer";
pub(super) const KIND_FETCH: &str = "fetch";
pub(super) const KIND_REVOKE: &str = "revoke";
/// controller -> host: a paste let go of a pulled file; stop sending it.
pub(super) const KIND_CANCEL: &str = "cancel";
pub(super) const JSON_MIME: &str = "application/json";
pub(super) const FILE_MIME: &str = "application/octet-stream";
/// Ceiling for the JSON request/answer bodies (100 names of <= 255 bytes fit).
pub(super) const MAX_CONTROL_BODY_BYTES: usize = 64 * 1024;
/// How long an approved batch may sit without any progress (no file started,
/// none in flight, no bytes) before the host forgets it. Counted from the
/// last progress, not from the approval, so a long batch on a slow link that
/// keeps moving is never cut off.
const ACCEPTED_IDLE_TTL: Duration = Duration::from_secs(15 * 60);
/// How long the viewer keeps a request it has not heard back about.
const OUTGOING_TTL: Duration = Duration::from_secs(60);
/// The host's own timeout answers first; past this much more nobody will.
const ANSWER_GRACE: Duration = Duration::from_secs(15);
/// One stream may stall this long between chunks before the host gives up.
pub(super) const CHUNK_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
/// Files share the reliable channel with clicks and keys: send in small
/// chunks with a short pause so input is never stuck behind a large file.
const CHUNK_BYTES: usize = 64 * 1024;
const CHUNK_PAUSE: Duration = Duration::from_millis(4);
/// How often a file in flight re-checks that it may go on (control grant on
/// the host, a refusal already reported on the viewer).
pub(super) const GRANT_RECHECK: Duration = Duration::from_millis(200);
pub(crate) const FILE_DROP_STATUS_EVENT: &str = "remote-file-transfer-status";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DropAnswer {
    pub(crate) operation_id: String,
    pub(crate) accepted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
    /// Pull only: the refusal concerns this file of the offer, not all of it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) index: Option<usize>,
    /// On an approval: the flow control this host speaks (it acknowledges
    /// what it wrote). Absent from older hosts, which get the old pace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) flow: Option<u32>,
}

/// either direction `ack`: the receiver of file `index` has consumed
/// `received` bytes of it (written to disk, or handed to the paste).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AckBody {
    pub(crate) operation_id: String,
    pub(crate) index: usize,
    pub(crate) received: u64,
}

/// host -> viewer `result`: the outcome of one dropped file, so the viewer
/// shows what really happened instead of "sent".
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileResult {
    pub(crate) operation_id: String,
    pub(crate) index: usize,
    pub(crate) saved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<String>,
}

/// Status for the local UI on either side. Counts and reason codes only.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FileDropStatus {
    pub(crate) role: &'static str,
    pub(crate) window_id: u32,
    pub(crate) peer_identity: String,
    pub(crate) operation_id: String,
    pub(crate) status: &'static str,
    pub(crate) file_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) reason: Option<&'static str>,
    /// Viewer, after the host's results: how many files the batch had.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) total_count: Option<usize>,
}

#[derive(Debug)]
pub(super) enum PendingKind {
    /// The controller wants to put these files on this host.
    Drop,
    /// A controller pasted the files of its remote Copy; the offer lives in
    /// [super::file_pull] (the host asks once per offer).
    Pull,
}

#[derive(Debug)]
pub(super) struct PendingDrop {
    pub(super) sender: String,
    /// The batch id the controller chose (its request, or its Copy for a
    /// pull). The map key is a consent id the HOST picks, so a controller can
    /// never make one prompt's answer land on another question.
    pub(super) peer_operation_id: String,
    pub(super) window_id: u32,
    pub(super) grant_token: String,
    pub(super) files: Vec<DropFile>,
    pub(super) deadline: Instant,
    pub(super) kind: PendingKind,
    /// Where an approved drop is saved. Chosen BEFORE the sharer is asked, so
    /// the prompt shows the real place; never sent to the viewer.
    pub(super) destination: DropDestination,
}

#[derive(Debug)]
struct AcceptedDrop {
    sender: String,
    window_id: u32,
    grant_token: String,
    files: Vec<DropFile>,
    /// None = not started, Some(false) = in flight, Some(true) = saved/failed.
    progress: Vec<Option<bool>>,
    saved: usize,
    dest_dir: PathBuf,
    /// Approval, a file starting or finishing, or bytes arriving.
    last_progress: Instant,
}

impl AcceptedDrop {
    /// Still worth keeping: a file is in flight (its stream has its own idle
    /// timeout) or something happened within [ACCEPTED_IDLE_TTL].
    fn is_live(&self, now: Instant) -> bool {
        self.progress.contains(&Some(false))
            || now.saturating_duration_since(self.last_progress) < ACCEPTED_IDLE_TTL
    }
}

/// Bytes of an accepted batch arrived: it is making progress.
fn touch_batch(sender: &str, operation_id: &str, now: Instant) {
    touch_in(&mut accepted().lock_unpoisoned(), sender, operation_id, now);
}

fn touch_in(
    map: &mut HashMap<AcceptedKey, AcceptedDrop>,
    sender: &str,
    operation_id: &str,
    now: Instant,
) {
    if let Some(batch) = map.get_mut(&(sender.to_string(), operation_id.to_string())) {
        batch.last_progress = now;
    }
}

#[derive(Debug)]
struct OutgoingDrop {
    /// "viewer" for a drop, "host" for a pull (status events only).
    role: &'static str,
    target: String,
    window_id: u32,
    grant_token: String,
    paths: Vec<PathBuf>,
    sizes: Vec<u64>,
    created: Instant,
}

pub(super) fn pending() -> &'static Mutex<HashMap<String, PendingDrop>> {
    static M: OnceLock<Mutex<HashMap<String, PendingDrop>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}
/// Accepted batches by (controller, its batch id): ids are only unique per controller.
type AcceptedKey = (String, String);

fn accepted() -> &'static Mutex<HashMap<AcceptedKey, AcceptedDrop>> {
    static M: OnceLock<Mutex<HashMap<AcceptedKey, AcceptedDrop>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}
fn outgoing() -> &'static Mutex<HashMap<String, OutgoingDrop>> {
    static M: OnceLock<Mutex<HashMap<String, OutgoingDrop>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Viewer: a drop whose files are being sent, waiting for the host's results.
#[derive(Debug)]
struct SentDrop {
    role: &'static str,
    target: String,
    window_id: u32,
    /// Per file: None = no result yet, Some(Ok) saved, Some(Err(reason)).
    results: Vec<Option<Result<(), &'static str>>>,
    /// Approval, a result, or bytes going out.
    last_progress: Instant,
}

/// How long the viewer waits for the results of a drop once nothing moves.
const SENT_TTL: Duration = Duration::from_secs(30 * 60);

fn sent_drops() -> &'static Mutex<HashMap<String, SentDrop>> {
    static M: OnceLock<Mutex<HashMap<String, SentDrop>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record one result; Some((saved, total, first failure)) once all are in.
fn note_result(
    batch: &mut SentDrop,
    index: usize,
    outcome: Result<(), &'static str>,
) -> Option<(usize, usize, Option<&'static str>)> {
    let slot = batch.results.get_mut(index)?;
    if slot.is_some() {
        return None;
    }
    *slot = Some(outcome);
    if batch.results.iter().any(Option::is_none) {
        return None;
    }
    let saved = batch.results.iter().filter(|r| matches!(r, Some(Ok(())))).count();
    let failure = batch.results.iter().find_map(|r| match r {
        Some(Err(reason)) => Some(*reason),
        _ => None,
    });
    Some((saved, batch.results.len(), failure))
}

/// Has the host already told us this file failed? Then stop sending it.
fn sent_file_failed(operation_id: &str, index: usize) -> Option<&'static str> {
    let mut map = sent_drops().lock_unpoisoned();
    let batch = map.get_mut(operation_id)?;
    // Asked while the file is on its way: the batch is alive.
    batch.last_progress = Instant::now();
    match batch.results.get(index).copied().flatten() {
        Some(Err(reason)) => Some(reason),
        _ => None,
    }
}
/// Room left / all grants dropped: forget every batch on both sides.
pub(crate) fn clear_all() {
    pending().lock_unpoisoned().clear();
    accepted().lock_unpoisoned().clear();
    outgoing().lock_unpoisoned().clear();
    sent_drops().lock_unpoisoned().clear();
    super::file_pull::clear_all();
}

/// A controller lost its grant or left: its batches die with it.
pub(crate) fn clear_for_sender(controller_id: &str) {
    pending()
        .lock_unpoisoned()
        .retain(|_, p| p.sender != controller_id);
    accepted()
        .lock_unpoisoned()
        .retain(|_, a| a.sender != controller_id);
    outgoing()
        .lock_unpoisoned()
        .retain(|_, o| o.target != controller_id);
    super::file_pull::clear_for_controller(controller_id);
}

fn new_operation_id() -> Result<String, String> {
    remote_clipboard::new_operation_id().map_err(|error| error.to_string())
}

// ---------------------------------------------------------------- stream meta

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StreamMeta {
    Request {
        window_id: u32,
        grant_token: String,
        declared: usize,
    },
    Answer {
        declared: usize,
    },
    Result {
        declared: usize,
    },
    Ack {
        declared: usize,
    },
    Offer {
        window_id: u32,
        grant_token: String,
        declared: usize,
    },
    Fetch {
        window_id: u32,
        grant_token: String,
        declared: usize,
    },
    Revoke {
        window_id: u32,
        grant_token: String,
        declared: usize,
    },
    Cancel {
        declared: usize,
    },
    File {
        operation_id: String,
        index: usize,
        grant_token: String,
        declared: u64,
    },
}

/// Parse and bound the stream header. Anything unexpected is dropped unread.
pub(crate) fn stream_meta(info: &livekit::ByteStreamInfo) -> Option<StreamMeta> {
    if info.topic != rft::REMOTE_FILE_TRANSFER_TOPIC {
        return None;
    }
    let total = info.total_length?;
    let attrs = &info.attributes;
    match attrs.get("kind")?.as_str() {
        KIND_REQUEST => {
            if info.mime_type != JSON_MIME || attrs.len() != 3 {
                return None;
            }
            let declared = usize::try_from(total).ok()?;
            if !(1..=MAX_CONTROL_BODY_BYTES).contains(&declared) {
                return None;
            }
            let grant_token = attrs.get("grantToken")?.clone();
            if grant_token.is_empty() {
                return None;
            }
            Some(StreamMeta::Request {
                window_id: attrs.get("windowId")?.parse().ok()?,
                grant_token,
                declared,
            })
        }
        KIND_OFFER | KIND_FETCH | KIND_REVOKE | KIND_CANCEL => {
            if info.mime_type != JSON_MIME || attrs.len() != 3 {
                return None;
            }
            let declared = usize::try_from(total).ok()?;
            if !(1..=MAX_CONTROL_BODY_BYTES).contains(&declared) {
                return None;
            }
            let grant_token = attrs.get("grantToken")?.clone();
            if grant_token.is_empty() {
                return None;
            }
            let window_id = attrs.get("windowId")?.parse().ok()?;
            Some(match attrs.get("kind")?.as_str() {
                KIND_OFFER => StreamMeta::Offer {
                    window_id,
                    grant_token,
                    declared,
                },
                KIND_FETCH => StreamMeta::Fetch {
                    window_id,
                    grant_token,
                    declared,
                },
                KIND_CANCEL => StreamMeta::Cancel { declared },
                _ => StreamMeta::Revoke {
                    window_id,
                    grant_token,
                    declared,
                },
            })
        }
        KIND_ANSWER => {
            if info.mime_type != JSON_MIME || attrs.len() != 1 {
                return None;
            }
            let declared = usize::try_from(total).ok()?;
            if !(1..=MAX_CONTROL_BODY_BYTES).contains(&declared) {
                return None;
            }
            Some(StreamMeta::Answer { declared })
        }
        KIND_RESULT => {
            if info.mime_type != JSON_MIME || attrs.len() != 1 {
                return None;
            }
            let declared = usize::try_from(total).ok()?;
            if !(1..=MAX_CONTROL_BODY_BYTES).contains(&declared) {
                return None;
            }
            Some(StreamMeta::Result { declared })
        }
        KIND_ACK => {
            if info.mime_type != JSON_MIME || attrs.len() != 1 {
                return None;
            }
            let declared = usize::try_from(total).ok()?;
            if !(1..=MAX_CONTROL_BODY_BYTES).contains(&declared) {
                return None;
            }
            Some(StreamMeta::Ack { declared })
        }
        KIND_FILE => {
            if info.mime_type != FILE_MIME || attrs.len() != 4 {
                return None;
            }
            let operation_id = attrs.get("operationId")?.clone();
            if !rft::operation_id_is_valid(&operation_id) || total > rft::MAX_FILE_BYTES {
                return None;
            }
            let grant_token = attrs.get("grantToken")?.clone();
            if grant_token.is_empty() {
                return None;
            }
            Some(StreamMeta::File {
                operation_id,
                index: attrs.get("index")?.parse().ok()?,
                grant_token,
                declared: total,
            })
        }
        _ => None,
    }
}

async fn read_small_body(
    mut reader: livekit::ByteStreamReader,
    declared: usize,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + CHUNK_IDLE_TIMEOUT;
    let mut body = Vec::with_capacity(declared);
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let Some(chunk) = tokio::time::timeout(remaining, reader.next()).await.ok()? else {
            break;
        };
        let chunk = chunk.ok()?;
        if body.len() + chunk.len() > declared {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    (body.len() == declared).then_some(body)
}

/// Entry point from the room receiver for every stream on our topic.
pub(crate) fn on_stream_opened(
    app: &AppHandle,
    local_identity: &str,
    sender_identity: String,
    reader: livekit::ByteStreamReader,
    generation: RoomGeneration,
) {
    let Some(meta) = stream_meta(reader.info()) else {
        return;
    };
    let app = app.clone();
    let local_identity = local_identity.to_string();
    tauri::async_runtime::spawn(async move {
        match meta {
            StreamMeta::Request {
                window_id,
                grant_token,
                declared,
            } => {
                let Some(body) = read_small_body(reader, declared).await else {
                    return;
                };
                if generation.is_current() {
                    host_on_request(
                        &app,
                        &local_identity,
                        &sender_identity,
                        window_id,
                        grant_token,
                        &body,
                    );
                }
            }
            StreamMeta::Answer { declared } => {
                let Some(body) = read_small_body(reader, declared).await else {
                    return;
                };
                if generation.is_current() {
                    viewer_on_answer(&app, &sender_identity, &body);
                }
            }
            StreamMeta::Ack { declared } => {
                let Some(body) = read_small_body(reader, declared).await else {
                    return;
                };
                if generation.is_current() {
                    on_ack(&sender_identity, &body);
                }
            }
            StreamMeta::Result { declared } => {
                let Some(body) = read_small_body(reader, declared).await else {
                    return;
                };
                if generation.is_current() {
                    viewer_on_result(&app, &sender_identity, &body);
                }
            }
            StreamMeta::Offer {
                window_id,
                grant_token,
                declared,
            } => {
                let Some(body) = read_small_body(reader, declared).await else {
                    return;
                };
                if generation.is_current() {
                    super::file_pull::viewer_on_offer(
                        &app,
                        &sender_identity,
                        window_id,
                        grant_token,
                        &body,
                    )
                    .await;
                }
            }
            StreamMeta::Fetch {
                window_id,
                grant_token,
                declared,
            } => {
                let Some(body) = read_small_body(reader, declared).await else {
                    return;
                };
                if generation.is_current() {
                    super::file_pull::host_on_fetch(
                        &app,
                        &local_identity,
                        &sender_identity,
                        window_id,
                        grant_token,
                        &body,
                    );
                }
            }
            StreamMeta::Cancel { declared } => {
                let Some(body) = read_small_body(reader, declared).await else {
                    return;
                };
                if generation.is_current() {
                    super::file_pull::host_on_cancel(&sender_identity, &body);
                }
            }
            StreamMeta::Revoke { declared, .. } => {
                let Some(body) = read_small_body(reader, declared).await else {
                    return;
                };
                if generation.is_current() {
                    super::file_pull::host_on_revoke(&app, &sender_identity, &body);
                }
            }
            StreamMeta::File {
                operation_id,
                index,
                grant_token,
                declared,
            } => {
                if super::file_pull::wants_file(&sender_identity, &operation_id, index) {
                    super::file_pull::on_pull_file(
                        &app,
                        &sender_identity,
                        operation_id,
                        index,
                        grant_token,
                        declared,
                        reader,
                        generation,
                    )
                    .await;
                    return;
                }
                on_file(
                    &app,
                    &local_identity,
                    &sender_identity,
                    operation_id,
                    index,
                    grant_token,
                    declared,
                    reader,
                    generation,
                )
                .await;
            }
        }
    });
}

// ------------------------------------------------------------------- host side

/// Does sender still hold the active control grant for this shared window?
pub(super) fn sender_holds_grant(
    state: &SessionState,
    local_identity: &str,
    sender: &str,
    window_id: u32,
    grant_token: &str,
) -> bool {
    if state.active_share_frame(window_id).is_none()
        || !state.remote_control_allowed()
        || !state.share_allows_remote_control(window_id)
        || !requester_is_present_in_room(state, sender)
    {
        return false;
    }
    #[cfg(target_os = "windows")]
    let envelope = state
        .active_window_control_envelope(window_id)
        .map(|(kind, instance)| (Some(kind), Some(instance)))
        .unwrap_or((None, None));
    #[cfg(not(target_os = "windows"))]
    let envelope = (None, None);
    let probe = clipboard_key_message(
        local_identity,
        sender,
        window_id,
        now_ms(),
        grant_token,
        envelope.0,
        envelope.1,
        ClipboardShortcut::Paste,
        RemoteControlAction::Down,
    );
    is_authorized_input(&probe)
}

pub(super) fn emit_status(app: &AppHandle, status: FileDropStatus) {
    let _ = app.emit(FILE_DROP_STATUS_EVENT, status);
}

fn host_on_request(
    app: &AppHandle,
    local_identity: &str,
    sender: &str,
    window_id: u32,
    grant_token: String,
    body: &[u8],
) {
    let Some(state) = app.try_state::<SessionState>() else {
        return;
    };
    let state = state.inner();
    let Ok(request) = serde_json::from_slice::<DropRequest>(body) else {
        log::info!("file-transfer: dropped malformed drop request");
        return;
    };
    let operation_id = request.operation_id.clone();
    let refuse = |reason: &'static str| {
        log::info!("file-transfer: refused drop request for window {window_id}: {reason}");
        let app = app.clone();
        let sender = sender.to_string();
        let operation_id = operation_id.clone();
        tauri::async_runtime::spawn(async move {
            let _ = send_answer(&app, &sender, &operation_id, false, Some(reason)).await;
        });
    };
    if let Err(error) = rft::validate_drop_request(&request) {
        if request.operation_id.len() == rft::FILE_TRANSFER_OPERATION_ID_HEX_LENGTH
            && rft::operation_id_is_valid(&request.operation_id)
        {
            refuse(error.code());
        }
        return;
    }
    if !sender_holds_grant(state, local_identity, sender, window_id, &grant_token) {
        refuse("not-authorized");
        return;
    }
    let Some(consent_id) = new_consent_id() else {
        return;
    };
    let now = Instant::now();
    {
        let mut map = pending().lock_unpoisoned();
        map.retain(|_, p| p.deadline > now);
        if map
            .values()
            .any(|p| p.sender == sender && p.peer_operation_id == operation_id)
            || accepted()
                .lock_unpoisoned()
                .contains_key(&(sender.to_string(), operation_id.clone()))
        {
            return;
        }
        if map.values().filter(|p| p.sender == sender).count() >= 3 {
            drop(map);
            refuse("too-many-pending");
            return;
        }
        map.insert(
            consent_id.clone(),
            PendingDrop {
                sender: sender.to_string(),
                peer_operation_id: operation_id.clone(),
                window_id,
                grant_token,
                files: request.files.clone(),
                deadline: now + CONSENT_TIMEOUT,
                kind: PendingKind::Drop,
                destination: DropDestination::Downloads,
            },
        );
    }
    // The folder lookup asks Explorer and may take a second: only for a request
    // that already has its place in the queue, and never on an async worker.
    let app = app.clone();
    let sender = sender.to_string();
    tauri::async_runtime::spawn(async move {
        let lookup = app.clone();
        let point = request.point;
        let destination = tokio::task::spawn_blocking(move || {
            lookup
                .try_state::<SessionState>()
                .map(|state| resolve_destination(state.inner(), window_id, point))
        })
        .await
        .ok()
        .flatten()
        .unwrap_or(DropDestination::Downloads);
        ask_about_drop(&app, &sender, window_id, consent_id, request.files, destination);
    });
}

/// The destination is known: ask the sharer (or approve, in free transfer).
fn ask_about_drop(
    app: &AppHandle,
    sender: &str,
    window_id: u32,
    consent_id: String,
    files: Vec<DropFile>,
    destination: DropDestination,
) {
    let Some(state) = app.try_state::<SessionState>() else {
        return;
    };
    let state = state.inner();
    // Logged by source only.
    log::info!(
        "file-transfer: drop target for window {window_id}: {}",
        destination.source_code()
    );
    let (grant_token, operation_id) = {
        let mut map = pending().lock_unpoisoned();
        // Gone: the controller left or lost control during the lookup.
        let Some(entry) = map.get_mut(&consent_id) else {
            return;
        };
        entry.destination = destination.clone();
        entry.deadline = Instant::now() + CONSENT_TIMEOUT;
        (entry.grant_token.clone(), entry.peer_operation_id.clone())
    };
    let still_granted = state
        .control_channel_snapshot()
        .is_some_and(|(_, me)| sender_holds_grant(state, &me, sender, window_id, &grant_token));
    if !still_granted {
        pending().lock_unpoisoned().remove(&consent_id);
        let app = app.clone();
        let sender = sender.to_string();
        tauri::async_runtime::spawn(async move {
            let _ = send_answer(&app, &sender, &operation_id, false, Some("not-authorized")).await;
        });
        return;
    }
    if skips_question(state, window_id) {
        log::info!(
            "file-transfer: drop request ({} file(s)) for window {window_id}; free transfer is on, not asking",
            files.len()
        );
        approve_without_question(app, consent_id);
        return;
    }
    log::info!(
        "file-transfer: drop request ({} file(s)) for window {window_id}; asking the sharer",
        files.len()
    );
    let payload = ControlConsentRequestedPayload {
        kind: ControlConsentPromptKind::FileDrop,
        window_id,
        controller_id: sender.to_string(),
        controller_name: controller_display_name(state, sender),
        window_title: state.active_share_source_title(window_id),
        timeout_ms: CONSENT_TIMEOUT.as_millis() as u64,
        operation_id: Some(consent_id.clone()),
        files: Some(files),
        destination: destination_display(app, &destination),
    };
    let _ = app.emit("control-consent-requested", payload);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(CONSENT_TIMEOUT).await;
        if pending().lock_unpoisoned().get(&consent_id).is_some() {
            answer_file_drop_inner(&app, &consent_id, false, "consent-timed-out").await;
        }
    });
}

/// Free file transfer (feature 4b): the sharer switched the question off for
/// this one live share. Everything else a request must pass is unchanged.
#[cfg(target_os = "windows")]
pub(super) fn skips_question(state: &SessionState, window_id: u32) -> bool {
    state.share_free_file_transfer(window_id)
}

#[cfg(not(target_os = "windows"))]
pub(super) fn skips_question(_state: &SessionState, _window_id: u32) -> bool {
    false
}

/// Answer a pending request as if the sharer had clicked Allow. Goes through
/// the same path, so the grant and the destination are checked again.
pub(super) fn approve_without_question(app: &AppHandle, consent_id: String) {
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        answer_file_drop_inner(&app, &consent_id, true, "consent-denied").await;
    });
}

/// A fresh consent id: the key of one open question, picked here, never by a peer.
pub(super) fn new_consent_id() -> Option<String> {
    new_operation_id().ok()
}

/// Is free file transfer on for this share? (The sharer's share menu.)
#[tauri::command]
pub fn share_free_file_transfer(state: tauri::State<'_, SessionState>, window_id: u32) -> bool {
    skips_question(state.inner(), window_id)
}

/// How many of the sharer's live shares have free file transfer on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct FreeFileTransferSummary {
    pub shared: usize,
    pub enabled: usize,
}

#[cfg(any(target_os = "windows", test))]
pub(crate) fn summarize_free_file_transfer(
    flags: impl IntoIterator<Item = bool>,
) -> FreeFileTransferSummary {
    flags.into_iter().fold(
        FreeFileTransferSummary {
            shared: 0,
            enabled: 0,
        },
        |sum, on| FreeFileTransferSummary {
            shared: sum.shared + 1,
            enabled: sum.enabled + usize::from(on),
        },
    )
}

#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct FreeFileTransferChanged {
    window_id: u32,
    enabled: bool,
}

/// The one place that changes the mode, whichever control was clicked. The
/// share record holds the state; every sharer-side window is told about it.
/// Returns the resulting value; an unknown share stays off, and so does one
/// that a controller, not the sharer, tried to turn on.
pub(crate) fn apply_free_file_transfer(
    app: &AppHandle,
    state: &SessionState,
    window_id: u32,
    enabled: bool,
) -> bool {
    #[cfg(target_os = "windows")]
    {
        // Only the sharer may switch the questions off. A controller's click on
        // a Petal window is a real click, so refuse right after one.
        if enabled && crate::windows_remote_control::petal_was_just_pressed_remotely() {
            log::info!(
                "file-transfer: free transfer for window {window_id} not turned on: remote input"
            );
            return state.share_free_file_transfer(window_id);
        }
        let Some(previous) = state.set_share_free_file_transfer(window_id, enabled) else {
            return false;
        };
        if previous != enabled {
            log::info!(
                "file-transfer: free transfer for window {window_id} turned {} by the sharer",
                if enabled { "ON" } else { "OFF" }
            );
            let _ = app.emit(
                "share-free-file-transfer-changed",
                FreeFileTransferChanged { window_id, enabled },
            );
            crate::region_window::emit_region_view_options_changed(app, state, window_id);
        }
        enabled
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (app, state, window_id, enabled);
        false
    }
}

/// The sharer turns free file transfer on or off for one live share.
#[tauri::command]
pub fn set_share_free_file_transfer(
    app: AppHandle,
    state: tauri::State<'_, SessionState>,
    window_id: u32,
    enabled: bool,
) -> bool {
    apply_free_file_transfer(&app, state.inner(), window_id, enabled)
}

/// Free file transfer over all of the sharer's live shares, for the control in
/// the meeting window. None where the host has no such mode.
#[tauri::command]
pub fn free_file_transfer_summary(
    state: tauri::State<'_, SessionState>,
) -> Option<FreeFileTransferSummary> {
    #[cfg(target_os = "windows")]
    {
        Some(summarize_free_file_transfer(
            state
                .shared_window_ids()
                .into_iter()
                .map(|id| state.share_free_file_transfer(id)),
        ))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = state;
        None
    }
}

/// Set the mode on every share that is live right now. A share started later
/// still starts with the mode off.
#[tauri::command]
pub fn set_all_shares_free_file_transfer(
    app: AppHandle,
    state: tauri::State<'_, SessionState>,
    enabled: bool,
) -> Option<FreeFileTransferSummary> {
    #[cfg(target_os = "windows")]
    for window_id in state.shared_window_ids() {
        apply_free_file_transfer(&app, state.inner(), window_id, enabled);
    }
    #[cfg(not(target_os = "windows"))]
    let _ = (&app, enabled);
    free_file_transfer_summary(state)
}

async fn send_answer(
    app: &AppHandle,
    target: &str,
    operation_id: &str,
    accepted: bool,
    reason: Option<&str>,
) -> Result<(), String> {
    send_answer_for(app, target, operation_id, accepted, reason, None).await
}

/// `index` limits a pull refusal to one file of the offer.
pub(super) async fn send_answer_for(
    app: &AppHandle,
    target: &str,
    operation_id: &str,
    accepted: bool,
    reason: Option<&str>,
    index: Option<usize>,
) -> Result<(), String> {
    let state = app
        .try_state::<SessionState>()
        .ok_or("session state is not available")?;
    let (connection, _) = state
        .inner()
        .control_channel_snapshot()
        .ok_or("not in a room")?;
    let body = serde_json::to_vec(&DropAnswer {
        operation_id: operation_id.to_string(),
        accepted,
        reason: reason.map(str::to_string),
        index,
        flow: (accepted && index.is_none()).then_some(FLOW_VERSION),
    })
    .map_err(|error| error.to_string())?;
    let mut attributes = HashMap::new();
    attributes.insert("kind".to_string(), KIND_ANSWER.to_string());
    let options = livekit::StreamByteOptions {
        topic: rft::REMOTE_FILE_TRANSFER_TOPIC.to_string(),
        attributes,
        destination_identities: vec![livekit::prelude::ParticipantIdentity(target.to_string())],
        id: None,
        mime_type: Some(JSON_MIME.to_string()),
        name: Some(String::new()),
        total_length: Some(body.len() as u64),
    };
    connection
        .room()
        .local_participant()
        .send_bytes(body, options)
        .await
        .map(|_| ())
        .map_err(|error| format!("publish file-drop answer: {error}"))
}

/// Where the viewer's drop point lands on this host (Windows: the Explorer
/// folder or Desktop under it); everywhere else, and without a point, the
/// Downloads/Petal default.
#[cfg(target_os = "windows")]
fn resolve_destination(
    state: &SessionState,
    window_id: u32,
    point: Option<DropPoint>,
) -> DropDestination {
    match point {
        Some(point) => crate::windows_drop_target::resolve_drop_destination(
            window_id,
            point,
            state.active_share_frame(window_id),
        ),
        None => DropDestination::Downloads,
    }
}

#[cfg(not(target_os = "windows"))]
fn resolve_destination(
    _state: &SessionState,
    _window_id: u32,
    _point: Option<DropPoint>,
) -> DropDestination {
    DropDestination::Downloads
}

/// Text for the sharer's own consent prompt (local UI only, never logged or
/// sent to the viewer).
fn destination_display(app: &AppHandle, destination: &DropDestination) -> Option<String> {
    match destination {
        DropDestination::Folder { path, .. } => Some(path.display().to_string()),
        DropDestination::Downloads => app
            .path()
            .download_dir()
            .ok()
            .map(|dir| dir.join("Petal").display().to_string()),
    }
}

fn downloads_petal_dir(app: &AppHandle) -> Option<PathBuf> {
    let dir = app.path().download_dir().ok()?.join("Petal");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

pub(super) async fn answer_file_drop_inner(
    app: &AppHandle,
    consent_id: &str,
    approve: bool,
    deny_reason: &'static str,
) -> bool {
    let Some(request) = pending().lock_unpoisoned().remove(consent_id) else {
        return false;
    };
    // From here on the batch is named by the controller's own id.
    let operation_id = request.peer_operation_id.as_str();
    let status = |status: &'static str, reason: Option<&'static str>| FileDropStatus {
        role: "host",
        window_id: request.window_id,
        peer_identity: request.sender.clone(),
        operation_id: operation_id.to_string(),
        status,
        file_count: request.files.len(),
        reason,
        total_count: None,
    };
    if matches!(request.kind, PendingKind::Pull) {
        return super::file_pull::host_answer(
            app,
            operation_id,
            request.sender,
            request.window_id,
            request.grant_token,
            approve,
            deny_reason,
        )
        .await;
    }
    if !approve {
        log::info!(
            "file-transfer: drop request for window {} denied ({deny_reason})",
            request.window_id
        );
        let _ = send_answer(app, &request.sender, operation_id, false, Some(deny_reason)).await;
        emit_status(app, status("denied", Some(deny_reason)));
        return true;
    }
    let Some(state) = app.try_state::<SessionState>() else {
        return false;
    };
    let Some((_, local_identity)) = state.inner().control_channel_snapshot() else {
        return false;
    };
    if !sender_holds_grant(
        state.inner(),
        &local_identity,
        &request.sender,
        request.window_id,
        &request.grant_token,
    ) {
        let _ = send_answer(
            app,
            &request.sender,
            operation_id,
            false,
            Some("not-authorized"),
        )
        .await;
        emit_status(app, status("failed", Some("not-authorized")));
        return false;
    }
    // The folder the sharer was shown. If it vanished meanwhile, refuse: a
    // silent switch to Downloads would contradict what they approved.
    let dest_dir = match &request.destination {
        DropDestination::Downloads => downloads_petal_dir(app),
        DropDestination::Folder { path, .. } => {
            rft::directory_is_usable(path).then(|| path.clone())
        }
    };
    let Some(dest_dir) = dest_dir else {
        let _ = send_answer(
            app,
            &request.sender,
            operation_id,
            false,
            Some("no-destination"),
        )
        .await;
        emit_status(app, status("failed", Some("no-destination")));
        return false;
    };
    let count = request.files.len();
    accepted().lock_unpoisoned().insert(
        (request.sender.clone(), operation_id.to_string()),
        AcceptedDrop {
            sender: request.sender.clone(),
            window_id: request.window_id,
            grant_token: request.grant_token.clone(),
            progress: vec![None; count],
            files: request.files.clone(),
            saved: 0,
            dest_dir,
            last_progress: Instant::now(),
        },
    );
    log::info!(
        "file-transfer: drop request for window {} approved ({count} file(s))",
        request.window_id
    );
    let _ = send_answer(app, &request.sender, operation_id, true, None).await;
    emit_status(app, status("receiving", None));
    true
}

/// Claim slot `index` of an accepted batch for one incoming stream.
fn claim_file(
    operation_id: &str,
    sender: &str,
    index: usize,
    grant_token: &str,
    declared: u64,
) -> Result<(u32, DropFile, PathBuf), FileTransferError> {
    claim_file_at(operation_id, sender, index, grant_token, declared, Instant::now())
}

fn claim_file_at(
    operation_id: &str,
    sender: &str,
    index: usize,
    grant_token: &str,
    declared: u64,
    now: Instant,
) -> Result<(u32, DropFile, PathBuf), FileTransferError> {
    claim_in(
        &mut accepted().lock_unpoisoned(),
        operation_id,
        sender,
        index,
        grant_token,
        declared,
        now,
    )
}

fn claim_in(
    map: &mut HashMap<AcceptedKey, AcceptedDrop>,
    operation_id: &str,
    sender: &str,
    index: usize,
    grant_token: &str,
    declared: u64,
    now: Instant,
) -> Result<(u32, DropFile, PathBuf), FileTransferError> {
    map.retain(|_, a| a.is_live(now));
    let batch = map
        .get_mut(&(sender.to_string(), operation_id.to_string()))
        .ok_or(FileTransferError::UnknownFile)?;
    if batch.sender != sender || batch.grant_token != grant_token {
        return Err(FileTransferError::UnknownFile);
    }
    let file = batch
        .files
        .get(index)
        .ok_or(FileTransferError::UnknownFile)?
        .clone();
    if batch.progress[index].is_some() {
        return Err(FileTransferError::UnknownFile);
    }
    if file.size != declared {
        return Err(FileTransferError::SizeMismatch);
    }
    batch.progress[index] = Some(false);
    batch.last_progress = now;
    Ok((batch.window_id, file, batch.dest_dir.clone()))
}

/// Mark slot done; returns (saved, total, finished) for the batch.
fn finish_file(
    sender: &str,
    operation_id: &str,
    index: usize,
    saved: bool,
) -> Option<(usize, usize, bool)> {
    let key = (sender.to_string(), operation_id.to_string());
    let mut map = accepted().lock_unpoisoned();
    let batch = map.get_mut(&key)?;
    batch.progress[index] = Some(true);
    batch.last_progress = Instant::now();
    if saved {
        batch.saved += 1;
    }
    let done = batch.progress.iter().all(|p| *p == Some(true));
    let result = (batch.saved, batch.files.len(), done);
    if done {
        map.remove(&key);
    }
    Some(result)
}

/// Move the finished temp file to a free name without ever overwriting.
fn place_without_overwrite(
    temp: &std::path::Path,
    dir: &std::path::Path,
    name: &str,
) -> Result<PathBuf, FileTransferError> {
    for _ in 0..8 {
        let dest = rft::unique_destination(dir, name, |p| p.exists())?;
        match std::fs::hard_link(temp, &dest) {
            Ok(()) => {
                let _ = std::fs::remove_file(temp);
                return Ok(dest);
            }
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                // No hard links (e.g. FAT): exclusive create + copy.
                let mut out = match std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&dest)
                {
                    Ok(out) => out,
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(_) => return Err(FileTransferError::NoFreeName),
                };
                let copied = std::fs::File::open(temp)
                    .and_then(|mut input| std::io::copy(&mut input, &mut out));
                if copied.is_err() {
                    drop(out);
                    let _ = std::fs::remove_file(&dest);
                    return Err(FileTransferError::NoFreeName);
                }
                let _ = std::fs::remove_file(temp);
                return Ok(dest);
            }
        }
    }
    Err(FileTransferError::NoFreeName)
}

#[allow(clippy::too_many_arguments)]
async fn on_file(
    app: &AppHandle,
    local_identity: &str,
    sender: &str,
    operation_id: String,
    index: usize,
    grant_token: String,
    declared: u64,
    mut reader: livekit::ByteStreamReader,
    generation: RoomGeneration,
) {
    let (window_id, file, dest_dir) =
        match claim_file(&operation_id, sender, index, &grant_token, declared) {
            Ok(claimed) => claimed,
            Err(error) => {
                log::info!(
                    "file-transfer: dropped incoming file stream: {}",
                    error.code()
                );
                send_result(app, sender, &operation_id, index, Err(error.code()));
                return;
            }
        };
    let Some(state) = app.try_state::<SessionState>() else {
        return;
    };
    // Receiving a drop (host): the sender must still hold the grant.
    let still_valid = sender_holds_grant(
        state.inner(),
        local_identity,
        sender,
        window_id,
        &grant_token,
    );
    if !generation.is_current() || !still_valid {
        let _ = finish_file(sender, &operation_id, index, false);
        log::info!("file-transfer: dropped incoming file stream: not-authorized");
        send_result(app, sender, &operation_id, index, Err("not-authorized"));
        return;
    }
    let temp = dest_dir.join(format!(".petal-incoming-{operation_id}-{index}.part"));
    let result: Result<(), FileTransferError> = async {
        let mut out = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)
            .await
            .map_err(|_| FileTransferError::WriteFailed)?;
        let mut accounting = IncomingFile::new(declared);
        let mut last_touch = Instant::now();
        let mut last_grant_check = Instant::now();
        let mut written: u64 = 0;
        let mut acked: u64 = 0;
        loop {
            if last_touch.elapsed() >= Duration::from_secs(1) {
                last_touch = Instant::now();
                touch_batch(sender, &operation_id, last_touch);
            }
            // Revoking control (or the sender leaving) stops a file in
            // flight, not only the next one.
            if last_grant_check.elapsed() >= GRANT_RECHECK {
                last_grant_check = Instant::now();
                if !sender_holds_grant(
                    state.inner(),
                    local_identity,
                    sender,
                    window_id,
                    &grant_token,
                ) {
                    return Err(FileTransferError::NotAuthorized);
                }
            }
            let next = tokio::time::timeout(CHUNK_IDLE_TIMEOUT, reader.next())
                .await
                .map_err(|_| FileTransferError::SizeMismatch)?;
            let Some(chunk) = next else { break };
            let chunk = chunk.map_err(|_| FileTransferError::SizeMismatch)?;
            accounting.accept_chunk(chunk.len())?;
            out.write_all(&chunk)
                .await
                .map_err(|_| FileTransferError::WriteFailed)?;
            written += chunk.len() as u64;
            if written - acked >= FLOW_ACK_EVERY || written == declared {
                acked = written;
                send_ack(app, sender, &operation_id, index, written);
            }
        }
        accounting.finish()?;
        out.flush()
            .await
            .map_err(|_| FileTransferError::WriteFailed)?;
        Ok(())
    }
    .await;
    let ready = result.and_then(|()| {
        if !generation.is_current() {
            return Err(FileTransferError::UnknownFile);
        }
        if !sender_holds_grant(state.inner(), local_identity, sender, window_id, &grant_token) {
            return Err(FileTransferError::NotAuthorized);
        }
        Ok(())
    });
    let placed = match ready {
        Ok(()) => {
            // Without hard links (FAT, some shares) this copies the whole file.
            let (temp, dir, name) = (temp.clone(), dest_dir.clone(), file.name.clone());
            tokio::task::spawn_blocking(move || place_without_overwrite(&temp, &dir, &name))
                .await
                .unwrap_or(Err(FileTransferError::WriteFailed))
        }
        Err(error) => Err(error),
    };
    let _ = std::fs::remove_file(&temp);
    let saved = placed.is_ok();
    if let Err(error) = &placed {
        log::info!(
            "file-transfer: incoming file {index} of a batch failed: {}",
            error.code()
        );
    }
    send_result(
        app,
        sender,
        &operation_id,
        index,
        placed.as_ref().map(|_| ()).map_err(|error| error.code()),
    );
    if let Some((saved_count, total, done)) = finish_file(sender, &operation_id, index, saved) {
        if done {
            log::info!("file-transfer: batch for window {window_id} finished, {saved_count}/{total} file(s) saved");
            emit_status(
                app,
                FileDropStatus {
                    role: "host",
                    window_id,
                    peer_identity: sender.to_string(),
                    operation_id: operation_id.clone(),
                    status: if saved_count == total {
                        "saved"
                    } else {
                        "partial"
                    },
                    file_count: saved_count,
                    reason: None,
                    total_count: None,
                },
            );
        }
    }
}

/// Sender side of flow control: bytes of one outgoing file the receiver has
/// acknowledged. Keyed by (receiver identity, batch id, index), so only the
/// receiver itself can move its window.
struct FlowState {
    acked: std::sync::atomic::AtomicU64,
    /// How many acks came, also those that moved nothing (a paused paste).
    heard: std::sync::atomic::AtomicU64,
    notify: tokio::sync::Notify,
}

type FlowKey = (String, String, usize);

fn flows() -> &'static Mutex<HashMap<FlowKey, std::sync::Arc<FlowState>>> {
    static M: OnceLock<Mutex<HashMap<FlowKey, std::sync::Arc<FlowState>>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// An `ack` arrived: move that file's window (never backwards).
fn on_ack(sender: &str, body: &[u8]) {
    let Ok(ack) = serde_json::from_slice::<AckBody>(body) else {
        return;
    };
    let key = (sender.to_string(), ack.operation_id, ack.index);
    if let Some(flow) = flows().lock_unpoisoned().get(&key) {
        flow.acked
            .fetch_max(ack.received, std::sync::atomic::Ordering::Relaxed);
        flow.heard
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        flow.notify.notify_one();
    }
}

/// How long a sender with a full window waits for a silent receiver. Any ack
/// counts as a sign of life, also one that repeats the last position.
struct StallClock {
    since: Instant,
    heard: u64,
}

impl StallClock {
    fn new(heard: u64, now: Instant) -> Self {
        Self { since: now, heard }
    }

    fn stalled(&mut self, heard: u64, now: Instant) -> bool {
        if heard != self.heard {
            *self = Self::new(heard, now);
        }
        now.saturating_duration_since(self.since) >= FLOW_STALL_TIMEOUT
    }
}

/// Receiver side: tell the sender how much of file `index` we consumed.
pub(super) fn send_ack(app: &AppHandle, target: &str, operation_id: &str, index: usize, received: u64) {
    let Ok(body) = serde_json::to_vec(&AckBody {
        operation_id: operation_id.to_string(),
        index,
        received,
    }) else {
        return;
    };
    let app = app.clone();
    let target = target.to_string();
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<SessionState>() else {
            return;
        };
        let Some((connection, _)) = state.inner().control_channel_snapshot() else {
            return;
        };
        let mut attributes = HashMap::new();
        attributes.insert("kind".to_string(), KIND_ACK.to_string());
        let options = livekit::StreamByteOptions {
            topic: rft::REMOTE_FILE_TRANSFER_TOPIC.to_string(),
            attributes,
            destination_identities: vec![livekit::prelude::ParticipantIdentity(target)],
            id: None,
            mime_type: Some(JSON_MIME.to_string()),
            name: Some(String::new()),
            total_length: Some(body.len() as u64),
        };
        let _ = connection
            .room()
            .local_participant()
            .send_bytes(body, options)
            .await;
    });
}

/// Should the sender wait before writing more? (pure; `sent` and `acked`
/// in bytes of one file).
pub(crate) fn flow_must_wait(sent: u64, acked: u64) -> bool {
    sent.saturating_sub(acked) >= FLOW_WINDOW
}

/// Tell the viewer what became of file `index` (fire and forget).
fn send_result(
    app: &AppHandle,
    target: &str,
    operation_id: &str,
    index: usize,
    outcome: Result<(), &'static str>,
) {
    let Ok(body) = serde_json::to_vec(&FileResult {
        operation_id: operation_id.to_string(),
        index,
        saved: outcome.is_ok(),
        reason: outcome.err().map(str::to_string),
    }) else {
        return;
    };
    let app = app.clone();
    let target = target.to_string();
    tauri::async_runtime::spawn(async move {
        let Some(state) = app.try_state::<SessionState>() else {
            return;
        };
        let Some((connection, _)) = state.inner().control_channel_snapshot() else {
            return;
        };
        let mut attributes = HashMap::new();
        attributes.insert("kind".to_string(), KIND_RESULT.to_string());
        let options = livekit::StreamByteOptions {
            topic: rft::REMOTE_FILE_TRANSFER_TOPIC.to_string(),
            attributes,
            destination_identities: vec![livekit::prelude::ParticipantIdentity(target)],
            id: None,
            mime_type: Some(JSON_MIME.to_string()),
            name: Some(String::new()),
            total_length: Some(body.len() as u64),
        };
        let _ = connection
            .room()
            .local_participant()
            .send_bytes(body, options)
            .await;
    });
}

/// Viewer: the host reports one file of a drop we sent.
fn viewer_on_result(app: &AppHandle, sender: &str, body: &[u8]) {
    let Ok(result) = serde_json::from_slice::<FileResult>(body) else {
        return;
    };
    record_result(app, Some(sender), result);
}

/// One file's outcome, from the host (`sender`) or our own failed send (None).
fn record_result(app: &AppHandle, sender: Option<&str>, result: FileResult) {
    let outcome = if result.saved {
        Ok(())
    } else {
        Err(known_reason(result.reason.as_deref()))
    };
    let now = Instant::now();
    let (finished, batch_info) = {
        let mut map = sent_drops().lock_unpoisoned();
        let Some(batch) = map.get_mut(&result.operation_id) else {
            return;
        };
        if sender.is_some_and(|sender| batch.target != sender) {
            return;
        }
        batch.last_progress = now;
        let finished = note_result(batch, result.index, outcome);
        let info = (batch.role, batch.window_id, batch.target.clone());
        if finished.is_some() {
            map.remove(&result.operation_id);
        }
        (finished, info)
    };
    let Some((saved, total, failure)) = finished else {
        return;
    };
    let (role, window_id, target) = batch_info;
    log::info!("file-transfer: host saved {saved}/{total} file(s) of a drop for window {window_id}");
    emit_status(
        app,
        FileDropStatus {
            role,
            window_id,
            peer_identity: target,
            operation_id: result.operation_id,
            status: if saved == total { "saved" } else { "partial" },
            file_count: saved,
            reason: failure,
            total_count: Some(total),
        },
    );
}

/// Sharer answers the one prompt for a whole drop request.
#[tauri::command]
pub async fn remote_control_answer_file_drop(
    app: AppHandle,
    operation_id: String,
    approve: bool,
) -> bool {
    answer_file_drop_inner(&app, &operation_id, approve, "consent-denied").await
}

// ----------------------------------------------------------------- viewer side

/// Local files dropped on the control overlay of a remote window. Builds the
/// manifest (plain files only), asks the host once and returns the
/// operation id; the bytes follow only after the host's approval.
#[tauri::command]
pub async fn remote_file_drop_send(
    app: AppHandle,
    window_id: u32,
    owner_identity: Option<String>,
    grant_token: Option<String>,
    paths: Vec<String>,
    x: Option<f64>,
    y: Option<f64>,
) -> Result<String, String> {
    let (connection, _controller_id, target) =
        viewer_channel(&app, window_id, owner_identity.as_deref())?;
    let grant_token = grant_token
        .filter(|token| !token.is_empty())
        .ok_or_else(|| "remote-control grant is not active".to_string())?;
    let mut files = Vec::with_capacity(paths.len());
    let mut local = Vec::with_capacity(paths.len());
    let mut sizes = Vec::with_capacity(paths.len());
    for raw in paths {
        let path = PathBuf::from(raw);
        let meta = tokio::fs::metadata(&path)
            .await
            .map_err(|_| "unreadable".to_string())?;
        if !meta.is_file() {
            return Err("not-a-file".to_string());
        }
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "name-not-unicode".to_string())?
            .to_string();
        files.push(DropFile {
            name,
            size: meta.len(),
        });
        sizes.push(meta.len());
        local.push(path);
    }
    let operation_id = new_operation_id()?;
    let point = match (x, y) {
        (Some(x), Some(y)) if x.is_finite() && y.is_finite() => Some(DropPoint {
            x: x.clamp(0.0, 1.0),
            y: y.clamp(0.0, 1.0),
        }),
        _ => None,
    };
    let request = DropRequest {
        operation_id: operation_id.clone(),
        files,
        point,
    };
    rft::validate_drop_request(&request).map_err(|error| error.code().to_string())?;
    let body = serde_json::to_vec(&request).map_err(|error| error.to_string())?;
    if body.len() > MAX_CONTROL_BODY_BYTES {
        return Err(FileTransferError::TooManyFiles.code().to_string());
    }
    {
        let mut map = outgoing().lock_unpoisoned();
        let now = Instant::now();
        map.retain(|_, o| now.duration_since(o.created) < OUTGOING_TTL);
        map.insert(
            operation_id.clone(),
            OutgoingDrop {
                role: "viewer",
                target: target.clone(),
                window_id,
                grant_token: grant_token.clone(),
                paths: local,
                sizes,
                created: now,
            },
        );
    }
    let mut attributes = HashMap::new();
    attributes.insert("kind".to_string(), KIND_REQUEST.to_string());
    attributes.insert("windowId".to_string(), window_id.to_string());
    attributes.insert("grantToken".to_string(), grant_token);
    let options = livekit::StreamByteOptions {
        topic: rft::REMOTE_FILE_TRANSFER_TOPIC.to_string(),
        attributes,
        destination_identities: vec![livekit::prelude::ParticipantIdentity(target.clone())],
        id: None,
        mime_type: Some(JSON_MIME.to_string()),
        name: Some(String::new()),
        total_length: Some(body.len() as u64),
    };
    if let Err(error) = connection
        .room()
        .local_participant()
        .send_bytes(body, options)
        .await
    {
        outgoing().lock_unpoisoned().remove(&operation_id);
        return Err(format!("publish file-drop request: {error}"));
    }
    log::info!(
        "file-transfer: drop request ({} file(s)) sent for window {window_id}",
        request.files.len()
    );
    emit_status(
        &app,
        FileDropStatus {
            role: "viewer",
            window_id,
            peer_identity: target,
            operation_id: operation_id.clone(),
            status: "awaitingConsent",
            file_count: request.files.len(),
            reason: None,
            total_count: None,
        },
    );
    expire_unanswered(app, operation_id.clone());
    Ok(operation_id)
}

/// A host that never answers (an older Petal, or one that left) must not leave
/// "Asking to send" on the viewer's screen for good.
fn expire_unanswered(app: AppHandle, operation_id: String) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(CONSENT_TIMEOUT + ANSWER_GRACE).await;
        let Some(batch) = outgoing().lock_unpoisoned().remove(&operation_id) else {
            return;
        };
        log::info!(
            "file-transfer: no answer to a drop request for window {}",
            batch.window_id
        );
        emit_status(
            &app,
            FileDropStatus {
                role: batch.role,
                window_id: batch.window_id,
                peer_identity: batch.target,
                operation_id,
                status: "denied",
                file_count: batch.paths.len(),
                reason: Some("consent-timed-out"),
                total_count: None,
            },
        );
    });
}

/// Reason codes a host may send back; anything else is shown as "failed".
pub(super) fn known_reason(reason: Option<&str>) -> &'static str {
    match reason {
        Some("consent-denied") => "consent-denied",
        Some("consent-timed-out") => "consent-timed-out",
        Some("not-authorized") => "not-authorized",
        Some("no-destination") => "no-destination",
        Some("too-many-pending") => "too-many-pending",
        Some("offer-expired") => "offer-expired",
        Some("unknown-file") => "unknown-file",
        Some("unreadable") => "unreadable",
        Some("size-mismatch") => "size-mismatch",
        Some("write-failed") => "write-failed",
        Some("no-free-name") => "no-free-name",
        Some("timed-out") => "timed-out",
        Some("file-too-large") => "file-too-large",
        Some("request-too-large") => "request-too-large",
        Some("too-many-files") => "too-many-files",
        Some("duplicate-name") => "duplicate-name",
        Some("not-a-file") => "not-a-file",
        Some("cancelled") => "cancelled",
        Some("busy") => "busy",
        Some(code) if code.starts_with("name-") => "bad-name",
        _ => "refused",
    }
}

fn viewer_on_answer(app: &AppHandle, sender: &str, body: &[u8]) {
    let Ok(answer) = serde_json::from_slice::<DropAnswer>(body) else {
        return;
    };
    // A refusal of a pull (lazy file clipboard) is the pull module's.
    if super::file_pull::controller_on_answer(app, sender, &answer) {
        return;
    }
    let Some(batch) = ({
        let mut map = outgoing().lock_unpoisoned();
        match map.get(&answer.operation_id) {
            Some(o) if o.target == sender => map.remove(&answer.operation_id),
            _ => None,
        }
    }) else {
        return;
    };
    let status =
        |status: &'static str, reason: Option<&'static str>, count: usize| FileDropStatus {
            role: batch.role,
            window_id: batch.window_id,
            peer_identity: batch.target.clone(),
            operation_id: answer.operation_id.clone(),
            status,
            file_count: count,
            reason,
            total_count: None,
        };
    if !answer.accepted {
        log::info!(
            "file-transfer: drop request for window {} refused",
            batch.window_id
        );
        emit_status(
            app,
            status(
                "denied",
                Some(known_reason(answer.reason.as_deref())),
                batch.paths.len(),
            ),
        );
        return;
    }
    emit_status(app, status("sending", None, batch.paths.len()));
    let flow = answer.flow == Some(FLOW_VERSION);
    let mut sent_map = sent_drops().lock_unpoisoned();
    let now = Instant::now();
    sent_map.retain(|_, b| now.duration_since(b.last_progress) < SENT_TTL);
    sent_map.insert(
        answer.operation_id.clone(),
        SentDrop {
            role: batch.role,
            target: batch.target.clone(),
            window_id: batch.window_id,
            results: vec![None; batch.paths.len()],
            last_progress: now,
        },
    );
    drop(sent_map);
    let app = app.clone();
    let operation_id = answer.operation_id.clone();
    tauri::async_runtime::spawn(async move {
        let mut sent = 0usize;
        let mut failure = None;
        for (index, (path, size)) in batch.paths.iter().zip(&batch.sizes).enumerate() {
            match send_one_file(&app, &batch, &operation_id, index, path, *size, flow).await {
                Ok(()) => sent += 1,
                Err(reason) => {
                    log::info!("file-transfer: sending file {index} of a batch failed: {reason}");
                    failure = Some(reason);
                    // A file the host already refused has its result; one that
                    // never left gets ours, so the batch can still finish.
                    if sent_file_failed(&operation_id, index).is_none() {
                        record_result(
                            &app,
                            None,
                            FileResult {
                                operation_id: operation_id.clone(),
                                index,
                                saved: false,
                                reason: Some(reason.to_string()),
                            },
                        );
                    }
                }
            }
        }
        let total = batch.paths.len();
        log::info!(
            "file-transfer: batch for window {} sent, {sent}/{total} file(s)",
            batch.window_id
        );
        // The host's results tell the real outcome; "sent" only bridges the
        // wait (and stays for an older host that sends no results).
        if !sent_drops().lock_unpoisoned().contains_key(&operation_id) {
            return;
        }
        emit_status(
            &app,
            FileDropStatus {
                role: batch.role,
                window_id: batch.window_id,
                peer_identity: batch.target.clone(),
                operation_id,
                status: if sent == total { "sent" } else { "partial" },
                file_count: sent,
                reason: failure,
                total_count: None,
            },
        );
    });
}

async fn send_one_file(
    app: &AppHandle,
    batch: &OutgoingDrop,
    operation_id: &str,
    index: usize,
    path: &std::path::Path,
    size: u64,
    flow: bool,
) -> Result<(), &'static str> {
    send_file_stream(
        app,
        &batch.target,
        &batch.grant_token,
        operation_id,
        index,
        path,
        size,
        &|| sent_file_failed(operation_id, index),
        flow,
    )
    .await
}

/// Stream one local file to `target` as a `file` stream, exactly `size`
/// bytes, throttled so input is never stuck behind it.
pub(super) async fn send_file_stream(
    app: &AppHandle,
    target: &str,
    grant_token: &str,
    operation_id: &str,
    index: usize,
    path: &std::path::Path,
    size: u64,
    should_stop: &(dyn Fn() -> Option<&'static str> + Send + Sync),
    flow: bool,
) -> Result<(), &'static str> {
    // With a receiver that acknowledges, never get more than FLOW_WINDOW ahead
    // of it; an older receiver gets the old fixed pace only.
    let flow_key = (target.to_string(), operation_id.to_string(), index);
    let flow_state = flow.then(|| {
        let state = std::sync::Arc::new(FlowState {
            acked: std::sync::atomic::AtomicU64::new(0),
            heard: std::sync::atomic::AtomicU64::new(0),
            notify: tokio::sync::Notify::new(),
        });
        flows()
            .lock_unpoisoned()
            .insert(flow_key.clone(), state.clone());
        state
    });
    let result = send_file_stream_inner(
        app,
        target,
        grant_token,
        operation_id,
        index,
        path,
        size,
        should_stop,
        flow_state.as_deref(),
    )
    .await;
    if flow_state.is_some() {
        flows().lock_unpoisoned().remove(&flow_key);
    }
    result
}

#[allow(clippy::too_many_arguments)]
async fn send_file_stream_inner(
    app: &AppHandle,
    target: &str,
    grant_token: &str,
    operation_id: &str,
    index: usize,
    path: &std::path::Path,
    size: u64,
    should_stop: &(dyn Fn() -> Option<&'static str> + Send + Sync),
    flow: Option<&FlowState>,
) -> Result<(), &'static str> {
    let state = app.try_state::<SessionState>().ok_or("no-session")?;
    let (connection, _) = state
        .inner()
        .control_channel_snapshot()
        .ok_or("not-in-room")?;
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|_| "unreadable")?;
    if file.metadata().await.map_err(|_| "unreadable")?.len() != size {
        return Err("size-mismatch");
    }
    let mut attributes = HashMap::new();
    attributes.insert("kind".to_string(), KIND_FILE.to_string());
    attributes.insert("operationId".to_string(), operation_id.to_string());
    attributes.insert("index".to_string(), index.to_string());
    attributes.insert("grantToken".to_string(), grant_token.to_string());
    let options = livekit::StreamByteOptions {
        topic: rft::REMOTE_FILE_TRANSFER_TOPIC.to_string(),
        attributes,
        destination_identities: vec![livekit::prelude::ParticipantIdentity(target.to_string())],
        id: None,
        mime_type: Some(FILE_MIME.to_string()),
        name: Some(String::new()),
        total_length: Some(size),
    };
    let writer = connection
        .room()
        .local_participant()
        .stream_bytes(options)
        .await
        .map_err(|_| "stream-open-failed")?;
    let mut buffer = vec![0u8; CHUNK_BYTES];
    let mut remaining = size;
    let mut last_check = Instant::now();
    while remaining > 0 {
        if let Some(flow) = flow {
            let sent = size - remaining;
            let heard = || flow.heard.load(std::sync::atomic::Ordering::Relaxed);
            let mut clock = StallClock::new(heard(), Instant::now());
            while flow_must_wait(sent, flow.acked.load(std::sync::atomic::Ordering::Relaxed)) {
                if clock.stalled(heard(), Instant::now()) {
                    let _ = writer.close_with_reason("timed-out").await;
                    return Err("timed-out");
                }
                if let Some(reason) = should_stop() {
                    let _ = writer.close_with_reason(reason).await;
                    return Err(reason);
                }
                let _ = tokio::time::timeout(GRANT_RECHECK, flow.notify.notified()).await;
            }
        }
        if last_check.elapsed() >= GRANT_RECHECK {
            last_check = Instant::now();
            if let Some(reason) = should_stop() {
                let _ = writer.close_with_reason(reason).await;
                return Err(reason);
            }
        }
        let want = usize::try_from(remaining.min(CHUNK_BYTES as u64)).unwrap_or(CHUNK_BYTES);
        let read = file
            .read(&mut buffer[..want])
            .await
            .map_err(|_| "unreadable")?;
        if read == 0 {
            let _ = writer.close_with_reason("size-mismatch").await;
            return Err("size-mismatch");
        }
        writer
            .write(&buffer[..read])
            .await
            .map_err(|_| "stream-write-failed")?;
        remaining -= read as u64;
        tokio::time::sleep(CHUNK_PAUSE).await;
    }
    writer.close().await.map_err(|_| "stream-close-failed")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_transfer_summary_counts_live_shares() {
        let sum = |flags: &[bool]| {
            let s = summarize_free_file_transfer(flags.iter().copied());
            (s.shared, s.enabled)
        };
        assert_eq!(sum(&[]), (0, 0));
        assert_eq!(sum(&[false, true, false]), (3, 1));
    }

    const OP: &str = "0123456789abcdef0123456789abcdef";

    fn info(
        kind: &str,
        mime: &str,
        total: Option<u64>,
        extra: &[(&str, &str)],
    ) -> livekit::ByteStreamInfo {
        let mut attributes = HashMap::new();
        attributes.insert("kind".to_string(), kind.to_string());
        for (k, v) in extra {
            attributes.insert((*k).to_string(), (*v).to_string());
        }
        livekit::ByteStreamInfo {
            id: "s".into(),
            topic: rft::REMOTE_FILE_TRANSFER_TOPIC.into(),
            timestamp: chrono::Utc::now(),
            total_length: total,
            attributes,
            mime_type: mime.into(),
            name: String::new(),
            encryption_type: Default::default(),
        }
    }

    #[test]
    fn stream_headers_are_parsed_strictly() {
        let req = info(
            KIND_REQUEST,
            JSON_MIME,
            Some(10),
            &[("windowId", "7"), ("grantToken", "t")],
        );
        assert_eq!(
            stream_meta(&req),
            Some(StreamMeta::Request {
                window_id: 7,
                grant_token: "t".into(),
                declared: 10
            })
        );
        let file = info(
            KIND_FILE,
            FILE_MIME,
            Some(5),
            &[("operationId", OP), ("index", "2"), ("grantToken", "t")],
        );
        assert_eq!(
            stream_meta(&file),
            Some(StreamMeta::File {
                operation_id: OP.into(),
                index: 2,
                grant_token: "t".into(),
                declared: 5
            })
        );
        assert_eq!(
            stream_meta(&info(KIND_ANSWER, JSON_MIME, Some(3), &[])),
            Some(StreamMeta::Answer { declared: 3 })
        );
        let offer = info(
            KIND_OFFER,
            JSON_MIME,
            Some(9),
            &[("windowId", "4"), ("grantToken", "t")],
        );
        assert_eq!(
            stream_meta(&offer),
            Some(StreamMeta::Offer {
                window_id: 4,
                grant_token: "t".into(),
                declared: 9
            })
        );
        assert_eq!(
            stream_meta(&info(KIND_OFFER, JSON_MIME, Some(9), &[("windowId", "4")])),
            None
        );
        let fetch = info(
            KIND_FETCH,
            JSON_MIME,
            Some(60),
            &[("windowId", "4"), ("grantToken", "t")],
        );
        assert_eq!(
            stream_meta(&fetch),
            Some(StreamMeta::Fetch {
                window_id: 4,
                grant_token: "t".into(),
                declared: 60
            })
        );
        let revoke = info(
            KIND_REVOKE,
            JSON_MIME,
            Some(50),
            &[("windowId", "4"), ("grantToken", "t")],
        );
        assert_eq!(
            stream_meta(&revoke),
            Some(StreamMeta::Revoke {
                window_id: 4,
                grant_token: "t".into(),
                declared: 50
            })
        );
        // fetch/revoke carry no file bytes: JSON only, no extra attributes
        assert_eq!(
            stream_meta(&info(
                KIND_FETCH,
                FILE_MIME,
                Some(60),
                &[("windowId", "4"), ("grantToken", "t")]
            )),
            None
        );
        assert_eq!(
            stream_meta(&info(
                KIND_REVOKE,
                JSON_MIME,
                Some(50),
                &[("windowId", "4"), ("grantToken", "t"), ("index", "1")]
            )),
            None
        );
        // wrong mime, missing/extra attributes, empty token, oversize, unknown kind
        assert_eq!(
            stream_meta(&info(
                KIND_REQUEST,
                FILE_MIME,
                Some(10),
                &[("windowId", "7"), ("grantToken", "t")]
            )),
            None
        );
        assert_eq!(
            stream_meta(&info(
                KIND_REQUEST,
                JSON_MIME,
                Some(10),
                &[("windowId", "7"), ("grantToken", "")]
            )),
            None
        );
        assert_eq!(
            stream_meta(&info(
                KIND_REQUEST,
                JSON_MIME,
                Some(10),
                &[("windowId", "7")]
            )),
            None
        );
        assert_eq!(
            stream_meta(&info(
                KIND_REQUEST,
                JSON_MIME,
                Some(MAX_CONTROL_BODY_BYTES as u64 + 1),
                &[("windowId", "7"), ("grantToken", "t")]
            )),
            None
        );
        assert_eq!(
            stream_meta(&info(
                KIND_REQUEST,
                JSON_MIME,
                None,
                &[("windowId", "7"), ("grantToken", "t")]
            )),
            None
        );
        assert_eq!(
            stream_meta(&info(
                KIND_FILE,
                FILE_MIME,
                Some(rft::MAX_FILE_BYTES + 1),
                &[("operationId", OP), ("index", "0"), ("grantToken", "t")]
            )),
            None
        );
        assert_eq!(
            stream_meta(&info(
                KIND_FILE,
                FILE_MIME,
                Some(1),
                &[("operationId", "nope"), ("index", "0"), ("grantToken", "t")]
            )),
            None
        );
        assert_eq!(stream_meta(&info("other", JSON_MIME, Some(1), &[])), None);
        let mut wrong_topic = info(KIND_ANSWER, JSON_MIME, Some(3), &[]);
        wrong_topic.topic = "petal.remote-control.clipboard-text".into();
        assert_eq!(stream_meta(&wrong_topic), None);
    }

    #[test]
    fn accepted_batch_slots_are_claimed_once_by_the_right_sender() {
        let op = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        accepted().lock_unpoisoned().insert(
            ("viewer".to_string(), op.to_string()),
            AcceptedDrop {
                sender: "viewer".into(),
                window_id: 1,
                grant_token: "t".into(),
                files: vec![
                    DropFile {
                        name: "a.txt".into(),
                        size: 3,
                    },
                    DropFile {
                        name: "b.txt".into(),
                        size: 4,
                    },
                ],
                progress: vec![None, None],
                saved: 0,
                dest_dir: PathBuf::from("dest"),
                last_progress: Instant::now(),
            },
        );
        assert_eq!(
            claim_file(op, "intruder", 0, "t", 3).map(|c| c.0),
            Err(FileTransferError::UnknownFile)
        );
        assert_eq!(
            claim_file(op, "viewer", 0, "stale", 3).map(|c| c.0),
            Err(FileTransferError::UnknownFile)
        );
        assert_eq!(
            claim_file(op, "viewer", 0, "t", 4).map(|c| c.0),
            Err(FileTransferError::SizeMismatch)
        );
        assert_eq!(
            claim_file(op, "viewer", 5, "t", 3).map(|c| c.0),
            Err(FileTransferError::UnknownFile)
        );
        assert_eq!(
            claim_file(op, "viewer", 0, "t", 3).map(|c| c.1.name),
            Ok("a.txt".to_string())
        );
        assert_eq!(
            claim_file(op, "viewer", 0, "t", 3).map(|c| c.0),
            Err(FileTransferError::UnknownFile),
            "replay"
        );
        assert_eq!(finish_file("viewer", op, 0, true), Some((1, 2, false)));
        assert!(claim_file(op, "viewer", 1, "t", 4).is_ok());
        assert_eq!(finish_file("viewer", op, 1, false), Some((1, 2, true)));
        assert!(
            accepted()
                .lock_unpoisoned()
                .get(&("viewer".to_string(), op.to_string()))
                .is_none(),
            "finished batch is forgotten"
        );
    }

    #[test]
    fn a_batch_that_keeps_moving_outlives_the_idle_limit() {
        let op = "cccccccccccccccccccccccccccccccc";
        let key = ("slow".to_string(), op.to_string());
        let file = |name: &str| DropFile {
            name: name.into(),
            size: 1,
        };
        let t0 = Instant::now();
        let mut map = HashMap::new();
        map.insert(
            key.clone(),
            AcceptedDrop {
                sender: "slow".into(),
                window_id: 1,
                grant_token: "t".into(),
                files: vec![file("a"), file("b"), file("c")],
                progress: vec![None, None, None],
                saved: 0,
                dest_dir: PathBuf::from("dest"),
                last_progress: t0,
            },
        );
        let min = |m: u64| t0 + Duration::from_secs(m * 60);
        // File a takes 10 min, file b 10 more: 20 min after approval in total.
        assert!(claim_in(&mut map, op, "slow", 0, "t", 1, min(1)).is_ok());
        touch_in(&mut map, "slow", op, min(10));
        map.get_mut(&key).unwrap().progress[0] = Some(true);
        assert!(claim_in(&mut map, op, "slow", 1, "t", 1, min(11)).is_ok());
        touch_in(&mut map, "slow", op, min(20));
        map.get_mut(&key).unwrap().progress[1] = Some(true);
        assert!(
            claim_in(&mut map, op, "slow", 2, "t", 1, min(21)).is_ok(),
            "21 min after approval, but it never stalled"
        );
        map.get_mut(&key).unwrap().progress[2] = None;
        // Now nothing moves for 16 min: forgotten.
        assert_eq!(
            claim_in(&mut map, op, "slow", 2, "t", 1, min(37)).map(|c| c.0),
            Err(FileTransferError::UnknownFile)
        );
    }

    #[test]
    fn a_sender_never_runs_more_than_the_window_ahead_of_the_acks() {
        assert!(!flow_must_wait(0, 0));
        // A paused receiver repeats its position; only silence is a stall.
        let start = Instant::now();
        let at = |s: u64| start + Duration::from_secs(s);
        let mut clock = StallClock::new(3, start);
        assert!(!clock.stalled(3, at(29)));
        assert!(!clock.stalled(4, at(29)));
        assert!(!clock.stalled(4, at(58)));
        assert!(clock.stalled(4, at(59)));

        assert!(!flow_must_wait(FLOW_WINDOW - 1, 0));
        assert!(flow_must_wait(FLOW_WINDOW, 0));
        assert!(!flow_must_wait(FLOW_WINDOW, FLOW_ACK_EVERY));
        assert!(!flow_must_wait(10, 20), "an ack ahead of us never blocks");
        let approval = serde_json::to_string(&DropAnswer {
            operation_id: "x".into(),
            accepted: true,
            reason: None,
            index: None,
            flow: Some(FLOW_VERSION),
        })
        .unwrap();
        assert_eq!(approval, r#"{"operationId":"x","accepted":true,"flow":1}"#);
        // An older host's approval has no flow: the old fixed pace.
        let old: DropAnswer = serde_json::from_str(r#"{"operationId":"x","accepted":true}"#).unwrap();
        assert_eq!(old.flow, None);
        let ack: AckBody =
            serde_json::from_str(r#"{"operationId":"x","index":2,"received":262144}"#).unwrap();
        assert_eq!(ack.received, FLOW_ACK_EVERY);
    }

    #[test]
    fn the_viewer_counts_the_hosts_results_once_each() {
        let mut batch = SentDrop {
            role: "viewer",
            target: "host".into(),
            window_id: 1,
            results: vec![None; 3],
            last_progress: Instant::now(),
        };
        assert_eq!(note_result(&mut batch, 0, Ok(())), None);
        assert_eq!(note_result(&mut batch, 0, Err("write-failed")), None, "first word stands");
        assert_eq!(note_result(&mut batch, 9, Ok(())), None, "unknown index");
        assert_eq!(note_result(&mut batch, 2, Err("write-failed")), None);
        assert_eq!(
            note_result(&mut batch, 1, Ok(())),
            Some((2, 3, Some("write-failed")))
        );
        let json = serde_json::to_string(&FileResult {
            operation_id: "x".into(),
            index: 1,
            saved: false,
            reason: Some("write-failed".into()),
        })
        .unwrap();
        assert_eq!(json, r#"{"operationId":"x","index":1,"saved":false,"reason":"write-failed"}"#);
    }

    #[test]
    fn a_question_is_keyed_by_a_host_consent_id_not_the_peer_batch_id() {
        // A drop and a pull that reuse one batch id are two questions; the
        // answer to one consent id can never reach the other.
        let peer = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        let park = |kind| {
            let id = new_consent_id().unwrap();
            pending().lock_unpoisoned().insert(
                id.clone(),
                PendingDrop {
                    sender: "c".into(),
                    peer_operation_id: peer.into(),
                    window_id: 1,
                    grant_token: "t".into(),
                    files: Vec::new(),
                    deadline: Instant::now() + CONSENT_TIMEOUT,
                    kind,
                    destination: DropDestination::Downloads,
                },
            );
            id
        };
        let drop_id = park(PendingKind::Drop);
        let pull_id = park(PendingKind::Pull);
        assert_ne!(drop_id, pull_id);
        assert_ne!(drop_id, peer);
        let removed = pending().lock_unpoisoned().remove(&drop_id).unwrap();
        assert!(matches!(removed.kind, PendingKind::Drop));
        let left = pending().lock_unpoisoned().remove(&pull_id).unwrap();
        assert!(matches!(left.kind, PendingKind::Pull), "the pull question is untouched");
    }

    #[test]
    fn placing_never_overwrites() {
        let dir = std::env::temp_dir().join(format!("petal-file-drop-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("raport.txt"), b"old").unwrap();
        let temp = dir.join(".part");
        std::fs::write(&temp, b"new").unwrap();
        let placed = place_without_overwrite(&temp, &dir, "raport.txt").unwrap();
        assert_eq!(placed, dir.join("raport (2).txt"));
        assert_eq!(std::fs::read(dir.join("raport.txt")).unwrap(), b"old");
        assert_eq!(std::fs::read(&placed).unwrap(), b"new");
        assert!(!temp.exists());
        std::fs::write(&temp, b"x").unwrap();
        assert_eq!(
            place_without_overwrite(&temp, &dir, "../evil"),
            Err(FileTransferError::NameHasSeparator)
        );
        // The finished part vanished (antivirus): no empty file under its name.
        std::fs::remove_file(&temp).unwrap();
        assert!(place_without_overwrite(&temp, &dir, "pusty.txt").is_err());
        assert!(!dir.join("pusty.txt").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn answer_round_trips_and_unknown_reasons_collapse() {
        let a = DropAnswer {
            operation_id: OP.into(),
            accepted: false,
            reason: Some("consent-denied".into()),
            index: None,
            flow: None,
        };
        let json = serde_json::to_string(&a).unwrap();
        assert_eq!(
            json,
            format!(r#"{{"operationId":"{OP}","accepted":false,"reason":"consent-denied"}}"#)
        );
        assert_eq!(serde_json::from_str::<DropAnswer>(&json).unwrap(), a);
        let per_file = r#"{"operationId":"0123456789abcdef0123456789abcdef","accepted":false,"reason":"unreadable","index":2}"#;
        let parsed = serde_json::from_str::<DropAnswer>(per_file).unwrap();
        assert_eq!(parsed.index, Some(2));
        assert_eq!(serde_json::to_string(&parsed).unwrap(), per_file);
        assert_eq!(known_reason(Some("<script>")), "refused");
        assert_eq!(known_reason(Some("offer-expired")), "offer-expired");
        assert_eq!(known_reason(Some("consent-timed-out")), "consent-timed-out");
    }
}
