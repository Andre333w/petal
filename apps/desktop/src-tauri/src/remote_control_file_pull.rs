//! Pulling files from a remote window (file transfer, feature 2): a lazy
//! clipboard like RDP's. The rules live in [crate::remote_file_lazy]; this
//! module is the wiring between them, the room and (on Windows) the
//! controller's own system clipboard ([crate::windows_file_clipboard]).
//!
//! 1. A controller's remote Copy (Ctrl+C) that leaves a plain file list on the
//!    host clipboard moves NOTHING and asks NOBODY. The host keeps a
//!    [HostOffer] (local paths, 10 min TTL; one per controller, a newer Copy
//!    replaces it) and sends the controller only a manifest: `offer`
//!    (host -> controller, JSON [DropRequest]: names and sizes, the Copy's
//!    operation id).
//! 2. The controller accepts an offer only if it matches its own Copy from the
//!    last 60 s (operation id, host, window, grant token) and its local
//!    clipboard has not changed since that Copy. It then puts the manifest on
//!    its system clipboard (Windows). Pasting inside the remote window stays a
//!    plain local copy on the host: Petal is not involved.
//! 3. A local paste on the controller reads a file: the first read sends
//!    `fetch` (controller -> host, JSON [FetchBody]). At the FIRST fetch of an
//!    offer the host asks its user once, with the whole list (consent kind
//!    filePull, 30 s, timeout denies); on Allow it streams the fetched files
//!    as `file` streams, on refusal it answers `answer` with accepted=false.
//! 4. If the controller's clipboard is taken over, the file clipboard sends
//!    `revoke` (controller -> host, JSON [RevokeBody]) and the host forgets the
//!    offer; the TTL, the end of the grant, a newer Copy and leaving the room
//!    forget it as well.
//!
//! Logs and statuses carry counts and closed reason codes only, never names
//! or paths.

use std::path::PathBuf;

#[cfg(target_os = "windows")]
use super::file_drop::{KIND_CANCEL, KIND_FETCH};
use super::file_drop::{
    self, DropAnswer, FileDropStatus, PendingDrop, PendingKind, CHUNK_IDLE_TIMEOUT, JSON_MIME,
    KIND_OFFER, KIND_REVOKE, MAX_CONTROL_BODY_BYTES,
};
use super::*;
use crate::remote_file_lazy::{
    ActiveSends, BeginSend, Consent, ControllerOffers, FetchBody, FetchDecision, HostOffer, HostOffers, RevokeBody, SlotMsg,
};
#[cfg(target_os = "windows")]
use crate::remote_file_lazy::{ControllerOffer, SLOT_QUEUE_CHUNKS};
use crate::remote_file_transfer::{self as rft, DropDestination, DropFile, DropRequest, IncomingFile};

type SlotTx = tokio::sync::mpsc::Sender<SlotMsg>;

/// How long a controller's Copy may wait for the host's manifest.
const EXPECTED_PULL_TTL: Duration = Duration::from_secs(60);

fn host_offers() -> &'static Mutex<HostOffers> {
    static M: OnceLock<Mutex<HostOffers>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HostOffers::default()))
}

fn controller_offers() -> &'static Mutex<ControllerOffers<SlotTx>> {
    static M: OnceLock<Mutex<ControllerOffers<SlotTx>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(ControllerOffers::default()))
}

/// A controller-side Copy that may turn into a manifest from the host.
#[derive(Debug)]
struct ExpectedPull {
    owner: String,
    window_id: u32,
    grant_token: String,
    /// The local clipboard's sequence number at the Copy.
    local_sequence: u64,
    deadline: Instant,
}

fn expected_pulls() -> &'static Mutex<HashMap<String, ExpectedPull>> {
    static M: OnceLock<Mutex<HashMap<String, ExpectedPull>>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Controller side: a remote Copy was just sent; a manifest for it is welcome.
pub(crate) fn expect_pull(
    operation_id: &str,
    owner: &str,
    window_id: u32,
    grant_token: &str,
    local_sequence: u64,
) {
    let now = Instant::now();
    let mut map = expected_pulls().lock_unpoisoned();
    map.retain(|_, e| e.deadline > now);
    map.insert(
        operation_id.to_string(),
        ExpectedPull {
            owner: owner.to_string(),
            window_id,
            grant_token: grant_token.to_string(),
            local_sequence,
            deadline: now + EXPECTED_PULL_TTL,
        },
    );
}

/// Consume the expectation if the offer is the answer to our own recent Copy
/// and nothing newer reached the local clipboard in between.
fn take_expected_pull(
    operation_id: &str,
    owner: &str,
    window_id: u32,
    grant_token: &str,
    local_sequence_now: u64,
) -> Result<(), &'static str> {
    let now = Instant::now();
    let mut map = expected_pulls().lock_unpoisoned();
    match map.get(operation_id) {
        Some(e)
            if e.deadline > now
                && e.owner == owner
                && e.window_id == window_id
                && e.grant_token == grant_token =>
        {
            let newer = e.local_sequence != local_sequence_now;
            map.remove(operation_id);
            if newer {
                Err("clipboard-newer")
            } else {
                Ok(())
            }
        }
        _ => Err("unexpected"),
    }
}

