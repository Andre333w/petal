//! Pure rules for the lazy ("RDP-style") file clipboard (file transfer,
//! feature 2: pulling files from a remote window).
//!
//! A controller's remote Copy that selects files moves NOTHING. The host keeps
//! a [HostOffer] (local paths, with a TTL) and tells the controller only a
//! manifest (names and sizes). The controller publishes that manifest on its
//! own system clipboard; the bytes of a file are requested ("fetch") only when
//! something actually reads it (a local paste). The host asks its user ONCE per
//! offer, at the first fetch. This module owns everything that can be decided
//! without a room, a clipboard or COM: the host's offer table, the
//! controller's slot table, the FILEGROUPDESCRIPTORW bytes and the blocking
//! read rules of the stream handed to the paste target.
//!
//! It never logs names, paths or contents: failures are closed reason codes.

// The rules are platform-neutral (and tested everywhere); only Windows has a
// file clipboard to drive them, so elsewhere part of this module is unused.
#![cfg_attr(not(target_os = "windows"), allow(dead_code))]

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::remote_file_transfer::{self as rft, DropFile, FileTransferError};

/// How long an offer (the host's local paths, the controller's manifest) stays
/// alive without any use. Counted from the last read of any of its files, so a
/// long paste never expires under way.
pub(crate) const HOST_OFFER_TTL: Duration = Duration::from_secs(10 * 60);
/// Consent (30 s) plus the first chunk: how long the first read of a file waits.
pub(crate) const FIRST_CHUNK_WAIT: Duration = Duration::from_secs(60);
/// Once bytes flow, a stream may stall this long between chunks.
pub(crate) const IDLE_WAIT: Duration = Duration::from_secs(30);
/// After the clipboard moved on, a paste that read from the offer this recently
/// is still running (Explorer keeps our object between files).
pub(crate) const PASTE_LINGER: Duration = Duration::from_secs(30);
/// Chunks buffered between the network and the paste target (backpressure).
pub(crate) const SLOT_QUEUE_CHUNKS: usize = 8;

const FD_FILESIZE: u32 = 0x0000_0040;
const FD_PROGRESSUI: u32 = 0x0000_4000;
/// sizeof(FILEDESCRIPTORW): no padding, every field is 4-byte aligned.
pub(crate) const FILEDESCRIPTOR_BYTES: usize = 592;
const FILE_NAME_UNITS: usize = 260;

// ----------------------------------------------------------------- wire bodies

/// controller -> host `fetch`: the bytes of one file of an offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct FetchBody {
    pub(crate) operation_id: String,
    pub(crate) index: usize,
    /// Flow control the reader speaks (`1`: it acknowledges what it consumed,
    /// see `file_drop::FLOW_VERSION`). Absent from older controllers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) flow: Option<u32>,
}

/// controller -> host `revoke`: the controller's clipboard no longer holds the offer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct RevokeBody {
    pub(crate) operation_id: String,
}

// ------------------------------------------------------------ descriptor bytes

/// FILEGROUPDESCRIPTORW for a manifest: u32 count, then one 592-byte
/// FILEDESCRIPTORW per file with FD_FILESIZE | FD_PROGRESSUI, the size split
/// into high/low and the name as NUL-terminated UTF-16. Every name goes
/// through [rft::validate_remote_file_name] first; a name that does not fit
/// the 259 UTF-16 units of cFileName refuses the whole manifest.
pub(crate) fn file_group_descriptor(files: &[DropFile]) -> Result<Vec<u8>, FileTransferError> {
    if files.is_empty() {
        return Err(FileTransferError::NoFiles);
    }
    if files.len() > rft::MAX_FILES_PER_REQUEST {
        return Err(FileTransferError::TooManyFiles);
    }
    let mut out = Vec::with_capacity(4 + files.len() * FILEDESCRIPTOR_BYTES);
    out.extend_from_slice(&(files.len() as u32).to_le_bytes());
    for file in files {
        rft::validate_remote_file_name(&file.name)?;
        if file.size > rft::MAX_FILE_BYTES {
            return Err(FileTransferError::FileTooLarge);
        }
        let units: Vec<u16> = file.name.encode_utf16().collect();
        if units.len() >= FILE_NAME_UNITS {
            return Err(FileTransferError::NameTooLong);
        }
        let start = out.len();
        out.extend_from_slice(&(FD_FILESIZE | FD_PROGRESSUI).to_le_bytes());
        // clsid(16) + sizel(8) + pointl(8) + attributes(4) + three FILETIMEs(24)
        out.extend_from_slice(&[0u8; 60]);
        out.extend_from_slice(&((file.size >> 32) as u32).to_le_bytes());
        out.extend_from_slice(&(file.size as u32).to_le_bytes());
        for unit in &units {
            out.extend_from_slice(&unit.to_le_bytes());
        }
        out.resize(start + FILEDESCRIPTOR_BYTES, 0);
    }
    Ok(out)
}

// ------------------------------------------------------------------ host offers

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Consent {
    NotAsked,
    Asked,
    /// Free file transfer answered the question instead of the sharer.
    AskedWithoutQuestion,
    Granted,
    /// Granted by free file transfer: valid only while that mode stays on.
    GrantedWithoutQuestion,
    Denied,
}

