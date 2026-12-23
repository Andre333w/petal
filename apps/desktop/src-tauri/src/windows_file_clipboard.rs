//! The controller's side of the lazy file clipboard (Windows): a COM
//! IDataObject on the system clipboard that lists the host's files
//! (CFSTR_FILEDESCRIPTORW) and serves each file's bytes only when a paste
//! target actually reads it (CFSTR_FILECONTENTS, TYMED_ISTREAM). Nothing is
//! transferred by putting the list on the clipboard.
//!
//! OLE clipboard objects must live on a single-threaded apartment that pumps
//! messages, and the compositor thread is in the MTA, so this module owns a
//! dedicated STA thread (OleInitialize + message loop). The same thread polls
//! whether our object is still the clipboard owner; when it is not (the user
//! copied something else), the offer is dropped and the host is told.
//!
//! The paste target calls the stream from this STA thread, so a blocking read
//! blocks the pump: reads are bounded (consent wait + stream idle, see
//! [crate::remote_file_lazy]) and every failure is an HRESULT error, never a
//! hang. The rules are in the pure module; this file is only the COM shell.
//! Logs carry counts and closed reason codes, never names.

use std::mem::ManuallyDrop;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use tauri::AppHandle;
use windows::core::{implement, w, Interface, Ref, Result as WinResult, HRESULT};
use windows::Win32::Foundation::{
    GlobalFree, DV_E_FORMATETC, DV_E_LINDEX, DV_E_TYMED, E_FAIL, E_NOTIMPL, E_POINTER, LPARAM,
    OLE_E_ADVISENOTSUPPORTED, STG_E_ACCESSDENIED, STG_E_INVALIDFUNCTION, STG_E_READFAULT, S_OK,
    WPARAM,
};
use windows::Win32::System::Com::{
    IAdviseSink, IDataObject, IDataObject_Impl, IEnumFORMATETC, IEnumSTATDATA,
    ISequentialStream_Impl, IStream, IStream_Impl, DATADIR_GET, DVASPECT_CONTENT, FORMATETC,
    LOCKTYPE, STATFLAG, STATSTG, STGC, STGMEDIUM, STGMEDIUM_0, STGTY_STREAM, STREAM_SEEK,
    STREAM_SEEK_CUR, STREAM_SEEK_END, STREAM_SEEK_SET, TYMED_HGLOBAL, TYMED_ISTREAM,
};
use windows::Win32::System::DataExchange::RegisterClipboardFormatW;
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{OleInitialize, OleSetClipboard, DROPEFFECT_COPY};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Shell::SHCreateStdEnumFmtEtc;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MsgWaitForMultipleObjects, PeekMessageW, PostThreadMessageW,
    TranslateMessage, MSG, PM_REMOVE, QS_ALLINPUT, WM_APP, WM_QUIT,
};

use crate::remote_control::file_pull;
use crate::remote_file_lazy::{
    file_group_descriptor, ChunkSource, FetchStream, SlotMsg, SourceEvent,
};
use crate::remote_file_transfer::DropFile;

const OWNERSHIP_POLL: Duration = Duration::from_secs(1);
const PUMP_WAIT_MS: u32 = 250;
const SET_CLIPBOARD_ATTEMPTS: u32 = 5;

enum Command {
    Publish {
        app: AppHandle,
        offer_id: String,
        files: Vec<DropFile>,
    },
    /// Clear our object from the clipboard (only if still ours); None = any.
    Clear(Option<String>),
}

struct StaThread {
    tx: Sender<Command>,
    thread_id: u32,
}

fn sta() -> &'static Mutex<Option<StaThread>> {
    static S: OnceLock<Mutex<Option<StaThread>>> = OnceLock::new();
    S.get_or_init(|| Mutex::new(None))
}