/// The host cannot offer what our recent Copy selected: spend the expectation
/// and return the window the Copy was made in.
fn take_refused_pull(operation_id: &str, owner: &str, now: Instant) -> Option<u32> {
    let mut map = expected_pulls().lock_unpoisoned();
    let ours = map
        .get(operation_id)
        .is_some_and(|e| e.deadline > now && e.owner == owner);
    ours.then(|| map.remove(operation_id).map(|e| e.window_id))
        .flatten()
}

/// Room left / all grants dropped: forget every offer on both sides.
pub(crate) fn clear_all() {
    host_offers().lock_unpoisoned().clear();
    active_sends().lock_unpoisoned().cancel(|_| true);
    expected_pulls().lock_unpoisoned().clear();
    let slots = controller_offers().lock_unpoisoned().clear(None);
    fail_slots(slots, "offer-expired");
    #[cfg(target_os = "windows")]
    crate::windows_file_clipboard::clear(None);
}

/// A controller lost its grant or left: the host forgets its offer.
pub(crate) fn clear_for_controller(controller_id: &str) {
    host_offers()
        .lock_unpoisoned()
        .clear_controller(controller_id);
    active_sends()
        .lock_unpoisoned()
        .cancel(|(controller, _, _)| controller == controller_id);
}

fn fail_slots(slots: Vec<SlotTx>, code: &'static str) {
    for slot in slots {
        let _ = slot.try_send(SlotMsg::Failed(code));
    }
}

// ------------------------------------------------------------------- host side

/// Host: a controller's Copy left a file list on this host's clipboard. Keep
/// the offer and tell the controller the manifest. Nobody is asked yet and no
/// byte leaves. Only plain files are offered (no folders yet). Never logs
/// names or paths.
pub(crate) fn host_offer_pull(
    app: &AppHandle,
    controller_id: &str,
    window_id: u32,
    grant_token: &str,
    operation_id: &str,
    paths: Vec<PathBuf>,
) {
    let refuse = |reason: &'static str| {
        log::info!("file-transfer: pull offer for window {window_id} not made: {reason}");
    };
    let Some(state) = app.try_state::<SessionState>() else {
        return;
    };
    let state = state.inner();
    let Some((_, local_identity)) = state.control_channel_snapshot() else {
        return;
    };
    if !file_drop::sender_holds_grant(
        state,
        &local_identity,
        controller_id,
        window_id,
        grant_token,
    ) {
        refuse("not-authorized");
        return;
    }
    // From here on the controller hears why its Copy brings nothing: its
    // clipboard keeps the old content, and a paste would silently give that.
    let refuse = |reason: &'static str| {
        refuse(reason);
        let app = app.clone();
        let controller = controller_id.to_string();
        let operation = operation_id.to_string();
        tauri::async_runtime::spawn(async move {
            let _ =
                file_drop::send_answer_for(&app, &controller, &operation, false, Some(reason), None)
                    .await;
        });
    };
    // Before touching the disk: a selection of thousands is refused at once.
    if paths.len() > rft::MAX_FILES_PER_REQUEST {
        refuse(rft::FileTransferError::TooManyFiles.code());
        return;
    }
    let mut files = Vec::with_capacity(paths.len());
    for path in &paths {
        let Ok(meta) = std::fs::metadata(path) else {
            refuse("unreadable");
            return;
        };
        if !meta.is_file() {
            refuse("not-a-file");
            return;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            refuse("name-not-unicode");
            return;
        };
        files.push(DropFile {
            name: name.to_string(),
            size: meta.len(),
        });
    }
    let request = DropRequest {
        operation_id: operation_id.to_string(),
        files,
        point: None,
    };
    if let Err(error) = rft::validate_drop_request(&request) {
        refuse(error.code());
        return;
    }
    let now = Instant::now();
    let replaced = host_offers().lock_unpoisoned().insert(
        HostOffer {
            operation_id: operation_id.to_string(),
            controller: controller_id.to_string(),
            window_id,
            grant_token: grant_token.to_string(),
            paths,
            files: request.files.clone(),
            last_used: now,
            flow: false,
            consent: Consent::NotAsked,
            waiting: Vec::new(),
        },
        now,
    );
    if let Some(old) = replaced {
        // A question still open for the older offer is moot.
        // Its file already on the way may finish.
        withdraw_question(app, controller_id, &old);
    }
    log::info!(
        "file-transfer: kept an offer of {} file(s) from window {window_id}; manifest sent, nobody asked yet",
        request.files.len()
    );
    let app = app.clone();
    let controller_id = controller_id.to_string();
    let grant_token = grant_token.to_string();
    tauri::async_runtime::spawn(async move {
        if let Err(reason) =
            send_manifest(&app, &controller_id, window_id, &grant_token, &request).await
        {
            log::info!("file-transfer: manifest not sent: {reason}");
            host_offers()
                .lock_unpoisoned()
                .revoke(&request.operation_id, &controller_id);
        }
    });
}

