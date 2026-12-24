//! Windows host: which folder is under the viewer's drop point (file transfer,
//! feature 3).
//!
//! The viewer sends a normalized point on the shared video. Mapped to a screen
//! pixel exactly like a pointer event, it is hit-tested with
//! `WindowFromPoint` -> `GA_ROOT`. A window share only ever targets the shared
//! window itself (any other window under the point means Downloads); a screen
//! or region share may target any window under the point. Then:
//!
//! - an Explorer window (`CabinetWClass`): the folder of its ACTIVE tab, found
//!   through `IShellWindows` (Windows 11 tabs share one HWND, so the entry whose
//!   shell view is visible wins), and, when UI Automation says a list item of
//!   that same process sits under the cursor and the item is a sub-folder of
//!   the current folder, that sub-folder;
//! - the desktop (`Progman` / `WorkerW`): the user's Desktop folder;
//! - anything else, any failure or a 1.5 s timeout: Downloads/Petal.
//!
//! All COM runs on short-lived worker threads (shell objects on an STA, UI
//! Automation on an MTA) so a hung shell can never hold the caller. The
//! decision rules are pure and tested in [crate::remote_file_transfer]. Nothing
//! here logs: the caller logs only the source code of the chosen destination.

use std::path::PathBuf;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use windows::core::Interface;
use windows::Win32::Foundation::{HWND, POINT};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONULL};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IServiceProvider, CLSCTX_ALL,
    COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Accessibility::UIA_ListItemControlTypeId;
use windows::Win32::UI::Shell::{
    FOLDERID_Desktop, IFolderView, IPersistFolder2, IShellBrowser, IShellWindows, IWebBrowserApp,
    SHGetKnownFolderPath, SHGetNameFromIDList, SHGetSettings, SID_STopLevelBrowser, ShellWindows,
    KF_FLAG_DEFAULT, SHELLFLAGSTATE, SIGDN_FILESYSPATH, SSF_SHOWEXTENSIONS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowThreadProcessId, IsWindowVisible,
    WindowFromPoint, GA_ROOT,
};

use crate::platform::cg::WindowFrame;
use crate::remote_file_transfer::{
    a_file_may_show_as, choose_destination, classify_root_class, directory_is_usable, map_drop_point,
    root_is_permitted, DropDestination, DropPoint, RootKind,
};
use crate::windows_capture_target::TargetKind;

/// Whole budget for resolving one destination; past it the answer is Downloads.
const RESOLVE_TIMEOUT: Duration = Duration::from_millis(1500);
/// Climb at most this far from the element under the cursor to its list item.
const MAX_ITEM_ANCESTORS: usize = 8;

/// Run `work` on its own thread; None when it fails or outlives `deadline`
/// (the thread is left to finish on its own, its result discarded).
fn run_with_deadline<T: Send + 'static>(
    deadline: Instant,
    work: impl FnOnce() -> Option<T> + Send + 'static,
) -> Option<T> {
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("petal-drop-target".into())
        .spawn(move || {
            let _ = tx.send(work());
        })
        .ok()?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
        .flatten()
}

fn class_name(hwnd: HWND) -> String {
    let mut buffer = [0u16; 256];
    let len = unsafe { GetClassNameW(hwnd, &mut buffer) };
    String::from_utf16_lossy(&buffer[..usize::try_from(len).unwrap_or(0)])
}

fn pwstr_to_path(value: windows::core::PWSTR) -> Option<PathBuf> {
    if value.is_null() {
        return None;
    }
    let text = unsafe { value.to_string() }.ok();
    unsafe { CoTaskMemFree(Some(value.0 as *const _)) };
    text.filter(|t| !t.is_empty()).map(PathBuf::from)
}

fn desktop_folder() -> Option<PathBuf> {
    let value = unsafe { SHGetKnownFolderPath(&FOLDERID_Desktop, KF_FLAG_DEFAULT, None) }.ok()?;
    pwstr_to_path(value)
}