fn send(command: Command, spawn: bool) -> Result<(), &'static str> {
    let mut guard = sta().lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_none() {
        if !spawn {
            return Ok(());
        }
        let (tx, rx) = mpsc::channel();
        let (ready_tx, ready_rx) = mpsc::channel::<Option<u32>>();
        std::thread::Builder::new()
            .name("petal-file-clipboard".into())
            .spawn(move || thread_main(rx, ready_tx))
            .map_err(|_| "clipboard-thread")?;
        let thread_id = ready_rx
            .recv_timeout(Duration::from_secs(5))
            .ok()
            .flatten()
            .ok_or("clipboard-thread")?;
        *guard = Some(StaThread { tx, thread_id });
    }
    let Some(thread) = guard.as_ref() else {
        return Err("clipboard-thread");
    };
    thread.tx.send(command).map_err(|_| "clipboard-thread")?;
    // Wake the message loop so the command is not left waiting for the poll.
    unsafe {
        let _ = PostThreadMessageW(thread.thread_id, WM_APP, WPARAM(0), LPARAM(0));
    }
    Ok(())
}

/// Put the manifest on the system clipboard (asynchronously, on the STA
/// thread). Names are validated here; a bad manifest is refused whole.
pub(crate) fn publish(
    app: AppHandle,
    offer_id: String,
    files: Vec<DropFile>,
) -> Result<(), &'static str> {
    file_group_descriptor(&files).map_err(|error| error.code())?;
    send(
        Command::Publish {
            app,
            offer_id,
            files,
        },
        true,
    )
}

/// Clear the clipboard if (and only if) our object is still on it.
pub(crate) fn clear(offer_id: Option<&str>) {
    let _ = send(Command::Clear(offer_id.map(str::to_string)), false);
}

struct Current {
    app: AppHandle,
    offer_id: String,
    data: IDataObject,
}

/// S_OK from OleIsCurrentClipboard means "this object is the clipboard"; the
/// generated wrapper cannot tell S_FALSE (no) from S_OK, so call it directly.
fn is_current(data: &IDataObject) -> bool {
    windows_core::link!("ole32.dll" "system" fn OleIsCurrentClipboard(pdataobj : *mut core::ffi::c_void) -> HRESULT);
    unsafe { OleIsCurrentClipboard(data.as_raw()) == S_OK }
}

fn thread_main(rx: Receiver<Command>, ready: Sender<Option<u32>>) {
    if unsafe { OleInitialize(None) }.is_err() {
        let _ = ready.send(None);
        return;
    }
    let _ = ready.send(Some(unsafe { GetCurrentThreadId() }));
    let mut current: Option<Current> = None;
    let mut last_poll = Instant::now();
    'run: loop {
        unsafe {
            MsgWaitForMultipleObjects(None, false, PUMP_WAIT_MS, QS_ALLINPUT);
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'run;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        while let Ok(command) = rx.try_recv() {
            match command {
                Command::Publish {
                    app,
                    offer_id,
                    files,
                } => {
                    let count = files.len();
                    match set_clipboard(&files, &offer_id, &app) {
                        Ok(data) => {
                            log::info!(
                                "file-transfer: {count} file(s) placed on the clipboard (lazy)"
                            );
                            current = Some(Current {
                                app,
                                offer_id,
                                data,
                            });
                        }
                        Err(reason) => {
                            log::info!("file-transfer: clipboard not set: {reason}");
                            file_pull::controller_offer_lost(&app, &offer_id);
                        }
                    }
                }
                Command::Clear(offer) => {
                    let matches = current
                        .as_ref()
                        .is_some_and(|c| offer.as_deref().is_none_or(|id| id == c.offer_id));
                    if matches {
                        if let Some(ours) = current.take() {
                            clear_if_ours(&ours.data);
                        }
                    }
                }
            }
        }
        if last_poll.elapsed() >= OWNERSHIP_POLL {
            last_poll = Instant::now();
            if let Some(ours) = current.as_ref() {
                let taken_over = !is_current(&ours.data);
                // Something else was copied while a paste of ours is running:
                // the paste target still reads our object, so let it finish.
                if (taken_over && !file_pull::controller_offer_in_use(&ours.offer_id))
                    || !file_pull::controller_offer_alive(&ours.offer_id)
                {
                    let ours = current.take().expect("checked above");
                    log::info!(
                        "file-transfer: file clipboard ended ({})",
                        if taken_over { "replaced" } else { "offer-gone" }
                    );
                    if !taken_over {
                        clear_if_ours(&ours.data);
                    }
                    file_pull::controller_offer_lost(&ours.app, &ours.offer_id);
                }
            }
        }
    }
}