async fn send_json_stream(
    app: &AppHandle,
    target: &str,
    kind: &str,
    window_id: u32,
    grant_token: &str,
    body: Vec<u8>,
) -> Result<(), &'static str> {
    let state = app.try_state::<SessionState>().ok_or("no-session")?;
    let (connection, _) = state
        .inner()
        .control_channel_snapshot()
        .ok_or("not-in-room")?;
    let mut attributes = HashMap::new();
    attributes.insert("kind".to_string(), kind.to_string());
    attributes.insert("windowId".to_string(), window_id.to_string());
    attributes.insert("grantToken".to_string(), grant_token.to_string());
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
        .map_err(|_| "stream-open-failed")
}

async fn send_manifest(
    app: &AppHandle,
    controller_id: &str,
    window_id: u32,
    grant_token: &str,
    request: &DropRequest,
) -> Result<(), &'static str> {
    let body = serde_json::to_vec(request).map_err(|_| "encode-failed")?;
    send_json_stream(app, controller_id, KIND_OFFER, window_id, grant_token, body).await
}

/// Host: the controller reads a file of its offer (a paste). The first fetch
/// of an offer asks the sharer once; consent covers the whole offer.
pub(super) fn host_on_fetch(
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
    let Ok(fetch) = serde_json::from_slice::<FetchBody>(body) else {
        log::info!("file-transfer: dropped malformed fetch");
        return;
    };
    if !rft::operation_id_is_valid(&fetch.operation_id) {
        return;
    }
    let FetchBody {
        operation_id,
        index,
        flow,
    } = fetch;
    let refuse = |reason: &'static str| {
        log::info!("file-transfer: fetch for window {window_id} refused: {reason}");
        let app = app.clone();
        let sender = sender.to_string();
        let operation_id = operation_id.clone();
        tauri::async_runtime::spawn(async move {
            let _ = file_drop::send_answer_for(
                &app,
                &sender,
                &operation_id,
                false,
                Some(reason),
                Some(index),
            )
            .await;
        });
    };
    if !file_drop::sender_holds_grant(state, local_identity, sender, window_id, &grant_token) {
        refuse("not-authorized");
        return;
    }
    let free_now = file_drop::skips_question(state, window_id);
    let decision = {
        let mut offers = host_offers().lock_unpoisoned();
        if !free_now {
            // Free transfer was turned off: what it let through unasked asks now.
            offers.end_consent_without_question(&operation_id);
        }
        let decision = offers.fetch(
            &operation_id,
            sender,
            window_id,
            &grant_token,
            index,
            Instant::now(),
        );
        // Remember whether this controller acknowledges what it reads, for
        // this fetch and for the ones queued behind the question.
        if !matches!(decision, FetchDecision::Refuse(_)) {
            offers.set_flow(&operation_id, sender, flow == Some(file_drop::FLOW_VERSION));
        }
        decision
    };
    match decision {
        FetchDecision::Send { path, size } => {
            spawn_send(app, window_id, sender, &grant_token, &operation_id, index, path, size);
        }
        FetchDecision::WaitForConsent => {}
        FetchDecision::Refuse(reason) => refuse(reason),
        FetchDecision::AskConsent { files } => {
            ask_consent(
                app,
                state,
                sender,
                window_id,
                &grant_token,
                &operation_id,
                files,
            );
        }
    }
}

/// The one question per offer: "<name> pasted N files from you".
fn ask_consent(
    app: &AppHandle,
    state: &SessionState,
    controller_id: &str,
    window_id: u32,
    grant_token: &str,
    operation_id: &str,
    files: Vec<DropFile>,
) {
    let Some(consent_id) = file_drop::new_consent_id() else {
        return;
    };
    let now = Instant::now();
    file_drop::pending().lock_unpoisoned().insert(
        consent_id.clone(),
        PendingDrop {
            sender: controller_id.to_string(),
            peer_operation_id: operation_id.to_string(),
            window_id,
            grant_token: grant_token.to_string(),
            files: files.clone(),
            deadline: now + CONSENT_TIMEOUT,
            kind: PendingKind::Pull,
            // A pull is saved by the controller's own paste, never on this host.
            destination: DropDestination::Downloads,
        },
    );
    if file_drop::skips_question(state, window_id) {
        log::info!(
            "file-transfer: first fetch of an offer of {} file(s) from window {window_id}; free transfer is on, not asking",
            files.len()
        );
        host_offers()
            .lock_unpoisoned()
            .answer_without_question(operation_id);
        file_drop::approve_without_question(app, consent_id);
        return;
    }
    log::info!(
        "file-transfer: first fetch of an offer of {} file(s) from window {window_id}; asking the sharer",
        files.len()
    );
    let payload = ControlConsentRequestedPayload {
        kind: ControlConsentPromptKind::FilePull,
        window_id,
        controller_id: controller_id.to_string(),
        controller_name: controller_display_name(state, controller_id),
        window_title: state.active_share_source_title(window_id),
        timeout_ms: CONSENT_TIMEOUT.as_millis() as u64,
        operation_id: Some(consent_id.clone()),
        files: Some(files),
        destination: None,
    };
    let _ = app.emit("control-consent-requested", payload);
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(CONSENT_TIMEOUT).await;
        if file_drop::pending()
            .lock_unpoisoned()
            .get(&consent_id)
            .is_some()
        {
            file_drop::answer_file_drop_inner(&app, &consent_id, false, "consent-timed-out")
                .await;
        }
    });
}