/// The folder shown by the active tab of the Explorer window `root` (None for
/// virtual folders such as This PC). Must run on an STA thread.
fn explorer_folder(root: isize) -> Option<PathBuf> {
    let initialized = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) }.is_ok();
    let result = explorer_folder_inner(root);
    if initialized {
        unsafe { CoUninitialize() };
    }
    result
}

fn explorer_folder_inner(root: isize) -> Option<PathBuf> {
    let windows: IShellWindows =
        unsafe { CoCreateInstance(&ShellWindows, None, CLSCTX_ALL) }.ok()?;
    let count = unsafe { windows.Count() }.ok()?;
    // (folder, shown) per entry of this window; tabs share the HWND.
    let mut candidates: Vec<(Option<PathBuf>, bool)> = Vec::new();
    for index in 0..count {
        let Ok(item) = (unsafe { windows.Item(&index.into()) }) else {
            continue;
        };
        let Ok(browser_app) = item.cast::<IWebBrowserApp>() else {
            continue;
        };
        if unsafe { browser_app.HWND() }.ok().map(|h| h.0) != Some(root) {
            continue;
        }
        let Ok(provider) = item.cast::<IServiceProvider>() else {
            continue;
        };
        let Ok(browser) =
            (unsafe { provider.QueryService::<IShellBrowser>(&SID_STopLevelBrowser) })
        else {
            continue;
        };
        let Ok(view) = (unsafe { browser.QueryActiveShellView() }) else {
            continue;
        };
        let shown = unsafe { view.GetWindow() }
            .map(|hwnd| unsafe { IsWindowVisible(hwnd) }.as_bool())
            .unwrap_or(false);
        candidates.push((view_folder(&view.cast::<IFolderView>().ok()?), shown));
    }
    match candidates.len() {
        0 => None,
        1 => candidates.pop().and_then(|(folder, _)| folder),
        _ => candidates
            .into_iter()
            .find(|(_, shown)| *shown)
            .and_then(|(folder, _)| folder),
    }
}

fn view_folder(view: &IFolderView) -> Option<PathBuf> {
    let folder: IPersistFolder2 = unsafe { view.GetFolder() }.ok()?;
    let pidl = unsafe { folder.GetCurFolder() }.ok()?;
    let name = unsafe { SHGetNameFromIDList(pidl, SIGDN_FILESYSPATH) };
    unsafe { CoTaskMemFree(Some(pidl as *const _)) };
    pwstr_to_path(name.ok()?)
}

/// Name of the list item (file or folder icon) under the screen point, when it
/// belongs to process `pid`. UI Automation, on its own MTA thread.
fn item_name_at(point: (i32, i32), pid: u32) -> Option<String> {
    crate::windows_remote_control::with_uia(|uia| {
        let element = unsafe {
            uia.ElementFromPoint(POINT {
                x: point.0,
                y: point.1,
            })
        }
        .map_err(|e| e.to_string())?;
        if unsafe { element.CurrentProcessId() }.map_err(|e| e.to_string())? != pid as i32 {
            return Err("element belongs to another process".to_string());
        }
        let walker = unsafe { uia.ControlViewWalker() }.map_err(|e| e.to_string())?;
        let mut current = element;
        for _ in 0..MAX_ITEM_ANCESTORS {
            if unsafe { current.CurrentControlType() }.ok() == Some(UIA_ListItemControlTypeId) {
                let name = unsafe { current.CurrentName() }.map_err(|e| e.to_string())?;
                return Ok(name.to_string());
            }
            current = unsafe { walker.GetParentElement(&current) }.map_err(|e| e.to_string())?;
        }
        Err("no list item under the point".to_string())
    })
    .ok()
}

/// Explorer's "hide extensions for known file types".
fn extensions_are_hidden() -> bool {
    const SHOW_EXTENSIONS_BIT: i32 = 1 << 1;
    let mut state = SHELLFLAGSTATE::default();
    unsafe { SHGetSettings(&mut state, SSF_SHOWEXTENSIONS.0) };
    let flags = state._bitfield;
    flags & SHOW_EXTENSIONS_BIT == 0
}