fn clear_if_ours(data: &IDataObject) {
    if is_current(data) {
        let _ = unsafe { OleSetClipboard(None::<&IDataObject>) };
    }
}

/// The offer we last put on the clipboard and the clipboard's sequence number
/// right after: any later change (a local Copy) moves the number on.
fn published() -> &'static Mutex<Option<(String, u32)>> {
    static P: OnceLock<Mutex<Option<(String, u32)>>> = OnceLock::new();
    P.get_or_init(|| Mutex::new(None))
}

/// Is the clipboard still exactly the manifest of `offer_id` we published?
/// Checked from any thread, without waiting for the ownership poll.
pub(crate) fn still_published(offer_id: &str) -> bool {
    let current = clipboard_win::seq_num().map(|seq| seq.get());
    published_matches(
        published().lock().unwrap_or_else(|e| e.into_inner()).as_ref(),
        offer_id,
        current,
    )
}

fn published_matches(published: Option<&(String, u32)>, offer_id: &str, current: Option<u32>) -> bool {
    matches!((published, current), (Some((id, seq)), Some(now)) if id == offer_id && *seq == now)
}

#[cfg(test)]
mod tests {
    use super::published_matches;

    #[test]
    fn only_the_untouched_published_offer_counts_as_ours() {
        let p = ("op".to_string(), 7);
        assert!(published_matches(Some(&p), "op", Some(7)));
        assert!(!published_matches(Some(&p), "op", Some(8)), "a local Copy since");
        assert!(!published_matches(Some(&p), "other", Some(7)));
        assert!(!published_matches(None, "op", Some(7)));
        assert!(!published_matches(Some(&p), "op", None));
    }
}

fn set_clipboard(
    files: &[DropFile],
    offer_id: &str,
    app: &AppHandle,
) -> Result<IDataObject, &'static str> {
    let descriptor = file_group_descriptor(files).map_err(|error| error.code())?;
    let data: IDataObject = FileDataObject {
        app: app.clone(),
        offer_id: offer_id.to_string(),
        files: files.iter().map(|f| f.size).collect(),
        descriptor,
        format_descriptor: unsafe { RegisterClipboardFormatW(w!("FileGroupDescriptorW")) } as u16,
        format_contents: unsafe { RegisterClipboardFormatW(w!("FileContents")) } as u16,
        format_effect: unsafe { RegisterClipboardFormatW(w!("Preferred DropEffect")) } as u16,
    }
    .into();
    for attempt in 0..SET_CLIPBOARD_ATTEMPTS {
        if unsafe { OleSetClipboard(&data) }.is_ok() {
            *published().lock().unwrap_or_else(|e| e.into_inner()) =
                clipboard_win::seq_num().map(|seq| (offer_id.to_string(), seq.get()));
            return Ok(data);
        }
        if attempt + 1 < SET_CLIPBOARD_ATTEMPTS {
            std::thread::sleep(Duration::from_millis(30));
        }
    }
    Err("ole-set-clipboard-failed")
}

// ------------------------------------------------------------------ data object

#[implement(IDataObject)]
struct FileDataObject {
    app: AppHandle,
    offer_id: String,
    /// Declared size of each file, by index.
    files: Vec<u64>,
    descriptor: Vec<u8>,
    format_descriptor: u16,
    format_contents: u16,
    format_effect: u16,
}

fn hglobal_medium(bytes: &[u8]) -> WinResult<STGMEDIUM> {
    unsafe {
        let handle = GlobalAlloc(GMEM_MOVEABLE, bytes.len().max(1))?;
        let target = GlobalLock(handle);
        if target.is_null() {
            let _ = GlobalFree(Some(handle));
            return Err(E_FAIL.into());
        }
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), target as *mut u8, bytes.len());
        let _ = GlobalUnlock(handle);
        Ok(STGMEDIUM {
            tymed: TYMED_HGLOBAL.0 as u32,
            u: STGMEDIUM_0 { hGlobal: handle },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }
}