fn spawn_send(
    app: &AppHandle,
    window_id: u32,
    controller_id: &str,
    grant_token: &str,
    operation_id: &str,
    index: usize,
    path: PathBuf,
    size: u64,
) {
    let app = app.clone();
    let controller_id = controller_id.to_string();
    let grant_token = grant_token.to_string();
    let operation_id = operation_id.to_string();
    let key = (controller_id.clone(), operation_id.clone(), index);
    let flow = host_offers()
        .lock_unpoisoned()
        .flow(&operation_id, &controller_id);
    // Claimed before the task starts, so a cancel right behind it is not lost.
    let mut begin = active_sends().lock_unpoisoned().begin(&key);
    tauri::async_runtime::spawn(async move {
        // One send per file at a time. A paste that was cancelled and started
        // again waits for the old send to notice (within GRANT_RECHECK).
        let give_up = Instant::now() + SEND_STOP_WAIT;
        let cancelled = loop {
            match begin {
                BeginSend::Started(cancelled) => break cancelled,
                BeginSend::Stopping if Instant::now() < give_up => {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    begin = active_sends().lock_unpoisoned().begin(&key);
                }
                BeginSend::Stopping | BeginSend::Busy => {
                    log::info!("file-transfer: file {index} of an offer is already being sent");
                    let _ = file_drop::send_answer_for(
                        &app,
                        &controller_id,
                        &operation_id,
                        false,
                        Some("busy"),
                        Some(index),
                    )
                    .await;
                    return;
                }
            }
        };
        let result = file_drop::send_file_stream(
            &app,
            &controller_id,
            &grant_token,
            &operation_id,
            index,
            &path,
            size,
            &|| {
                // A file on its way keeps the offer alive for the next one.
                host_offers()
                    .lock_unpoisoned()
                    .touch(&operation_id, &controller_id, Instant::now());
                still_allowed(&app, &controller_id, window_id, &grant_token).or_else(|| {
                    cancelled
                        .load(std::sync::atomic::Ordering::Relaxed)
                        .then_some("cancelled")
                })
            },
            flow,
        )
        .await;
        active_sends().lock_unpoisoned().end(&key);
        if let Err(reason) = result {
            log::info!("file-transfer: sending file {index} of an offer failed: {reason}");
            if reason == "cancelled" {
                // Nobody waits for this answer, and it could hit a new read.
                return;
            }
            let _ = file_drop::send_answer_for(
                &app,
                &controller_id,
                &operation_id,
                false,
                Some(reason),
                Some(index),
            )
            .await;
        }
    });
}

/// While a paste takes nothing, the host hears from us this often (well within
/// its 30 s limit for a silent receiver), for at most [PAUSE_LIMIT].
const PAUSE_SIGN_OF_LIFE: Duration = Duration::from_secs(10);
const PAUSE_LIMIT: Duration = crate::remote_file_lazy::HOST_OFFER_TTL;

/// How long a new read waits for a cancelled send of the same file to stop.
const SEND_STOP_WAIT: Duration = Duration::from_secs(3);

fn active_sends() -> &'static Mutex<ActiveSends> {
    static M: OnceLock<Mutex<ActiveSends>> = OnceLock::new();
    M.get_or_init(|| Mutex::new(ActiveSends::default()))
}

fn cancel_offer_sends(controller_id: &str, operation_id: &str) {
    active_sends()
        .lock_unpoisoned()
        .cancel(|(controller, operation, _)| {
            controller == controller_id && operation == operation_id
        });
}

/// The offer is gone while its question is still on the sharer's screen: forget
/// the question and take the prompt down.
fn withdraw_question(app: &AppHandle, controller_id: &str, operation_id: &str) {
    let mut withdrawn = Vec::new();
    file_drop::pending().lock_unpoisoned().retain(|consent_id, p| {
        let ours = p.sender == controller_id
            && p.peer_operation_id == operation_id
            && matches!(p.kind, PendingKind::Pull);
        if ours {
            withdrawn.push(consent_id.clone());
        }
        !ours
    });
    for consent_id in withdrawn {
        let _ = app.emit(
            "control-consent-withdrawn",
            serde_json::json!({ "operationId": consent_id }),
        );
    }
}