/// Files a controller's remote Copy selected on this host. Paths stay here.
#[derive(Debug)]
pub(crate) struct HostOffer {
    pub(crate) operation_id: String,
    pub(crate) controller: String,
    pub(crate) window_id: u32,
    pub(crate) grant_token: String,
    pub(crate) paths: Vec<PathBuf>,
    pub(crate) files: Vec<DropFile>,
    /// The Copy, or the last time a file of the offer was read.
    pub(crate) last_used: Instant,
    /// The controller acknowledges what it reads (from its latest fetch).
    pub(crate) flow: bool,
    pub(crate) consent: Consent,
    /// Indices fetched while the one question is still open.
    pub(crate) waiting: Vec<usize>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum FetchDecision {
    /// Consent was given: stream this file.
    Send {
        path: PathBuf,
        size: u64,
    },
    /// First fetch of the offer: ask the user once, with this list.
    AskConsent {
        files: Vec<DropFile>,
    },
    /// The question is already open; the index is queued behind it.
    WaitForConsent,
    Refuse(&'static str),
}

/// At most one offer per controller: a newer Copy replaces the older offer.
#[derive(Debug, Default)]
pub(crate) struct HostOffers {
    by_controller: HashMap<String, HostOffer>,
}

impl HostOffers {
    fn purge(&mut self, now: Instant) {
        self.by_controller
            .retain(|_, o| now.saturating_duration_since(o.last_used) < HOST_OFFER_TTL);
    }

    /// Store a fresh offer; returns the operation id it replaced, if any.
    pub(crate) fn insert(&mut self, offer: HostOffer, now: Instant) -> Option<String> {
        self.purge(now);
        self.by_controller
            .insert(offer.controller.clone(), offer)
            .map(|old| old.operation_id)
    }

    pub(crate) fn fetch(
        &mut self,
        operation_id: &str,
        controller: &str,
        window_id: u32,
        grant_token: &str,
        index: usize,
        now: Instant,
    ) -> FetchDecision {
        self.purge(now);
        let Some(offer) = self.by_controller.get_mut(controller) else {
            return FetchDecision::Refuse("offer-expired");
        };
        if offer.operation_id != operation_id
            || offer.window_id != window_id
            || offer.grant_token != grant_token
        {
            return FetchDecision::Refuse("offer-expired");
        }
        let (Some(path), Some(file)) = (offer.paths.get(index), offer.files.get(index)) else {
            return FetchDecision::Refuse("unknown-file");
        };
        offer.last_used = now;
        match offer.consent {
            Consent::Denied => FetchDecision::Refuse("consent-denied"),
            Consent::Granted | Consent::GrantedWithoutQuestion => FetchDecision::Send {
                path: path.clone(),
                size: file.size,
            },
            Consent::Asked | Consent::AskedWithoutQuestion => {
                if !offer.waiting.contains(&index) {
                    offer.waiting.push(index);
                }
                FetchDecision::WaitForConsent
            }
            Consent::NotAsked => {
                offer.consent = Consent::Asked;
                offer.waiting.push(index);
                FetchDecision::AskConsent {
                    files: offer.files.clone(),
                }
            }
        }
    }

    /// A file of the offer is being read: keep the offer alive.
    pub(crate) fn touch(&mut self, operation_id: &str, controller: &str, now: Instant) {
        if let Some(offer) = self.owned(operation_id, controller) {
            offer.last_used = now;
        }
    }

    /// Does the controller of this offer speak flow control?
    pub(crate) fn set_flow(&mut self, operation_id: &str, controller: &str, flow: bool) {
        if let Some(offer) = self.owned(operation_id, controller) {
            offer.flow = flow;
        }
    }

    pub(crate) fn flow(&self, operation_id: &str, controller: &str) -> bool {
        self.by_controller
            .get(controller)
            .is_some_and(|o| o.operation_id == operation_id && o.flow)
    }

    /// The paste let go of a file while the question was still open.
    pub(crate) fn cancel_waiting(&mut self, operation_id: &str, controller: &str, index: usize) {
        if let Some(offer) = self.owned(operation_id, controller) {
            offer.waiting.retain(|i| *i != index);
        }
    }

    fn owned(&mut self, operation_id: &str, controller: &str) -> Option<&mut HostOffer> {
        self.by_controller
            .get_mut(controller)
            .filter(|o| o.operation_id == operation_id)
    }

    /// The user allowed the offer: returns what the queued fetches need sent.
    pub(crate) fn grant(&mut self, operation_id: &str) -> Vec<(usize, PathBuf, u64)> {
        let Some(offer) = self
            .by_controller
            .values_mut()
            .find(|o| o.operation_id == operation_id)
        else {
            return Vec::new();
        };
        offer.consent = match offer.consent {
            Consent::AskedWithoutQuestion => Consent::GrantedWithoutQuestion,
            _ => Consent::Granted,
        };
        std::mem::take(&mut offer.waiting)
            .into_iter()
            .filter_map(|i| Some((i, offer.paths.get(i)?.clone(), offer.files.get(i)?.size)))
            .collect()
    }

    /// Free file transfer answers the open question of this offer.
    pub(crate) fn answer_without_question(&mut self, operation_id: &str) {
        if let Some(offer) = self
            .by_controller
            .values_mut()
            .find(|o| o.operation_id == operation_id && o.consent == Consent::Asked)
        {
            offer.consent = Consent::AskedWithoutQuestion;
        }
    }

    /// Free file transfer is off for this offer's share: a consent it gave
    /// without asking ends, so the next read asks the sharer. A consent the
    /// sharer gave by clicking stays.
    pub(crate) fn end_consent_without_question(&mut self, operation_id: &str) {
        if let Some(offer) = self.by_controller.values_mut().find(|o| {
            o.operation_id == operation_id && o.consent == Consent::GrantedWithoutQuestion
        }) {
            offer.consent = Consent::NotAsked;
        }
    }

    /// The user refused or the question timed out: final for this offer.
    pub(crate) fn deny(&mut self, operation_id: &str) -> bool {
        match self
            .by_controller
            .values_mut()
            .find(|o| o.operation_id == operation_id)
        {
            Some(offer) => {
                offer.consent = Consent::Denied;
                offer.waiting.clear();
                true
            }
            None => false,
        }
    }

    /// (controller, window, grant token) of a live offer.
    pub(crate) fn owner_of(&self, operation_id: &str) -> Option<(String, u32, String)> {
        self.by_controller
            .values()
            .find(|o| o.operation_id == operation_id)
            .map(|o| (o.controller.clone(), o.window_id, o.grant_token.clone()))
    }

    pub(crate) fn revoke(&mut self, operation_id: &str, controller: &str) -> bool {
        match self.by_controller.get(controller) {
            Some(o) if o.operation_id == operation_id => {
                self.by_controller.remove(controller);
                true
            }
            _ => false,
        }
    }

    pub(crate) fn clear_controller(&mut self, controller: &str) {
        self.by_controller.remove(controller);
    }

    pub(crate) fn clear(&mut self) {
        self.by_controller.clear();
    }

    pub(crate) fn len(&self) -> usize {
        self.by_controller.len()
    }
}

// ------------------------------------------------------------ host sends

/// One file of one offer to one controller: (controller, offer, index).
pub(crate) type SendKey = (String, String, usize);

#[derive(Debug)]
pub(crate) enum BeginSend {
    /// Nothing else sends this file; stop once the flag is set.
    Started(Arc<AtomicBool>),
    /// A cancelled send of the same file has not stopped yet: try again soon.
    Stopping,
    /// The same file is already on its way to this controller.
    Busy,
}

/// Pulled files on their way out. Acknowledgements and cancels name a file,
/// not a send, so there is never more than one send of the same file at once.
#[derive(Debug, Default)]
pub(crate) struct ActiveSends {
    by_file: HashMap<SendKey, Arc<AtomicBool>>,
}

impl ActiveSends {
    pub(crate) fn begin(&mut self, key: &SendKey) -> BeginSend {
        match self.by_file.get(key) {
            Some(cancelled) if cancelled.load(Ordering::Relaxed) => BeginSend::Stopping,
            Some(_) => BeginSend::Busy,
            None => {
                let cancelled = Arc::new(AtomicBool::new(false));
                self.by_file.insert(key.clone(), cancelled.clone());
                BeginSend::Started(cancelled)
            }
        }
    }

    pub(crate) fn end(&mut self, key: &SendKey) {
        self.by_file.remove(key);
    }

    /// Stop every send `which` picks; true if there was one.
    pub(crate) fn cancel(&self, which: impl Fn(&SendKey) -> bool) -> bool {
        let mut any = false;
        for (_, cancelled) in self.by_file.iter().filter(|(key, _)| which(key)) {
            cancelled.store(true, Ordering::Relaxed);
            any = true;
        }
        any
    }
}

// ------------------------------------------------------ controller offer + slots

/// The manifest this controller published on its clipboard.
#[derive(Debug, Clone)]
pub(crate) struct ControllerOffer {
    pub(crate) operation_id: String,
    pub(crate) owner: String,
    pub(crate) window_id: u32,
    pub(crate) grant_token: String,
    pub(crate) files: Vec<DropFile>,
    /// The Copy, or the last time a file of the offer was read.
    pub(crate) last_used: Instant,
}

/// The controller's current offer and the reads waiting for file bytes.
/// `T` is the sink a waiting read listens on (a channel in production).
#[derive(Debug)]
pub(crate) struct ControllerOffers<T> {
    current: Option<ControllerOffer>,
    slots: HashMap<usize, T>,
    /// Last time a paste read from the current offer; None until one does.
    last_read: Option<Instant>,
}

impl<T> Default for ControllerOffers<T> {
    fn default() -> Self {
        Self {
            current: None,
            slots: HashMap::new(),
            last_read: None,
        }
    }
}

impl<T> ControllerOffers<T> {
    /// A newer offer replaces the old one; the old offer's waiting reads are
    /// returned so they can be failed.
    pub(crate) fn set(&mut self, offer: ControllerOffer) -> Vec<T> {
        self.current = Some(offer);
        self.last_read = None;
        self.slots.drain().map(|(_, t)| t).collect()
    }

    pub(crate) fn current(&self, now: Instant) -> Option<&ControllerOffer> {
        self.current
            .as_ref()
            .filter(|o| now.saturating_duration_since(o.last_used) < HOST_OFFER_TTL)
    }

    /// A paste is reading a file of this offer: keep the offer alive.
    pub(crate) fn note_read(&mut self, operation_id: &str, now: Instant) {
        if let Some(offer) = self.current.as_mut().filter(|o| o.operation_id == operation_id) {
            offer.last_used = now;
            self.last_read = Some(now);
        }
    }

    /// Is a paste of this offer still running? (A read is waiting, or one
    /// happened within [PASTE_LINGER].)
    pub(crate) fn in_use(&self, operation_id: &str, now: Instant) -> bool {
        self.current.as_ref().is_some_and(|o| o.operation_id == operation_id)
            && (!self.slots.is_empty()
                || self
                    .last_read
                    .is_some_and(|at| now.saturating_duration_since(at) < PASTE_LINGER))
    }

    /// Register a read of file `index`; one read per file at a time.
    pub(crate) fn begin_slot(
        &mut self,
        operation_id: &str,
        index: usize,
        sink: T,
        now: Instant,
    ) -> Result<ControllerOffer, &'static str> {
        let offer = self
            .current(now)
            .filter(|o| o.operation_id == operation_id)
            .cloned()
            .ok_or("offer-expired")?;
        if index >= offer.files.len() {
            return Err("unknown-file");
        }
        if self.slots.contains_key(&index) {
            return Err("busy");
        }
        self.slots.insert(index, sink);
        self.note_read(operation_id, now);
        Ok(offer)
    }

    /// An incoming file stream claims the waiting read of its index. The
    /// declared length must equal the manifest size.
    pub(crate) fn take_slot(
        &mut self,
        operation_id: &str,
        owner: &str,
        index: usize,
        grant_token: &str,
        declared: u64,
        now: Instant,
    ) -> Result<T, FileTransferError> {
        let offer = self
            .current(now)
            .filter(|o| {
                o.operation_id == operation_id && o.owner == owner && o.grant_token == grant_token
            })
            .ok_or(FileTransferError::UnknownFile)?;
        let size = offer
            .files
            .get(index)
            .ok_or(FileTransferError::UnknownFile)?
            .size;
        if !self.slots.contains_key(&index) {
            return Err(FileTransferError::UnknownFile);
        }
        if size != declared {
            return Err(FileTransferError::SizeMismatch);
        }
        self.slots
            .remove(&index)
            .ok_or(FileTransferError::UnknownFile)
    }

    /// Is a stream for this file wanted (without claiming it)?
    pub(crate) fn wants(
        &self,
        operation_id: &str,
        owner: &str,
        index: usize,
        now: Instant,
    ) -> bool {
        self.current(now)
            .is_some_and(|o| o.operation_id == operation_id && o.owner == owner)
            && self.slots.contains_key(&index)
    }

    pub(crate) fn cancel_slot(&mut self, index: usize) -> Option<T> {
        self.slots.remove(&index)
    }

    pub(crate) fn take_one(&mut self, index: usize) -> Option<T> {
        self.slots.remove(&index)
    }

    /// Forget the offer (if it is `operation_id`, or any when None).
    pub(crate) fn clear(&mut self, operation_id: Option<&str>) -> Vec<T> {
        match (&self.current, operation_id) {
            (Some(o), Some(id)) if o.operation_id != id => Vec::new(),
            (None, _) => Vec::new(),
            _ => {
                self.current = None;
                self.slots.drain().map(|(_, t)| t).collect()
            }
        }
    }

    pub(crate) fn drain_slots(&mut self) -> Vec<T> {
        self.slots.drain().map(|(_, t)| t).collect()
    }
}

// ------------------------------------------------------------ the blocking read

/// What a waiting read hears from the network side.
#[derive(Debug)]
pub(crate) enum SlotMsg {
    Chunk(Vec<u8>),
    End,
    Failed(&'static str),
}

#[derive(Debug)]
pub(crate) enum SourceEvent {
    Chunk(Vec<u8>),
    End,
    Failed(&'static str),
    TimedOut,
}

/// Where a [FetchStream] gets its bytes. Production: a bounded channel that
/// the network task feeds; tests: a script.
pub(crate) trait ChunkSource {
    /// Ask for the file's bytes (sends the fetch request). Called once, on
    /// the first read that needs data.
    fn start(&mut self) -> Result<(), &'static str>;
    /// Wait up to `wait` for the next event.
    fn next(&mut self, wait: Duration) -> SourceEvent;
    /// The reader went away before the end: stop caring about the rest.
    fn cancel(&mut self);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReadFailure {
    /// The host (or our side) refused or broke the transfer; closed code.
    Refused(&'static str),
    /// No consent answer / no bytes in time.
    TimedOut,
    /// The stream delivered other than exactly the declared size.
    SizeMismatch,
}

impl ReadFailure {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Refused(code) => code,
            Self::TimedOut => "timed-out",
            Self::SizeMismatch => "size-mismatch",
        }
    }
}

/// The stream a paste target reads one remote file from. Reads block (the
/// caller is a COM stream method) but never forever: the first byte may take
/// the consent wait, later gaps at most [IDLE_WAIT]; a refusal, a timeout, a
/// broken transfer or a wrong byte count is an error, never a hang.
#[derive(Debug)]
pub(crate) struct FetchStream<S: ChunkSource> {
    source: S,
    size: u64,
    delivered: u64,
    received: u64,
    chunk: Vec<u8>,
    chunk_off: usize,
    started: bool,
    /// Our own request is out: there is something to cancel.
    requested: bool,
    first_wait: Duration,
    idle_wait: Duration,
    failed: Option<ReadFailure>,
}

impl<S: ChunkSource> FetchStream<S> {
    pub(crate) fn new(source: S, size: u64) -> Self {
        Self::with_waits(source, size, FIRST_CHUNK_WAIT, IDLE_WAIT)
    }