impl FileDataObject {
    fn supports(&self, format: &FORMATETC) -> HRESULT {
        if format.dwAspect != DVASPECT_CONTENT.0 {
            return DV_E_FORMATETC;
        }
        let wanted =
            if format.cfFormat == self.format_descriptor || format.cfFormat == self.format_effect {
                TYMED_HGLOBAL.0 as u32
            } else if format.cfFormat == self.format_contents {
                if format.lindex < -1 || format.lindex >= self.files.len() as i32 {
                    return DV_E_LINDEX;
                }
                TYMED_ISTREAM.0 as u32
            } else {
                return DV_E_FORMATETC;
            };
        if format.tymed & wanted == 0 {
            DV_E_TYMED
        } else {
            S_OK
        }
    }
}

impl IDataObject_Impl for FileDataObject_Impl {
    fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
        let format =
            unsafe { pformatetcin.as_ref() }.ok_or(windows::core::Error::from(E_POINTER))?;
        let status = self.supports(format);
        if status != S_OK {
            return Err(status.into());
        }
        if format.cfFormat == self.format_descriptor {
            return hglobal_medium(&self.descriptor);
        }
        if format.cfFormat == self.format_effect {
            return hglobal_medium(&DROPEFFECT_COPY.0.to_le_bytes());
        }
        // FILECONTENTS: one lazy stream per file; -1 is not a concrete file.
        let Ok(index) = usize::try_from(format.lindex) else {
            return Err(DV_E_LINDEX.into());
        };
        let size = self.files[index];
        let source = PullSource {
            app: self.app.clone(),
            offer_id: self.offer_id.clone(),
            index,
            rx: None,
        };
        let stream: IStream = LazyStream {
            inner: Mutex::new(FetchStream::new(source, size)),
        }
        .into();
        Ok(STGMEDIUM {
            tymed: TYMED_ISTREAM.0 as u32,
            u: STGMEDIUM_0 {
                pstm: ManuallyDrop::new(Some(stream)),
            },
            pUnkForRelease: ManuallyDrop::new(None),
        })
    }

    fn GetDataHere(&self, _: *const FORMATETC, _: *mut STGMEDIUM) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        match unsafe { pformatetc.as_ref() } {
            Some(format) => self.supports(format),
            None => E_POINTER,
        }
    }

    fn GetCanonicalFormatEtc(&self, _: *const FORMATETC, pformatetcout: *mut FORMATETC) -> HRESULT {
        if let Some(out) = unsafe { pformatetcout.as_mut() } {
            out.ptd = std::ptr::null_mut();
        }
        // DATA_S_SAMEFORMATETC
        HRESULT(0x0004_0130)
    }

    fn SetData(
        &self,
        _: *const FORMATETC,
        _: *const STGMEDIUM,
        _: windows::core::BOOL,
    ) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
        if dwdirection != DATADIR_GET.0 as u32 {
            return Err(E_NOTIMPL.into());
        }
        let format = |cf: u16, lindex: i32, tymed: u32| FORMATETC {
            cfFormat: cf,
            ptd: std::ptr::null_mut(),
            dwAspect: DVASPECT_CONTENT.0,
            lindex,
            tymed,
        };
        let formats = [
            format(self.format_descriptor, -1, TYMED_HGLOBAL.0 as u32),
            format(self.format_contents, -1, TYMED_ISTREAM.0 as u32),
            format(self.format_effect, -1, TYMED_HGLOBAL.0 as u32),
        ];
        unsafe { SHCreateStdEnumFmtEtc(&formats) }
    }

    fn DAdvise(&self, _: *const FORMATETC, _: u32, _: Ref<IAdviseSink>) -> WinResult<u32> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn DUnadvise(&self, _: u32) -> WinResult<()> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }

    fn EnumDAdvise(&self) -> WinResult<IEnumSTATDATA> {
        Err(OLE_E_ADVISENOTSUPPORTED.into())
    }
}

// ----------------------------------------------------------------- lazy stream

/// Network side of one paste read: the first read asks the host for the file.
struct PullSource {
    app: AppHandle,
    offer_id: String,
    index: usize,
    rx: Option<tokio::sync::mpsc::Receiver<SlotMsg>>,
}