/// Host: the controller's paste let go of a file; its stream stops.
pub(super) fn host_on_cancel(sender: &str, body: &[u8]) {
    let Ok(cancel) = serde_json::from_slice::<FetchBody>(body) else {
        return;
    };
    if !rft::operation_id_is_valid(&cancel.operation_id) {
        return;
    }
    // Behind the question: just leave the queue. Already going out: stop it.
    host_offers()
        .lock_unpoisoned()
        .cancel_waiting(&cancel.operation_id, sender, cancel.index);
    let key = (sender.to_string(), cancel.operation_id, cancel.index);
    active_sends().lock_unpoisoned().cancel(|k| *k == key);
}

/// May a pulled file still flow to this controller? Revoking control (or the
/// controller leaving) stops a file in flight.
fn still_allowed(
    app: &AppHandle,
    controller_id: &str,
    window_id: u32,
    grant_token: &str,
) -> Option<&'static str> {
    let state = app.try_state::<SessionState>()?;
    let allowed = state
        .inner()
        .control_channel_snapshot()
        .is_some_and(|(_, local_identity)| {
            file_drop::sender_holds_grant(
                state.inner(),
                &local_identity,
                controller_id,
                window_id,
                grant_token,
            )
        });
    (!allowed).then_some("not-authorized")
}

/// The sharer answered the one question (or it timed out).
pub(super) async fn host_answer(
    app: &AppHandle,
    operation_id: &str,
    controller_id: String,
    window_id: u32,
    grant_token: String,
    approve: bool,
    deny_reason: &'static str,
) -> bool {
    let status =
        |status: &'static str, reason: Option<&'static str>, count: usize| FileDropStatus {
            role: "host",
            window_id,
            peer_identity: controller_id.clone(),
            operation_id: operation_id.to_string(),
            status,
            file_count: count,
            reason,
            total_count: None,
        };
    let deny = |reason: &'static str, app: &AppHandle| {
        host_offers().lock_unpoisoned().deny(operation_id);
        log::info!("file-transfer: pull from window {window_id} denied ({reason})");
        let app = app.clone();
        let controller_id = controller_id.clone();
        let operation_id = operation_id.to_string();
        async move {
            let _ = file_drop::send_answer_for(
                &app,
                &controller_id,
                &operation_id,
                false,
                Some(reason),
                None,
            )
            .await;
        }
    };
    if !approve {
        deny(deny_reason, app).await;
        file_drop::emit_status(app, status("denied", Some(deny_reason), 0));
        return true;
    }
    let holds_grant = match app.try_state::<SessionState>() {
        Some(state) => match state.inner().control_channel_snapshot() {
            Some((_, local_identity)) => file_drop::sender_holds_grant(
                state.inner(),
                &local_identity,
                &controller_id,
                window_id,
                &grant_token,
            ),
            None => false,
        },
        None => false,
    };
    if !holds_grant {
        deny("not-authorized", app).await;
        file_drop::emit_status(app, status("failed", Some("not-authorized"), 0));
        return false;
    }
    let sends = host_offers().lock_unpoisoned().grant(operation_id);
    log::info!(
        "file-transfer: pull from window {window_id} approved; {} queued file(s) go out now",
        sends.len()
    );
    file_drop::emit_status(app, status("sending", None, sends.len()));
    for (index, path, size) in sends {
        spawn_send(
            app,
            window_id,
            &controller_id,
            &grant_token,
            operation_id,
            index,
            path,
            size,
        );
    }
    true
}

/// Host: the controller's clipboard no longer holds the offer.
pub(super) fn host_on_revoke(app: &AppHandle, sender: &str, body: &[u8]) {
    let Ok(revoke) = serde_json::from_slice::<RevokeBody>(body) else {
        return;
    };
    if host_offers()
        .lock_unpoisoned()
        .revoke(&revoke.operation_id, sender)
    {
        withdraw_question(app, sender, &revoke.operation_id);
        cancel_offer_sends(sender, &revoke.operation_id);
        log::info!("file-transfer: offer revoked by its controller");
    }
}

// ------------------------------------------------------------- controller side