    pub(crate) fn with_waits(
        source: S,
        size: u64,
        first_wait: Duration,
        idle_wait: Duration,
    ) -> Self {
        Self {
            source,
            size,
            delivered: 0,
            received: 0,
            chunk: Vec::new(),
            chunk_off: 0,
            started: false,
            requested: false,
            first_wait,
            idle_wait,
            failed: None,
        }
    }

    pub(crate) fn size(&self) -> u64 {
        self.size
    }

    pub(crate) fn position(&self) -> u64 {
        self.delivered
    }

    fn fail(&mut self, failure: ReadFailure) -> Result<usize, ReadFailure> {
        self.failed = Some(failure);
        Err(failure)
    }

    /// Fill `out` with at least one byte, or return 0 at the exact end.
    pub(crate) fn read(&mut self, out: &mut [u8]) -> Result<usize, ReadFailure> {
        if let Some(failure) = self.failed {
            return Err(failure);
        }
        if out.is_empty() || self.delivered >= self.size {
            return Ok(0);
        }
        if !self.started {
            self.started = true;
            if let Err(code) = self.source.start() {
                return self.fail(ReadFailure::Refused(code));
            }
            self.requested = true;
        }
        loop {
            if self.chunk_off < self.chunk.len() {
                let n = out.len().min(self.chunk.len() - self.chunk_off);
                out[..n].copy_from_slice(&self.chunk[self.chunk_off..self.chunk_off + n]);
                self.chunk_off += n;
                self.delivered += n as u64;
                return Ok(n);
            }
            let wait = if self.received == 0 {
                self.first_wait
            } else {
                self.idle_wait
            };
            match self.source.next(wait) {
                SourceEvent::Chunk(bytes) => {
                    if self.received.saturating_add(bytes.len() as u64) > self.size {
                        return self.fail(ReadFailure::SizeMismatch);
                    }
                    self.received += bytes.len() as u64;
                    self.chunk = bytes;
                    self.chunk_off = 0;
                }
                SourceEvent::End => return self.fail(ReadFailure::SizeMismatch),
                SourceEvent::Failed(code) => {
                    // The host refused this read because another one of the
                    // same file is running: a cancel from us would stop that one.
                    self.requested &= code != "busy";
                    return self.fail(ReadFailure::Refused(code));
                }
                SourceEvent::TimedOut => return self.fail(ReadFailure::TimedOut),
            }
        }
    }
}

impl<S: ChunkSource> Drop for FetchStream<S> {
    fn drop(&mut self) {
        // Released before the end, after a refusal or after a timeout alike:
        // free the read and tell the host to stop sending the rest. A read
        // that never got its request out ("busy") must not touch the read of
        // the same file that did.
        if self.requested && self.delivered < self.size {
            self.source.cancel();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    const OP: &str = "0123456789abcdef0123456789abcdef";

    fn file(name: &str, size: u64) -> DropFile {
        DropFile {
            name: name.to_string(),
            size,
        }
    }

    fn host_offer(controller: &str, op: &str, now: Instant) -> HostOffer {
        HostOffer {
            operation_id: op.to_string(),
            controller: controller.to_string(),
            window_id: 7,
            grant_token: "tok".to_string(),
            paths: vec![PathBuf::from("a"), PathBuf::from("b")],
            files: vec![file("a.txt", 3), file("b.txt", 4)],
            last_used: now,
            flow: false,
            consent: Consent::NotAsked,
            waiting: Vec::new(),
        }
    }

    // ---- descriptor

    fn u32_at(bytes: &[u8], at: usize) -> u32 {
        u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
    }

    #[test]
    fn descriptor_bytes_follow_the_filegroupdescriptorw_layout() {
        let big = rft::MAX_FILE_BYTES;
        let bytes = file_group_descriptor(&[file("a.txt", 3), file("zażółć.bin", big)]).unwrap();
        assert_eq!(bytes.len(), 4 + 2 * FILEDESCRIPTOR_BYTES);
        assert_eq!(u32_at(&bytes, 0), 2);
        let first = 4;
        assert_eq!(u32_at(&bytes, first), FD_FILESIZE | FD_PROGRESSUI);
        assert_eq!(u32_at(&bytes, first + 64), 0, "size high");
        assert_eq!(u32_at(&bytes, first + 68), 3, "size low");
        assert_eq!(&bytes[first + 72..first + 72 + 10], b"a\0.\0t\0x\0t\0");
        assert!(bytes[first + 72 + 10..first + FILEDESCRIPTOR_BYTES]
            .iter()
            .all(|b| *b == 0));
        let second = 4 + FILEDESCRIPTOR_BYTES;
        assert_eq!(u32_at(&bytes, second + 64), 0, "files stay below 4 GiB");
        assert_eq!(u32_at(&bytes, second + 68), rft::MAX_FILE_BYTES as u32);
        let name: Vec<u16> = bytes[second + 72..second + 72 + 20]
            .chunks(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        assert_eq!(String::from_utf16(&name).unwrap(), "zażółć.bin");
    }

    #[test]
    fn descriptor_refuses_hostile_or_unfit_manifests() {
        assert_eq!(file_group_descriptor(&[]), Err(FileTransferError::NoFiles));
        assert_eq!(
            file_group_descriptor(&[file("../evil", 1)]),
            Err(FileTransferError::NameHasSeparator)
        );
        assert_eq!(
            file_group_descriptor(&[file("C:evil", 1)]),
            Err(FileTransferError::NameHasSeparator)
        );
        assert_eq!(
            file_group_descriptor(&[file("CON", 1)]),
            Err(FileTransferError::NameReservedOnWindows)
        );
        assert_eq!(
            file_group_descriptor(&[file("a", rft::MAX_FILE_BYTES + 1)]),
            Err(FileTransferError::FileTooLarge)
        );
        // the longest valid names fit cFileName
        assert!(file_group_descriptor(&[file(&"a".repeat(255), 1)]).is_ok());
        assert!(file_group_descriptor(&[file(&"ą".repeat(127), 1)]).is_ok());
    }

    // ---- host offers

    #[test]
    fn the_first_fetch_asks_once_and_later_ones_wait_behind_the_question() {
        let now = Instant::now();
        let mut offers = HostOffers::default();
        assert_eq!(offers.insert(host_offer("c", OP, now), now), None);
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 1, now),
            FetchDecision::AskConsent {
                files: vec![file("a.txt", 3), file("b.txt", 4)]
            }
        );
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 0, now),
            FetchDecision::WaitForConsent
        );
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 0, now),
            FetchDecision::WaitForConsent,
            "same index twice queues once"
        );
        let mut sent = offers.grant(OP);
        sent.sort();
        assert_eq!(
            sent,
            vec![(0, PathBuf::from("a"), 3), (1, PathBuf::from("b"), 4)]
        );
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 1, now),
            FetchDecision::Send {
                path: PathBuf::from("b"),
                size: 4
            },
            "no second question after consent"
        );
    }

    #[test]
    fn a_consent_from_free_transfer_ends_with_the_mode_but_a_click_stays() {
        let now = Instant::now();
        let mut offers = HostOffers::default();
        offers.insert(host_offer("c", OP, now), now);
        assert!(matches!(
            offers.fetch(OP, "c", 7, "tok", 0, now),
            FetchDecision::AskConsent { .. }
        ));
        offers.answer_without_question(OP);
        assert_eq!(offers.grant(OP).len(), 1);
        assert!(matches!(
            offers.fetch(OP, "c", 7, "tok", 1, now),
            FetchDecision::Send { .. }
        ), "still on: no question");
        // The sharer turned free transfer off: the next read asks again.
        offers.end_consent_without_question(OP);
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 1, now),
            FetchDecision::AskConsent {
                files: vec![file("a.txt", 3), file("b.txt", 4)]
            }
        );
        assert_eq!(offers.grant(OP).len(), 1, "a click grants for good");
        offers.end_consent_without_question(OP);
        assert!(matches!(
            offers.fetch(OP, "c", 7, "tok", 0, now),
            FetchDecision::Send { .. }
        ));
    }

    #[test]
    fn a_denied_offer_stays_denied() {
        let now = Instant::now();
        let mut offers = HostOffers::default();
        offers.insert(host_offer("c", OP, now), now);
        let _ = offers.fetch(OP, "c", 7, "tok", 0, now);
        assert!(offers.deny(OP));
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 0, now),
            FetchDecision::Refuse("consent-denied")
        );
        assert!(offers.grant(OP).is_empty(), "nothing queued after a denial");
        assert!(!offers.deny("ffffffffffffffffffffffffffffffff"));
    }

    #[test]
    fn a_fetch_must_match_the_offer_controller_window_and_token() {
        let now = Instant::now();
        let mut offers = HostOffers::default();
        offers.insert(host_offer("c", OP, now), now);
        let refused = FetchDecision::Refuse("offer-expired");
        assert_eq!(offers.fetch(OP, "intruder", 7, "tok", 0, now), refused);
        assert_eq!(offers.fetch(OP, "c", 8, "tok", 0, now), refused);
        assert_eq!(offers.fetch(OP, "c", 7, "stale", 0, now), refused);
        assert_eq!(
            offers.fetch("ffffffffffffffffffffffffffffffff", "c", 7, "tok", 0, now),
            refused
        );
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 9, now),
            FetchDecision::Refuse("unknown-file")
        );
    }

    #[test]
    fn offers_expire_and_a_newer_offer_replaces_the_older_one() {
        let now = Instant::now();
        let mut offers = HostOffers::default();
        offers.insert(host_offer("c", OP, now), now);
        let later = now + HOST_OFFER_TTL - Duration::from_secs(1);
        assert!(matches!(
            offers.fetch(OP, "c", 7, "tok", 0, later),
            FetchDecision::AskConsent { .. }
        ));
        let expired = later + HOST_OFFER_TTL;
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 0, expired),
            FetchDecision::Refuse("offer-expired")
        );
        assert_eq!(offers.len(), 0, "expired offers are forgotten");
        let second = "11111111111111111111111111111111";
        offers.insert(host_offer("c", OP, now), now);
        assert_eq!(
            offers.insert(host_offer("c", second, now), now),
            Some(OP.to_string())
        );
        assert_eq!(
            offers.fetch(OP, "c", 7, "tok", 0, now),
            FetchDecision::Refuse("offer-expired"),
            "the older Copy's offer is gone"
        );
        offers.insert(host_offer("other", OP, now), now);
        assert_eq!(offers.len(), 2, "offers are per controller");
    }

    #[test]
    fn revoke_and_clearing_forget_offers() {
        let now = Instant::now();
        let mut offers = HostOffers::default();
        offers.insert(host_offer("c", OP, now), now);
        assert!(!offers.revoke(OP, "intruder"));
        assert!(!offers.revoke("ffffffffffffffffffffffffffffffff", "c"));
        assert_eq!(offers.owner_of(OP), Some(("c".into(), 7, "tok".into())));
        assert!(offers.revoke(OP, "c"));
        assert_eq!(offers.owner_of(OP), None);
        offers.insert(host_offer("c", OP, now), now);
        offers.insert(host_offer("d", OP, now), now);
        offers.clear_controller("c");
        assert_eq!(offers.len(), 1);
        offers.clear();
        assert_eq!(offers.len(), 0);
    }

    // ---- controller offer + slots

    fn controller_offer(now: Instant) -> ControllerOffer {
        ControllerOffer {
            operation_id: OP.into(),
            owner: "host".into(),
            window_id: 7,
            grant_token: "tok".into(),
            files: vec![file("a.txt", 3), file("b.txt", 4)],
            last_used: now,
        }
    }

    #[test]
    fn one_read_per_file_and_streams_must_match_the_manifest() {
        let now = Instant::now();
        let mut offers: ControllerOffers<&'static str> = ControllerOffers::default();
        assert_eq!(
            offers.begin_slot(OP, 0, "x", now).map(|_| ()),
            Err("offer-expired")
        );
        offers.set(controller_offer(now));
        assert_eq!(
            offers.begin_slot("nope", 0, "x", now).map(|_| ()),
            Err("offer-expired")
        );
        assert_eq!(
            offers.begin_slot(OP, 5, "x", now).map(|_| ()),
            Err("unknown-file")
        );
        assert!(offers.begin_slot(OP, 0, "first", now).is_ok());
        assert_eq!(
            offers.begin_slot(OP, 0, "second", now).map(|_| ()),
            Err("busy")
        );
        assert!(offers.wants(OP, "host", 0, now));
        assert!(!offers.wants(OP, "intruder", 0, now));
        assert!(!offers.wants(OP, "host", 1, now));
        assert_eq!(
            offers.take_slot(OP, "intruder", 0, "tok", 3, now),
            Err(FileTransferError::UnknownFile)
        );
        assert_eq!(
            offers.take_slot(OP, "host", 0, "stale", 3, now),
            Err(FileTransferError::UnknownFile)
        );
        assert_eq!(
            offers.take_slot(OP, "host", 1, "tok", 4, now),
            Err(FileTransferError::UnknownFile),
            "nobody is reading file 1"
        );
        assert_eq!(
            offers.take_slot(OP, "host", 0, "tok", 99, now),
            Err(FileTransferError::SizeMismatch)
        );
        assert_eq!(offers.take_slot(OP, "host", 0, "tok", 3, now), Ok("first"));
        assert_eq!(
            offers.take_slot(OP, "host", 0, "tok", 3, now),
            Err(FileTransferError::UnknownFile),
            "one stream per read"
        );
    }

    #[test]
    fn a_newer_or_cleared_offer_fails_the_waiting_reads() {
        let now = Instant::now();
        let mut offers: ControllerOffers<u8> = ControllerOffers::default();
        offers.set(controller_offer(now));
        offers.begin_slot(OP, 0, 10, now).unwrap();
        offers.begin_slot(OP, 1, 11, now).unwrap();
        let mut dropped = offers.set(ControllerOffer {
            operation_id: "11111111111111111111111111111111".into(),
            ..controller_offer(now)
        });
        dropped.sort();
        assert_eq!(dropped, vec![10, 11]);
        assert!(
            offers.clear(Some(OP)).is_empty(),
            "other offer id: untouched"
        );
        assert!(offers.current(now).is_some());
        offers
            .begin_slot("11111111111111111111111111111111", 0, 12, now)
            .unwrap();
        assert_eq!(offers.clear(None), vec![12]);
        assert!(offers.current(now).is_none());
        let late = now + HOST_OFFER_TTL;
        offers.set(controller_offer(now));
        assert!(offers.current(late).is_none(), "TTL");
    }

    // ---- the blocking read

    #[derive(Default)]
    struct Script {
        events: VecDeque<SourceEvent>,
        start_error: Option<&'static str>,
        log: Arc<Mutex<Vec<&'static str>>>,
        waits: Arc<Mutex<Vec<Duration>>>,
    }

    impl ChunkSource for Script {
        fn start(&mut self) -> Result<(), &'static str> {
            self.log.lock().unwrap().push("start");
            self.start_error.map_or(Ok(()), Err)
        }
        fn next(&mut self, wait: Duration) -> SourceEvent {
            self.waits.lock().unwrap().push(wait);
            self.events.pop_front().unwrap_or(SourceEvent::TimedOut)
        }
        fn cancel(&mut self) {
            self.log.lock().unwrap().push("cancel");
        }
    }

    fn script(events: Vec<SourceEvent>) -> Script {
        Script {
            events: events.into(),
            ..Script::default()
        }
    }

    fn drain<S: ChunkSource>(s: &mut FetchStream<S>) -> Result<Vec<u8>, ReadFailure> {
        let mut all = Vec::new();
        let mut buf = [0u8; 4];
        loop {
            let n = s.read(&mut buf)?;
            if n == 0 {
                return Ok(all);
            }
            all.extend_from_slice(&buf[..n]);
        }
    }

    #[test]
    fn the_stream_delivers_exactly_the_declared_bytes() {
        let src = script(vec![
            SourceEvent::Chunk(b"hel".to_vec()),
            SourceEvent::Chunk(b"lo wor".to_vec()),
            SourceEvent::Chunk(b"ld".to_vec()),
            SourceEvent::End,
        ]);
        let log = src.log.clone();
        let waits = src.waits.clone();
        let mut s = FetchStream::new(src, 11);
        assert_eq!(drain(&mut s).unwrap(), b"hello world");
        assert_eq!(s.position(), 11);
        assert_eq!(s.read(&mut [0u8; 4]), Ok(0), "stays at the end");
        assert_eq!(*log.lock().unwrap(), vec!["start"], "fetch asked once");
        assert_eq!(
            waits.lock().unwrap()[0],
            FIRST_CHUNK_WAIT,
            "the first wait includes the consent question"
        );
        assert_eq!(waits.lock().unwrap()[1], IDLE_WAIT);
        drop(s);
        assert_eq!(
            *log.lock().unwrap(),
            vec!["start"],
            "finished: nothing to cancel"
        );
    }

    #[test]
    fn nothing_is_requested_until_the_first_read_and_empty_files_never_are() {
        let src = script(vec![]);
        let log = src.log.clone();
        let s = FetchStream::new(src, 5);
        assert!(log.lock().unwrap().is_empty(), "lazy: no read, no request");
        drop(s);
        assert!(log.lock().unwrap().is_empty());
        let src = script(vec![]);
        let log = src.log.clone();
        let mut empty = FetchStream::new(src, 0);
        assert_eq!(empty.read(&mut [0u8; 4]), Ok(0));
        assert!(log.lock().unwrap().is_empty());
    }

    #[test]
    fn refusal_timeout_and_broken_transfers_are_errors_not_hangs() {
        let mut s = FetchStream::new(script(vec![SourceEvent::Failed("consent-denied")]), 5);
        assert_eq!(
            s.read(&mut [0u8; 4]),
            Err(ReadFailure::Refused("consent-denied"))
        );
        assert_eq!(
            s.read(&mut [0u8; 4]),
            Err(ReadFailure::Refused("consent-denied")),
            "sticky"
        );
        let mut s = FetchStream::new(script(vec![]), 5);
        assert_eq!(s.read(&mut [0u8; 4]), Err(ReadFailure::TimedOut));
        let mut s = FetchStream::new(
            script(vec![
                SourceEvent::Chunk(b"ab".to_vec()),
                SourceEvent::TimedOut,
            ]),
            5,
        );
        assert_eq!(s.read(&mut [0u8; 8]), Ok(2));
        assert_eq!(s.read(&mut [0u8; 8]), Err(ReadFailure::TimedOut));
        let mut src = script(vec![]);
        src.start_error = Some("not-in-room");
        let mut s = FetchStream::new(src, 5);
        assert_eq!(
            s.read(&mut [0u8; 4]),
            Err(ReadFailure::Refused("not-in-room"))
        );
        assert_eq!(ReadFailure::TimedOut.code(), "timed-out");
    }

    #[test]
    fn too_few_or_too_many_bytes_is_an_error() {
        let mut s = FetchStream::new(
            script(vec![SourceEvent::Chunk(b"abc".to_vec()), SourceEvent::End]),
            5,
        );
        assert_eq!(drain(&mut s), Err(ReadFailure::SizeMismatch), "short");
        let mut s = FetchStream::new(script(vec![SourceEvent::Chunk(b"abcdef".to_vec())]), 5);
        assert_eq!(
            s.read(&mut [0u8; 8]),
            Err(ReadFailure::SizeMismatch),
            "long"
        );
        let mut s = FetchStream::new(
            script(vec![
                SourceEvent::Chunk(b"abcd".to_vec()),
                SourceEvent::Chunk(b"ef".to_vec()),
            ]),
            5,
        );
        assert_eq!(
            drain(&mut s),
            Err(ReadFailure::SizeMismatch),
            "overflow in a later chunk"
        );
    }

    #[test]
    fn releasing_the_stream_early_cancels_the_rest() {
        let src = script(vec![SourceEvent::Chunk(b"abc".to_vec())]);
        let log = src.log.clone();
        let mut s = FetchStream::new(src, 10);
        assert_eq!(s.read(&mut [0u8; 2]), Ok(2));
        drop(s);
        assert_eq!(*log.lock().unwrap(), vec!["start", "cancel"]);
    }

    #[test]
    fn a_timed_out_or_broken_read_still_releases_its_request() {
        let src = script(vec![]);
        let log = src.log.clone();
        let mut s = FetchStream::new(src, 10);
        assert_eq!(s.read(&mut [0u8; 4]), Err(ReadFailure::TimedOut));
        drop(s);
        assert_eq!(*log.lock().unwrap(), vec!["start", "cancel"], "timed out");
        let src = script(vec![SourceEvent::Chunk(b"ab".to_vec()), SourceEvent::End]);
        let log = src.log.clone();
        let mut s = FetchStream::new(src, 10);
        assert_eq!(drain(&mut s), Err(ReadFailure::SizeMismatch));
        drop(s);
        assert_eq!(*log.lock().unwrap(), vec!["start", "cancel"], "short stream");
        let src = script(vec![SourceEvent::Chunk(b"abc".to_vec())]);
        let log = src.log.clone();
        let mut s = FetchStream::new(src, 3);
        assert_eq!(drain(&mut s).map(|v| v.len()), Ok(3));
        drop(s);
        assert_eq!(*log.lock().unwrap(), vec!["start"], "complete: nothing to cancel");
    }

    #[test]
    fn a_read_that_never_got_its_request_out_cancels_nothing() {
        let mut src = script(vec![]);
        src.start_error = Some("busy");
        let log = src.log.clone();
        let mut s = FetchStream::new(src, 10);
        assert_eq!(s.read(&mut [0u8; 4]), Err(ReadFailure::Refused("busy")));
        drop(s);
        assert_eq!(*log.lock().unwrap(), vec!["start"], "the other read of the file goes on");
        let src = script(vec![SourceEvent::Failed("busy")]);
        let log = src.log.clone();
        let mut s = FetchStream::new(src, 10);
        assert_eq!(s.read(&mut [0u8; 4]), Err(ReadFailure::Refused("busy")));
        drop(s);
        assert_eq!(*log.lock().unwrap(), vec!["start"], "refused by the host as busy");
    }

    #[test]
    fn reading_keeps_an_offer_alive_on_both_sides() {
        let now = Instant::now();
        let min = |m: u64| now + Duration::from_secs(m * 60);
        let mut host = HostOffers::default();
        host.insert(host_offer("c", OP, now), now);
        let _ = host.fetch(OP, "c", 7, "tok", 0, min(9));
        host.grant(OP);
        host.touch(OP, "c", min(18));
        host.touch(OP, "intruder", min(40));
        assert!(matches!(
            host.fetch(OP, "c", 7, "tok", 1, min(27)),
            FetchDecision::Send { .. }
        ));
        assert_eq!(
            host.fetch(OP, "c", 7, "tok", 1, min(37)),
            FetchDecision::Refuse("offer-expired"),
            "ten idle minutes still end it"
        );

        let mut viewer: ControllerOffers<&'static str> = ControllerOffers::default();
        viewer.set(controller_offer(now));
        assert!(viewer.begin_slot(OP, 0, "x", min(9)).is_ok());
        viewer.note_read(OP, min(18));
        assert!(viewer.begin_slot(OP, 1, "y", min(27)).is_ok());
        assert!(viewer.current(min(37)).is_none());
    }

    #[test]
    fn a_running_paste_outlives_the_clipboard_for_a_short_while() {
        let now = Instant::now();
        let mut offers: ControllerOffers<&'static str> = ControllerOffers::default();
        offers.set(controller_offer(now));
        assert!(!offers.in_use(OP, now), "nothing was pasted yet");
        assert!(offers.begin_slot(OP, 0, "x", now).is_ok());
        let long = now + PASTE_LINGER * 2;
        assert!(offers.in_use(OP, long), "a read is waiting");
        assert!(offers.take_slot(OP, "host", 0, "tok", 3, now).is_ok());
        offers.note_read(OP, long);
        assert!(offers.in_use(OP, long + PASTE_LINGER / 2), "between two files");
        assert!(!offers.in_use(OP, long + PASTE_LINGER));
        assert!(!offers.in_use("ffffffffffffffffffffffffffffffff", long));
        offers.set(controller_offer(long));
        assert!(!offers.in_use(OP, long), "a newer Copy starts clean");
    }

    #[test]
    fn a_cancel_behind_the_question_takes_the_file_out_of_the_queue() {
        let now = Instant::now();
        let mut offers = HostOffers::default();
        offers.insert(host_offer("c", OP, now), now);
        let _ = offers.fetch(OP, "c", 7, "tok", 0, now);
        let _ = offers.fetch(OP, "c", 7, "tok", 1, now);
        offers.cancel_waiting(OP, "intruder", 1);
        offers.cancel_waiting(OP, "c", 0);
        assert_eq!(offers.grant(OP), vec![(1, PathBuf::from("b"), 4)]);
        offers.set_flow(OP, "intruder", true);
        assert!(!offers.flow(OP, "c"));
        offers.set_flow(OP, "c", true);
        assert!(offers.flow(OP, "c") && !offers.flow(OP, "intruder"));
    }

    #[test]
    fn one_file_is_never_sent_twice_at_once() {
        let key = |c: &str, i| (c.to_string(), OP.to_string(), i);
        let mut sends = ActiveSends::default();
        let BeginSend::Started(first) = sends.begin(&key("c", 0)) else {
            panic!("nothing else sends it");
        };
        assert!(matches!(sends.begin(&key("c", 0)), BeginSend::Busy));
        assert!(matches!(sends.begin(&key("c", 1)), BeginSend::Started(_)));
        assert!(matches!(sends.begin(&key("d", 0)), BeginSend::Started(_)));
        assert!(!sends.cancel(|k| *k == key("intruder", 0)));
        assert!(sends.cancel(|k| *k == key("c", 0)));
        assert!(first.load(Ordering::Relaxed));
        assert!(matches!(sends.begin(&key("c", 0)), BeginSend::Stopping));
        sends.end(&key("c", 0));
        let BeginSend::Started(second) = sends.begin(&key("c", 0)) else {
            panic!("the cancelled one is gone");
        };
        assert!(!second.load(Ordering::Relaxed), "an old cancel does not stick");
    }

    #[test]
    fn wire_bodies_round_trip() {
        let body = FetchBody {
            operation_id: OP.into(),
            index: 3,
            flow: None,
        };
        let json = serde_json::to_string(&body).unwrap();
        assert_eq!(json, format!(r#"{{"operationId":"{OP}","index":3}}"#));
        assert_eq!(serde_json::from_str::<FetchBody>(&json).unwrap(), body);
        let with_flow = r#"{"operationId":"0123456789abcdef0123456789abcdef","index":3,"flow":1}"#;
        assert_eq!(serde_json::from_str::<FetchBody>(with_flow).unwrap().flow, Some(1));
        let revoke = serde_json::to_string(&RevokeBody {
            operation_id: OP.into(),
        })
        .unwrap();
        assert_eq!(revoke, format!(r#"{{"operationId":"{OP}"}}"#));
    }
}