impl ChunkSource for PullSource {
    fn start(&mut self) -> Result<(), &'static str> {
        self.rx = Some(file_pull::start_fetch(
            &self.app,
            &self.offer_id,
            self.index,
        )?);
        Ok(())
    }

    fn next(&mut self, wait: Duration) -> SourceEvent {
        let Some(rx) = self.rx.as_mut() else {
            return SourceEvent::Failed("not-started");
        };
        match tauri::async_runtime::block_on(tokio::time::timeout(wait, rx.recv())) {
            Ok(Some(SlotMsg::Chunk(bytes))) => SourceEvent::Chunk(bytes),
            Ok(Some(SlotMsg::End)) => SourceEvent::End,
            Ok(Some(SlotMsg::Failed(code))) => SourceEvent::Failed(code),
            Ok(None) => SourceEvent::Failed("stream-broken"),
            Err(_) => SourceEvent::TimedOut,
        }
    }

    fn cancel(&mut self) {
        file_pull::cancel_fetch(&self.app, &self.offer_id, self.index);
        self.rx = None;
    }
}

#[implement(IStream)]
struct LazyStream {
    inner: Mutex<FetchStream<PullSource>>,
}

impl ISequentialStream_Impl for LazyStream_Impl {
    fn Read(&self, pv: *mut core::ffi::c_void, cb: u32, pcbread: *mut u32) -> HRESULT {
        if !pcbread.is_null() {
            unsafe { *pcbread = 0 };
        }
        if pv.is_null() && cb > 0 {
            return E_POINTER;
        }
        let out: &mut [u8] = if cb == 0 {
            &mut []
        } else {
            unsafe { std::slice::from_raw_parts_mut(pv as *mut u8, cb as usize) }
        };
        let mut stream = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        match stream.read(out) {
            Ok(read) => {
                if !pcbread.is_null() {
                    unsafe { *pcbread = read as u32 };
                }
                S_OK
            }
            Err(failure) => {
                log::info!("file-transfer: paste read failed: {}", failure.code());
                STG_E_READFAULT
            }
        }
    }

    fn Write(&self, _: *const core::ffi::c_void, _: u32, _: *mut u32) -> HRESULT {
        STG_E_ACCESSDENIED
    }
}

impl IStream_Impl for LazyStream_Impl {
    /// Only "where am I / how big" queries; the data is read once, in order.
    fn Seek(
        &self,
        dlibmove: i64,
        dworigin: STREAM_SEEK,
        plibnewposition: *mut u64,
    ) -> WinResult<()> {
        let stream = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let (position, size) = (stream.position() as i64, stream.size() as i64);
        let base = match dworigin {
            STREAM_SEEK_SET => 0,
            STREAM_SEEK_CUR => position,
            STREAM_SEEK_END => size,
            _ => return Err(STG_E_INVALIDFUNCTION.into()),
        };
        if base.saturating_add(dlibmove) != position {
            return Err(STG_E_INVALIDFUNCTION.into());
        }
        if !plibnewposition.is_null() {
            unsafe { *plibnewposition = position as u64 };
        }
        Ok(())
    }

    fn SetSize(&self, _: u64) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn CopyTo(&self, _: Ref<IStream>, _: u64, _: *mut u64, _: *mut u64) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn Commit(&self, _: &STGC) -> WinResult<()> {
        Ok(())
    }

    fn Revert(&self) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn LockRegion(&self, _: u64, _: u64, _: &LOCKTYPE) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn UnlockRegion(&self, _: u64, _: u64, _: u32) -> WinResult<()> {
        Err(E_NOTIMPL.into())
    }

    fn Stat(&self, pstatstg: *mut STATSTG, _: &STATFLAG) -> WinResult<()> {
        let size = self.inner.lock().unwrap_or_else(|e| e.into_inner()).size();
        if pstatstg.is_null() {
            return Err(E_POINTER.into());
        }
        unsafe {
            *pstatstg = STATSTG {
                r#type: STGTY_STREAM.0 as u32,
                cbSize: size,
                ..Default::default()
            };
        }
        Ok(())
    }

    fn Clone(&self) -> WinResult<IStream> {
        Err(E_NOTIMPL.into())
    }
}