/// Controller: the host offers the files our remote Copy selected. Accept only
/// a manifest matching our own recent Copy with an untouched local clipboard.
pub(super) async fn viewer_on_offer(
    app: &AppHandle,
    sender: &str,
    window_id: u32,
    grant_token: String,
    body: &[u8],
) {
    let Ok(request) = serde_json::from_slice::<DropRequest>(body) else {
        return;
    };
    if rft::validate_drop_request(&request).is_err() {
        log::info!("file-transfer: dropped invalid file offer");
        return;
    }
    let sequence_now = remote_clipboard::system_clipboard()
        .sequence()
        .unwrap_or(u64::MAX);
    if let Err(reason) = take_expected_pull(
        &request.operation_id,
        sender,
        window_id,
        &grant_token,
        sequence_now,
    ) {
        log::info!("file-transfer: dropped file offer: {reason}");
        return;
    }
    if !remote_window_exists(sender, window_id) {
        log::info!("file-transfer: dropped file offer: window-closed");
        return;
    }
    #[cfg(target_os = "windows")]
    {
        let count = request.files.len();
        let dropped = controller_offers().lock_unpoisoned().set(ControllerOffer {
            operation_id: request.operation_id.clone(),
            owner: sender.to_string(),
            window_id,
            grant_token: grant_token.clone(),
            files: request.files.clone(),
            last_used: Instant::now(),
        });
        fail_slots(dropped, "offer-expired");
        match crate::windows_file_clipboard::publish(
            app.clone(),
            request.operation_id.clone(),
            request.files.clone(),
        ) {
            Ok(()) => log::info!(
                "file-transfer: {count} remote file(s) from window {window_id} are on the local clipboard; nothing transferred yet"
            ),
            Err(reason) => {
                log::info!("file-transfer: file offer not published: {reason}");
                let _ = controller_offers()
                    .lock_unpoisoned()
                    .clear(Some(&request.operation_id));
                send_revoke(app, sender, window_id, &grant_token, &request.operation_id);
            }
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Only Windows controllers have a lazy file clipboard (for now): tell
        // the host to forget the offer straight away.
        log::info!("file-transfer: file offer ignored: no file clipboard on this platform");
        send_revoke(app, sender, window_id, &grant_token, &request.operation_id);
    }
}

/// Is the file list on this controller's clipboard the one it copied from this
/// very share? Then a paste back into the share is the host's own local copy.
#[cfg(target_os = "windows")]
pub(super) fn offer_came_from(owner: &str, window_id: u32) -> bool {
    // The offers are unlocked again before the clipboard thread is asked.
    let offer_id = controller_offers()
        .lock_unpoisoned()
        .current(Instant::now())
        .filter(|offer| offer.owner == owner && offer.window_id == window_id)
        .map(|offer| offer.operation_id.clone());
    // Still OUR object on the clipboard: a newer local Copy of other files must
    // never make the host paste its old ones.
    offer_id.is_some_and(|id| crate::windows_file_clipboard::still_published(&id))
}

#[cfg(not(target_os = "windows"))]
pub(super) fn offer_came_from(_owner: &str, _window_id: u32) -> bool {
    false
}

fn send_revoke(app: &AppHandle, host: &str, window_id: u32, grant_token: &str, operation_id: &str) {
    let app = app.clone();
    let host = host.to_string();
    let grant_token = grant_token.to_string();
    let Ok(body) = serde_json::to_vec(&RevokeBody {
        operation_id: operation_id.to_string(),
    }) else {
        return;
    };
    tauri::async_runtime::spawn(async move {
        let _ = send_json_stream(&app, &host, KIND_REVOKE, window_id, &grant_token, body).await;
    });
}

/// The controller's file clipboard ended (taken over, window gone, expired):
/// fail waiting reads and tell the host to forget the offer.
#[cfg(target_os = "windows")]
pub(crate) fn controller_offer_lost(app: &AppHandle, operation_id: &str) {
    let mut offers = controller_offers().lock_unpoisoned();
    let info = offers
        .current(Instant::now())
        .filter(|o| o.operation_id == operation_id)
        .cloned();
    let slots = offers.clear(Some(operation_id));
    drop(offers);
    fail_slots(slots, "offer-expired");
    if let Some(offer) = info {
        send_revoke(
            app,
            &offer.owner,
            offer.window_id,
            &offer.grant_token,
            operation_id,
        );
    }
}

/// Is the published offer still worth keeping on the clipboard?
#[cfg(target_os = "windows")]
pub(crate) fn controller_offer_alive(operation_id: &str) -> bool {
    controller_offers()
        .lock_unpoisoned()
        .current(Instant::now())
        .filter(|o| o.operation_id == operation_id)
        .is_some_and(|o| remote_window_exists(&o.owner, o.window_id))
}

/// Is a paste of this offer still running, whatever the clipboard holds now?
#[cfg(target_os = "windows")]
pub(crate) fn controller_offer_in_use(operation_id: &str) -> bool {
    controller_offers()
        .lock_unpoisoned()
        .in_use(operation_id, Instant::now())
}

/// A local paste reads file `index`: register the waiting read and ask the host
/// for the bytes. The answer arrives on the returned channel.
#[cfg(target_os = "windows")]
pub(crate) fn start_fetch(
    app: &AppHandle,
    operation_id: &str,
    index: usize,
) -> Result<tokio::sync::mpsc::Receiver<SlotMsg>, &'static str> {
    let (tx, rx) = tokio::sync::mpsc::channel(SLOT_QUEUE_CHUNKS);
    let offer = controller_offers().lock_unpoisoned().begin_slot(
        operation_id,
        index,
        tx.clone(),
        Instant::now(),
    )?;
    if !remote_window_exists(&offer.owner, offer.window_id) {
        let _ = controller_offers().lock_unpoisoned().cancel_slot(index);
        return Err("window-closed");
    }
    let body = serde_json::to_vec(&FetchBody {
        operation_id: operation_id.to_string(),
        index,
        // We acknowledge what the paste consumed, so the host keeps pace with it.
        flow: Some(file_drop::FLOW_VERSION),
    })
    .map_err(|_| "encode-failed")?;
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        if let Err(reason) = send_json_stream(
            &app,
            &offer.owner,
            KIND_FETCH,
            offer.window_id,
            &offer.grant_token,
            body,
        )
        .await
        {
            log::info!("file-transfer: fetch not sent: {reason}");
            let _ = controller_offers().lock_unpoisoned().cancel_slot(index);
            let _ = tx.try_send(SlotMsg::Failed(reason));
        }
    });
    Ok(rx)
}