/// Frame of the share in screen pixels, and whether it is a single-window share.
fn share_geometry(
    window_id: u32,
    published: Option<WindowFrame>,
) -> Option<(bool, WindowFrame, HWND)> {
    let target = crate::windows_capture_target::resolve(window_id).ok()?;
    let raw = HWND(target.raw_handle() as *mut _);
    if crate::region_window::resolve(window_id).is_some() {
        return Some((false, published?, raw));
    }
    match target.kind() {
        TargetKind::Window => Some((
            true,
            crate::platform::windows::window_frame_for_raw(target.raw_handle())?,
            raw,
        )),
        TargetKind::Display => Some((
            false,
            crate::platform::windows::display_frame_for_raw(target.raw_handle()).or(published)?,
            raw,
        )),
    }
}

/// Is what the sharer has in front part of the shared screen `window_id`? The
/// desktop itself counts on every screen (it shows the same folder everywhere);
/// any other window must sit on the shared monitor.
pub(crate) fn foreground_is_on_display(window_id: u32) -> bool {
    let Ok(target) = crate::windows_capture_target::resolve(window_id) else {
        return false;
    };
    if target.kind() != TargetKind::Display {
        return false;
    }
    let foreground = unsafe { GetForegroundWindow() };
    if foreground.0.is_null() {
        return false;
    }
    if classify_root_class(&class_name(foreground)) == RootKind::Desktop {
        return true;
    }
    let monitor = unsafe { MonitorFromWindow(foreground, MONITOR_DEFAULTTONULL) };
    !monitor.0.is_null() && monitor.0 as usize == target.raw_handle()
}

/// Resolve the destination for a drop at `point` on share `window_id`.
/// Always returns: any failure means [DropDestination::Downloads].
pub(crate) fn resolve_drop_destination(
    window_id: u32,
    point: DropPoint,
    published_frame: Option<WindowFrame>,
) -> DropDestination {
    resolve_inner(window_id, point, published_frame).unwrap_or(DropDestination::Downloads)
}

fn resolve_inner(
    window_id: u32,
    point: DropPoint,
    published_frame: Option<WindowFrame>,
) -> Option<DropDestination> {
    let deadline = Instant::now() + RESOLVE_TIMEOUT;
    let (window_share, frame, shared) = share_geometry(window_id, published_frame)?;
    let (px, py) = map_drop_point((frame.x, frame.y, frame.width, frame.height), point)?;
    let hit = unsafe { WindowFromPoint(POINT { x: px, y: py }) };
    if hit.0.is_null() {
        return None;
    }
    let root = unsafe { GetAncestor(hit, GA_ROOT) };
    if root.0.is_null() {
        return None;
    }
    let shared_root = unsafe { GetAncestor(shared, GA_ROOT) };
    let permitted = root_is_permitted(window_share, root == shared_root);
    let kind = classify_root_class(&class_name(root));
    let (mut folder, mut item) = (None, None);
    let mut desktop = None;
    if permitted {
        match kind {
            RootKind::Explorer => {
                let root_value = root.0 as isize;
                folder = run_with_deadline(deadline, move || explorer_folder(root_value));
                if let Some(current) = folder.clone() {
                    let mut pid = 0u32;
                    unsafe { GetWindowThreadProcessId(root, Some(&mut pid)) };
                    if pid != 0 {
                        // An icon that may be a file goes to the open folder.
                        item = run_with_deadline(deadline, move || {
                            item_name_at((px, py), pid)
                                .filter(|name| {
                                    !a_file_may_show_as(&current, name, extensions_are_hidden())
                                })
                        });
                    }
                }
            }
            RootKind::Desktop => desktop = desktop_folder(),
            RootKind::Other => {}
        }
    }
    Some(choose_destination(
        kind,
        permitted,
        folder,
        item.as_deref(),
        desktop,
        directory_is_usable,
    ))
}