/// The paste target let go of the stream before the end (or the read failed):
/// free that read and ask the host to stop sending the rest of the file.
#[cfg(target_os = "windows")]
pub(crate) fn cancel_fetch(app: &AppHandle, operation_id: &str, index: usize) {
    let offer = {
        let mut offers = controller_offers().lock_unpoisoned();
        let offer = offers
            .current(Instant::now())
            .filter(|o| o.operation_id == operation_id)
            .cloned();
        if offer.is_some() {
            let _ = offers.cancel_slot(index);
        }
        offer
    };
    let Some(offer) = offer else {
        return;
    };
    let Ok(body) = serde_json::to_vec(&FetchBody {
        operation_id: operation_id.to_string(),
        index,
        flow: None,
    }) else {
        return;
    };
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let _ = send_json_stream(
            &app,
            &offer.owner,
            KIND_CANCEL,
            offer.window_id,
            &offer.grant_token,
            body,
        )
        .await;
    });
}

/// Is this incoming file stream the answer to a read waiting on our clipboard?
pub(super) fn wants_file(sender: &str, operation_id: &str, index: usize) -> bool {
    controller_offers()
        .lock_unpoisoned()
        .wants(operation_id, sender, index, Instant::now())
}

/// Feed one fetched file into the waiting read through the bounded channel
/// (backpressure: the network is not read faster than the paste target
/// consumes). Exact-size accounting; a reader that went away is drained.
pub(super) async fn on_pull_file(
    app: &AppHandle,
    sender: &str,
    operation_id: String,
    index: usize,
    grant_token: String,
    declared: u64,
    mut reader: livekit::ByteStreamReader,
    generation: RoomGeneration,
) {
    let slot = controller_offers().lock_unpoisoned().take_slot(
        &operation_id,
        sender,
        index,
        &grant_token,
        declared,
        Instant::now(),
    );
    let tx = match slot {
        Ok(tx) => tx,
        Err(error) => {
            log::info!(
                "file-transfer: dropped fetched file stream: {}",
                error.code()
            );
            return;
        }
    };
    let mut accounting = IncomingFile::new(declared);
    let mut listening = true;
    let (mut handed, mut acked) = (0u64, 0u64);
    let failure = loop {
        if !generation.is_current() {
            break Some("offer-expired");
        }
        let Ok(next) = tokio::time::timeout(CHUNK_IDLE_TIMEOUT, reader.next()).await else {
            break Some("timed-out");
        };
        let Some(chunk) = next else {
            break match accounting.finish() {
                Ok(_) => None,
                Err(error) => Some(error.code()),
            };
        };
        let Ok(chunk) = chunk else {
            break Some("stream-broken");
        };
        if accounting.accept_chunk(chunk.len()).is_err() {
            break Some("size-mismatch");
        }
        if listening {
            let waiting_since = Instant::now();
            let handing = tx.send(SlotMsg::Chunk(chunk.to_vec()));
            tokio::pin!(handing);
            // The paste target went away (or paused for too long): keep
            // draining so the stream ends cleanly, but stop buffering.
            listening = loop {
                match tokio::time::timeout(PAUSE_SIGN_OF_LIFE, &mut handing).await {
                    Ok(sent) => break sent.is_ok(),
                    Err(_)
                        if waiting_since.elapsed() >= PAUSE_LIMIT || !generation.is_current() =>
                    {
                        break false;
                    }
                    // Explorer is paused or asks its user something. Repeat the
                    // last position so the host does not take us for dead.
                    Err(_) => {
                        controller_offers()
                            .lock_unpoisoned()
                            .note_read(&operation_id, Instant::now());
                        file_drop::send_ack(app, sender, &operation_id, index, handed);
                    }
                }
            };
            if listening {
                // Acknowledge what the paste took, so the host keeps its pace.
                handed += chunk.len() as u64;
                if handed - acked >= file_drop::FLOW_ACK_EVERY || handed == declared {
                    acked = handed;
                    controller_offers()
                        .lock_unpoisoned()
                        .note_read(&operation_id, Instant::now());
                    file_drop::send_ack(app, sender, &operation_id, index, handed);
                }
            }
        }
    };
    match failure {
        None => {
            if listening {
                let _ = tx.send(SlotMsg::End).await;
            }
        }
        Some(code) => {
            log::info!("file-transfer: fetched file {index} of an offer failed: {code}");
            let _ = tx.try_send(SlotMsg::Failed(code));
        }
    }
}

/// An answer to a fetch: the host refused the offer (or one file of it), or it
/// could not offer what our Copy selected. Returns true if it concerned us.
pub(super) fn controller_on_answer(app: &AppHandle, sender: &str, answer: &DropAnswer) -> bool {
    if !answer.accepted {
        if let Some(window_id) = take_refused_pull(&answer.operation_id, sender, Instant::now()) {
            let reason = file_drop::known_reason(answer.reason.as_deref());
            log::info!("file-transfer: host has no offer for a Copy in window {window_id}: {reason}");
            emit_pull_denied(app, window_id, sender, &answer.operation_id, reason);
            return true;
        }
    }
    let mut offers = controller_offers().lock_unpoisoned();
    let Some(offer) = offers
        .current(Instant::now())
        .filter(|o| o.operation_id == answer.operation_id && o.owner == sender)
        .cloned()
    else {
        return false;
    };
    if answer.accepted {
        return true;
    }
    let reason = file_drop::known_reason(answer.reason.as_deref());
    let slots = match answer.index {
        Some(index) => offers.take_one(index).into_iter().collect(),
        None => offers.drain_slots(),
    };
    drop(offers);
    log::info!(
        "file-transfer: host refused a fetch for window {}: {reason}",
        offer.window_id
    );
    fail_slots(slots, reason);
    if answer.index.is_none() {
        emit_pull_denied(app, offer.window_id, sender, &answer.operation_id, reason);
    }
    true
}

fn emit_pull_denied(
    app: &AppHandle,
    window_id: u32,
    host: &str,
    operation_id: &str,
    reason: &'static str,
) {
    file_drop::emit_status(
        app,
        FileDropStatus {
            role: "viewer",
            window_id,
            peer_identity: host.to_string(),
            operation_id: operation_id.to_string(),
            status: "pullDenied",
            file_count: 0,
            reason: Some(reason),
            total_count: None,
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_our_own_recent_copy_with_an_untouched_clipboard_brings_a_manifest_in() {
        let op = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
        assert_eq!(
            take_expected_pull(op, "host", 1, "t", 10),
            Err("unexpected"),
            "nothing expected yet"
        );
        expect_pull(op, "host", 1, "t", 10);
        assert_eq!(
            take_expected_pull(op, "intruder", 1, "t", 10),
            Err("unexpected")
        );
        assert_eq!(
            take_expected_pull(op, "host", 2, "t", 10),
            Err("unexpected")
        );
        assert_eq!(
            take_expected_pull(op, "host", 1, "stale", 10),
            Err("unexpected")
        );
        assert_eq!(take_expected_pull(op, "host", 1, "t", 10), Ok(()));
        assert_eq!(
            take_expected_pull(op, "host", 1, "t", 10),
            Err("unexpected"),
            "one manifest per Copy"
        );
    }

    #[test]
    fn a_copy_the_host_cannot_offer_is_reported_once_and_only_by_that_host() {
        let op = "dddddddddddddddddddddddddddddddd";
        expect_pull(op, "host", 5, "t", 10);
        let now = Instant::now();
        assert_eq!(take_refused_pull(op, "intruder", now), None);
        assert_eq!(take_refused_pull(op, "host", now + EXPECTED_PULL_TTL * 2), None);
        assert_eq!(take_refused_pull(op, "host", now), Some(5));
        assert_eq!(take_refused_pull(op, "host", now), None);
        assert_eq!(
            take_expected_pull(op, "host", 5, "t", 10),
            Err("unexpected"),
            "no manifest can follow a refusal"
        );
    }

    #[test]
    fn a_newer_local_clipboard_wins_over_the_remote_copy() {
        let op = "cccccccccccccccccccccccccccccccc";
        expect_pull(op, "host", 1, "t", 10);
        assert_eq!(
            take_expected_pull(op, "host", 1, "t", 11),
            Err("clipboard-newer")
        );
        assert_eq!(
            take_expected_pull(op, "host", 1, "t", 10),
            Err("unexpected"),
            "the expectation is spent either way"
        );
    }

    #[test]
    fn the_manifest_and_fetch_streams_carry_no_file_bytes_or_paths() {
        // The offer body is exactly the manifest type: names and sizes.
        let request = DropRequest {
            operation_id: "0123456789abcdef0123456789abcdef".into(),
            files: vec![DropFile {
                name: "a.txt".into(),
                size: 3,
            }],
            point: None,
        };
        let json = serde_json::to_string(&request).unwrap();
        assert!(!json.contains("path"));
        assert!(json.len() < MAX_CONTROL_BODY_BYTES);
    }
}
