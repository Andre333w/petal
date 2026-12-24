//! Pure logic for dropping files onto a remote share (file transfer, stage 1).
//!
//! The viewer drops local files on a remote window; the host is asked ONCE per
//! batch ("drop request"), with the whole list, and on consent receives one
//! byte stream per file. This module owns everything that can be decided
//! without a room or a window: manifest validation, the name policy for names
//! that arrive from the remote peer, destination naming and per-stream byte
//! accounting. It never logs names, paths or contents (PRIVACY.md): failures
//! are closed reason codes.
//!
//! Remote names are hostile input. `ByteStreamReader::write_to_file` joins the
//! sender's name onto a directory, which is a path-traversal primitive; callers
//! must write through [validate_remote_file_name] + [unique_destination] to a
//! temporary file and rename it instead.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

pub(crate) const REMOTE_FILE_TRANSFER_TOPIC: &str = "petal.remote-control.file-transfer";
/// Most files one drop request may carry (one consent prompt lists them all).
pub(crate) const MAX_FILES_PER_REQUEST: usize = 100;
/// Per-file and per-request byte ceilings. Files share the reliable control
/// channel with input, so stage 1 keeps them modest and throttled.
pub(crate) const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
pub(crate) const MAX_REQUEST_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Longest accepted name, in UTF-8 bytes (NTFS / APFS component limit).
pub(crate) const MAX_FILE_NAME_BYTES: usize = 255;
pub(crate) const FILE_TRANSFER_OPERATION_ID_HEX_LENGTH: usize = 32;

/// Closed reason codes: the only thing a failure may report or log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum FileTransferError {
    InvalidOperationId,
    NoFiles,
    TooManyFiles,
    FileTooLarge,
    RequestTooLarge,
    DuplicateName,
    EmptyName,
    NameTooLong,
    NameHasSeparator,
    NameHasControlCharacter,
    NameIsDotSegment,
    NameReservedOnWindows,
    NameHasTrailingDotOrSpace,
    UnknownFile,
    SizeMismatch,
    NoFreeName,
    InvalidDropPoint,
    /// Writing the file on the receiving disk failed (full, read-only...).
    WriteFailed,
    /// The sender no longer holds the control grant.
    NotAuthorized,
}

impl FileTransferError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::InvalidOperationId => "invalid-operation-id",
            Self::NoFiles => "no-files",
            Self::TooManyFiles => "too-many-files",
            Self::FileTooLarge => "file-too-large",
            Self::RequestTooLarge => "request-too-large",
            Self::DuplicateName => "duplicate-name",
            Self::EmptyName => "empty-name",
            Self::NameTooLong => "name-too-long",
            Self::NameHasSeparator => "name-has-separator",
            Self::NameHasControlCharacter => "name-has-control-character",
            Self::NameIsDotSegment => "name-is-dot-segment",
            Self::NameReservedOnWindows => "name-reserved-on-windows",
            Self::NameHasTrailingDotOrSpace => "name-has-trailing-dot-or-space",
            Self::UnknownFile => "unknown-file",
            Self::SizeMismatch => "size-mismatch",
            Self::NoFreeName => "no-free-name",
            Self::InvalidDropPoint => "invalid-drop-point",
            Self::WriteFailed => "write-failed",
            Self::NotAuthorized => "not-authorized",
        }
    }
}

/// One file of a drop request, as declared by the sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DropFile {
    pub(crate) name: String,
    pub(crate) size: u64,
}

/// Where on the shared window (or screen) the files were dropped, normalized
/// to the remote video rectangle: (0,0) top-left, (1,1) bottom-right. It only
/// ever picks a folder inside what is already shared; it is never logged.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub(crate) struct DropPoint {
    pub(crate) x: f64,
    pub(crate) y: f64,
}

impl DropPoint {
    pub(crate) fn is_valid(&self) -> bool {
        (0.0..=1.0).contains(&self.x) && (0.0..=1.0).contains(&self.y)
    }
}

/// The batch the host is asked about once.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DropRequest {
    pub(crate) operation_id: String,
    pub(crate) files: Vec<DropFile>,
    /// Absent from older peers (and from pulls): the files go to Downloads/Petal.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) point: Option<DropPoint>,
}

pub(crate) fn operation_id_is_valid(value: &str) -> bool {
    value.len() == FILE_TRANSFER_OPERATION_ID_HEX_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

/// Device names Windows reserves in any folder, with or without an extension
/// (Microsoft "Naming Files, Paths, and Namespaces"): the classic set, the
/// digit 0 and the superscript digits ¹ ² ³ that Windows also treats as
/// digits, and the console names CONIN$ / CONOUT$ (and the legacy CLOCK$).
const WINDOWS_RESERVED: [&str; 33] = [
    "CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
    "COM8", "COM9", "COM\u{b9}", "COM\u{b2}", "COM\u{b3}", "LPT0", "LPT1", "LPT2", "LPT3",
    "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9", "LPT\u{b9}", "LPT\u{b2}", "LPT\u{b3}",
    "CONIN$", "CONOUT$", "CLOCK$",
];

/// Invisible formatting characters that can make a name read as something it
/// is not in the sharer's prompt or in Explorer ("faktura\u{202e}gpj.exe" shows
/// as "fakturaexe.jpg"): bidirectional embeddings, overrides, isolates and
/// marks, zero-width characters and other Unicode format controls.
fn is_invisible_format_char(c: char) -> bool {
    matches!(
        c,
        '\u{00AD}'
            | '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{206F}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
    )
}

/// Accept a name from the remote peer as a single plain path component, or
/// reject it with a reason. Never rewrites the name: a renamed file would be a
/// silent surprise, a refusal is visible. Applies the Windows rules on every
/// platform so a batch behaves the same whoever hosts.
pub(crate) fn validate_remote_file_name(name: &str) -> Result<&str, FileTransferError> {
    if name.is_empty() {
        return Err(FileTransferError::EmptyName);
    }
    if name.len() > MAX_FILE_NAME_BYTES {
        return Err(FileTransferError::NameTooLong);
    }
    if name
        .chars()
        .any(|c| c.is_control() || is_invisible_format_char(c))
    {
        return Err(FileTransferError::NameHasControlCharacter);
    }
    // ':' also covers drive prefixes and NTFS alternate data streams.
    if name
        .chars()
        .any(|c| matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|'))
    {
        return Err(FileTransferError::NameHasSeparator);
    }
    if name == "." || name == ".." {
        return Err(FileTransferError::NameIsDotSegment);
    }
    if name.ends_with('.') || name.ends_with(' ') || name.starts_with(' ') {
        return Err(FileTransferError::NameHasTrailingDotOrSpace);
    }
    let stem = name.split('.').next().unwrap_or("").trim_end();
    if WINDOWS_RESERVED
        .iter()
        .any(|r| r.eq_ignore_ascii_case(stem))
    {
        return Err(FileTransferError::NameReservedOnWindows);
    }
    Ok(name)
}

/// Validate a whole drop request before anyone is asked: every name, sizes,
/// counts, totals and duplicates (case-insensitive, as on NTFS/APFS defaults).
pub(crate) fn validate_drop_request(request: &DropRequest) -> Result<u64, FileTransferError> {
    if !operation_id_is_valid(&request.operation_id) {
        return Err(FileTransferError::InvalidOperationId);
    }
    if request.point.is_some_and(|point| !point.is_valid()) {
        return Err(FileTransferError::InvalidDropPoint);
    }
    if request.files.is_empty() {
        return Err(FileTransferError::NoFiles);
    }
    if request.files.len() > MAX_FILES_PER_REQUEST {
        return Err(FileTransferError::TooManyFiles);
    }
    let mut total: u64 = 0;
    let mut seen = std::collections::HashSet::with_capacity(request.files.len());
    for file in &request.files {
        validate_remote_file_name(&file.name)?;
        if file.size > MAX_FILE_BYTES {
            return Err(FileTransferError::FileTooLarge);
        }
        total = total.saturating_add(file.size);
        if total > MAX_REQUEST_BYTES {
            return Err(FileTransferError::RequestTooLarge);
        }
        if !seen.insert(file.name.to_lowercase()) {
            return Err(FileTransferError::DuplicateName);
        }
    }
    Ok(total)
}

/// Destination for an accepted name inside dir: the name itself, or
/// "stem (2).ext", "stem (3).ext"... when taken. `exists` is injected so the
/// rule is testable without a filesystem.
pub(crate) fn unique_destination(
    dir: &Path,
    name: &str,
    exists: impl Fn(&Path) -> bool,
) -> Result<PathBuf, FileTransferError> {
    validate_remote_file_name(name)?;
    let first = dir.join(name);
    if !exists(&first) {
        return Ok(first);
    }
    let (stem, ext) = match name.rfind('.') {
        Some(i) if i > 0 => (&name[..i], &name[i..]),
        _ => (name, ""),
    };
    for n in 2..=999u32 {
        let candidate = format!("{stem} ({n}){ext}");
        if candidate.len() > MAX_FILE_NAME_BYTES {
            return Err(FileTransferError::NameTooLong);
        }
        let path = dir.join(&candidate);
        if !exists(&path) {
            return Ok(path);
        }
    }
    Err(FileTransferError::NoFreeName)
}

// ------------------------------------------------------------ drop destination
//
// Feature 3: a file dropped on an Explorer folder or window lands there. The
// host resolves the folder under the viewer's drop point (Windows only, see
// windows_drop_target.rs); everything that can be decided without Win32 is
// here. A destination is a LOCAL decision shown to the sharer in the consent
// prompt; it is never sent to the viewer and never logged (only its source).

/// Where an approved batch is saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DropDestination {
    /// Downloads/Petal (the default, and every fallback).
    Downloads,
    Folder {
        path: PathBuf,
        source: DestinationSource,
    },
}

/// Closed set of reasons a folder was chosen: the only thing that is logged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DestinationSource {
    Explorer,
    ExplorerItem,
    Desktop,
}

impl DropDestination {
    pub(crate) fn source_code(&self) -> &'static str {
        match self {
            Self::Downloads => "downloads",
            Self::Folder { source, .. } => match source {
                DestinationSource::Explorer => "explorer",
                DestinationSource::ExplorerItem => "explorer-item",
                DestinationSource::Desktop => "desktop",
            },
        }
    }
}

/// What kind of top-level window sits under the drop point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RootKind {
    Explorer,
    Desktop,
    Other,
}

pub(crate) fn classify_root_class(class_name: &str) -> RootKind {
    match class_name {
        "CabinetWClass" => RootKind::Explorer,
        "Progman" | "WorkerW" => RootKind::Desktop,
        _ => RootKind::Other,
    }
}

/// A window share may only ever reveal/target the shared window itself; a
/// screen or region share covers whatever is under the point.
pub(crate) fn root_is_permitted(window_share: bool, root_is_shared_window: bool) -> bool {
    !window_share || root_is_shared_window
}

/// The folder an item under the cursor stands for: `current` joined with the
/// item name, only when the name is one plain component and it is a directory.
pub(crate) fn item_folder(
    current: &Path,
    item_name: Option<&str>,
    is_dir: impl Fn(&Path) -> bool,
) -> Option<PathBuf> {
    let name = validate_remote_file_name(item_name?).ok()?;
    let candidate = current.join(name);
    is_dir(&candidate).then_some(candidate)
}

/// With "hide extensions" on, Explorer shows `foo.zip` and the folder `foo`
/// under the same name, so a drop on the file must not land in the folder.
/// Folders always show their full name; only a file can be mistaken for one.
/// Shortcuts never show their extension, whatever the setting.
pub(crate) fn a_file_may_show_as(folder: &Path, name: &str, extensions_hidden: bool) -> bool {
    let wanted = name.to_lowercase();
    let Ok(entries) = std::fs::read_dir(folder) else {
        return false;
    };
    entries.flatten().any(|entry| {
        let path = entry.path();
        path.extension().is_some_and(|extension| {
            extensions_hidden
                || ["lnk", "url", "pif"]
                    .iter()
                    .any(|always| extension.eq_ignore_ascii_case(always))
        }) && path
            .file_stem()
            .is_some_and(|stem| stem.to_string_lossy().to_lowercase() == wanted)
            && !entry.file_type().is_ok_and(|kind| kind.is_dir())
    })
}

/// Pure choice of the destination. `explorer_folder` is the folder the active
/// Explorer tab shows (None for virtual folders), `desktop_folder` the user's
/// Desktop, `item_name` the list item under the cursor in that same process.
pub(crate) fn choose_destination(
    root: RootKind,
    permitted: bool,
    explorer_folder: Option<PathBuf>,
    item_name: Option<&str>,
    desktop_folder: Option<PathBuf>,
    is_dir: impl Fn(&Path) -> bool,
) -> DropDestination {
    if !permitted {
        return DropDestination::Downloads;
    }
    match root {
        RootKind::Explorer => match explorer_folder.filter(|p| is_dir(p)) {
            Some(current) => match item_folder(&current, item_name, &is_dir) {
                Some(path) => DropDestination::Folder {
                    path,
                    source: DestinationSource::ExplorerItem,
                },
                None => DropDestination::Folder {
                    path: current,
                    source: DestinationSource::Explorer,
                },
            },
            None => DropDestination::Downloads,
        },
        RootKind::Desktop => match desktop_folder.filter(|p| is_dir(p)) {
            Some(path) => DropDestination::Folder {
                path,
                source: DestinationSource::Desktop,
            },
            None => DropDestination::Downloads,
        },
        RootKind::Other => DropDestination::Downloads,
    }
}

/// The folder still exists, is a directory, and can be resolved. Checked when
/// the destination is chosen and again after the sharer approves.
pub(crate) fn directory_is_usable(path: &Path) -> bool {
    path.is_dir() && std::fs::canonicalize(path).is_ok()
}

/// Map a normalized drop point to a screen pixel inside `frame`
/// (x, y, width, height), exactly like the replay of a pointer event.
pub(crate) fn map_drop_point(frame: (i32, i32, i32, i32), point: DropPoint) -> Option<(i32, i32)> {
    let (fx, fy, width, height) = frame;
    if width <= 0 || height <= 0 || !point.is_valid() {
        return None;
    }
    let px = fx as i64 + (point.x * (width - 1) as f64).round() as i64;
    let py = fy as i64 + (point.y * (height - 1) as f64).round() as i64;
    Some((i32::try_from(px).ok()?, i32::try_from(py).ok()?))
}

/// Byte accounting for one incoming file stream: the stream must deliver
/// exactly the size the request declared (the chunk channel is unbounded, so
/// overflow is cut off at the first excess chunk, not at the end).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IncomingFile {
    declared: u64,
    received: u64,
}

impl IncomingFile {
    pub(crate) fn new(declared: u64) -> Self {
        Self {
            declared,
            received: 0,
        }
    }

    pub(crate) fn accept_chunk(&mut self, len: usize) -> Result<(), FileTransferError> {
        let next = self.received.saturating_add(len as u64);
        if next > self.declared {
            return Err(FileTransferError::SizeMismatch);
        }
        self.received = next;
        Ok(())
    }

    pub(crate) fn finish(&self) -> Result<u64, FileTransferError> {
        if self.received == self.declared {
            Ok(self.received)
        } else {
            Err(FileTransferError::SizeMismatch)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OP: &str = "0123456789abcdef0123456789abcdef";

    fn req(files: &[(&str, u64)]) -> DropRequest {
        DropRequest {
            operation_id: OP.to_string(),
            files: files
                .iter()
                .map(|(n, s)| DropFile {
                    name: (*n).to_string(),
                    size: *s,
                })
                .collect(),
            point: None,
        }
    }

    #[test]
    fn plain_names_are_accepted_unchanged() {
        for name in [
            "raport.pdf",
            "zdjęcie 1.jpg",
            ".gitignore",
            "a",
            "archiwum.tar.gz",
            "Ünïcødé ✓.txt",
            "COM10.txt",
            "LPT.txt",
            "CONSOLE.md",
            "مرحبا.txt",
            "שלום.txt",
        ] {
            assert_eq!(validate_remote_file_name(name), Ok(name), "{name}");
        }
    }

    #[test]
    fn traversal_and_platform_tricks_are_refused() {
        use FileTransferError::*;
        let cases: &[(&str, FileTransferError)] = &[
            ("", EmptyName),
            ("..", NameIsDotSegment),
            (".", NameIsDotSegment),
            ("../etc/passwd", NameHasSeparator),
            ("..\\Windows\\win.ini", NameHasSeparator),
            ("C:evil.txt", NameHasSeparator),
            ("plik.txt:ukryty", NameHasSeparator),
            ("dir/plik", NameHasSeparator),
            ("a\u{0}b", NameHasControlCharacter),
            ("a\nb", NameHasControlCharacter),
            ("CON", NameReservedOnWindows),
            ("nul.txt", NameReservedOnWindows),
            ("Com1.tar.gz", NameReservedOnWindows),
            ("plik.", NameHasTrailingDotOrSpace),
            ("plik ", NameHasTrailingDotOrSpace),
            (" plik", NameHasTrailingDotOrSpace),
            ("wild*card", NameHasSeparator),
            ("faktura\u{202e}gpj.exe", NameHasControlCharacter),
            ("a\u{200b}b.txt", NameHasControlCharacter),
            ("\u{2067}x\u{2069}.txt", NameHasControlCharacter),
            ("a\u{200f}.txt", NameHasControlCharacter),
            ("\u{feff}bom.txt", NameHasControlCharacter),
            ("COM\u{b9}.txt", NameReservedOnWindows),
            ("lpt\u{b3}", NameReservedOnWindows),
            ("COM0.log", NameReservedOnWindows),
            ("LPT0", NameReservedOnWindows),
            ("CONIN$", NameReservedOnWindows),
            ("conout$.txt", NameReservedOnWindows),
            ("CLOCK$", NameReservedOnWindows),
        ];
        for (name, want) in cases {
            assert_eq!(validate_remote_file_name(name), Err(*want), "{name:?}");
        }
        assert_eq!(
            validate_remote_file_name(&"x".repeat(256)),
            Err(NameTooLong)
        );
        assert_eq!(
            validate_remote_file_name(&"x".repeat(255)).map(str::len),
            Ok(255)
        );
    }

    #[test]
    fn request_limits_and_duplicates() {
        use FileTransferError::*;
        assert_eq!(
            validate_drop_request(&req(&[("a.txt", 3), ("b.txt", 4)])),
            Ok(7)
        );
        assert_eq!(validate_drop_request(&req(&[])), Err(NoFiles));
        assert_eq!(
            validate_drop_request(&req(&[("a.txt", MAX_FILE_BYTES + 1)])),
            Err(FileTooLarge)
        );
        assert_eq!(
            validate_drop_request(&req(&[("A.txt", 1), ("a.TXT", 1)])),
            Err(DuplicateName)
        );
        let many: Vec<(String, u64)> = (0..=MAX_FILES_PER_REQUEST)
            .map(|i| (format!("f{i}"), 1))
            .collect();
        let many_ref: Vec<(&str, u64)> = many.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        assert_eq!(validate_drop_request(&req(&many_ref)), Err(TooManyFiles));
        let big: Vec<(String, u64)> = (0..5)
            .map(|i| (format!("big{i}"), MAX_FILE_BYTES))
            .collect();
        let big_ref: Vec<(&str, u64)> = big.iter().map(|(n, s)| (n.as_str(), *s)).collect();
        assert_eq!(validate_drop_request(&req(&big_ref)), Err(RequestTooLarge));
        let mut bad = req(&[("a", 1)]);
        bad.operation_id = "XYZ".into();
        assert_eq!(validate_drop_request(&bad), Err(InvalidOperationId));
        let mut upper = req(&[("a", 1)]);
        upper.operation_id = OP.to_uppercase();
        assert_eq!(validate_drop_request(&upper), Err(InvalidOperationId));
    }

    #[test]
    fn destination_never_leaves_dir_and_numbers_collisions() {
        let dir = Path::new("dest");
        let taken = |p: &Path| p == dir.join("raport.pdf") || p == dir.join("raport (2).pdf");
        assert_eq!(
            unique_destination(dir, "raport.pdf", taken),
            Ok(dir.join("raport (3).pdf"))
        );
        assert_eq!(
            unique_destination(dir, "nowy.txt", taken),
            Ok(dir.join("nowy.txt"))
        );
        assert_eq!(
            unique_destination(dir, ".env", |p| p == dir.join(".env")),
            Ok(dir.join(".env (2)"))
        );
        assert_eq!(
            unique_destination(dir, "../x", |_| false),
            Err(FileTransferError::NameHasSeparator)
        );
        assert_eq!(
            unique_destination(dir, "a", |_| true),
            Err(FileTransferError::NoFreeName)
        );
    }

    #[test]
    fn stream_must_match_declared_size() {
        let mut f = IncomingFile::new(10);
        assert_eq!(f.accept_chunk(4), Ok(()));
        assert_eq!(
            f.finish(),
            Err(FileTransferError::SizeMismatch),
            "short stream"
        );
        assert_eq!(f.accept_chunk(6), Ok(()));
        assert_eq!(f.finish(), Ok(10));
        assert_eq!(
            f.accept_chunk(1),
            Err(FileTransferError::SizeMismatch),
            "overflow cut at first excess chunk"
        );
        assert_eq!(IncomingFile::new(0).finish(), Ok(0));
    }

    #[test]
    fn request_round_trips_as_camel_case_json() {
        let r = req(&[("a.txt", 3)]);
        let json = serde_json::to_string(&r).unwrap();
        assert_eq!(
            json,
            format!(r#"{{"operationId":"{OP}","files":[{{"name":"a.txt","size":3}}]}}"#)
        );
        assert_eq!(serde_json::from_str::<DropRequest>(&json).unwrap(), r);
        assert_eq!(
            FileTransferError::NameHasSeparator.code(),
            "name-has-separator"
        );
    }

    fn pt(x: f64, y: f64) -> DropPoint {
        DropPoint { x, y }
    }

    #[test]
    fn drop_point_is_optional_validated_and_camel_case() {
        // Old peers send no point: still parses, no point.
        let old = format!(r#"{{"operationId":"{OP}","files":[{{"name":"a.txt","size":3}}]}}"#);
        assert_eq!(serde_json::from_str::<DropRequest>(&old).unwrap().point, None);
        let mut r = req(&[("a.txt", 3)]);
        r.point = Some(pt(0.25, 1.0));
        let json = serde_json::to_string(&r).unwrap();
        assert!(json.ends_with(r#""point":{"x":0.25,"y":1.0}}"#), "{json}");
        assert_eq!(serde_json::from_str::<DropRequest>(&json).unwrap(), r);
        assert_eq!(validate_drop_request(&r), Ok(3));
        for (x, y) in [
            (-0.01, 0.5),
            (0.5, 1.01),
            (f64::NAN, 0.5),
            (0.5, f64::INFINITY),
        ] {
            r.point = Some(pt(x, y));
            assert_eq!(
                validate_drop_request(&r),
                Err(FileTransferError::InvalidDropPoint),
                "{x} {y}"
            );
        }
        assert_eq!(FileTransferError::InvalidDropPoint.code(), "invalid-drop-point");
    }

    #[test]
    fn drop_point_maps_like_a_pointer_event() {
        let frame = (100, -50, 801, 601);
        assert_eq!(map_drop_point(frame, pt(0.0, 0.0)), Some((100, -50)));
        assert_eq!(map_drop_point(frame, pt(1.0, 1.0)), Some((900, 550)));
        assert_eq!(map_drop_point(frame, pt(0.5, 0.5)), Some((500, 250)));
        assert_eq!(map_drop_point((0, 0, 0, 10), pt(0.5, 0.5)), None);
        assert_eq!(map_drop_point(frame, pt(2.0, 0.5)), None);
    }

    #[test]
    fn root_classes_and_share_scope() {
        assert_eq!(classify_root_class("CabinetWClass"), RootKind::Explorer);
        assert_eq!(classify_root_class("Progman"), RootKind::Desktop);
        assert_eq!(classify_root_class("WorkerW"), RootKind::Desktop);
        assert_eq!(classify_root_class("Notepad"), RootKind::Other);
        assert_eq!(classify_root_class("cabinetwclass"), RootKind::Other);
        // A window share never reaches another window; a screen share does.
        assert!(!root_is_permitted(true, false));
        assert!(root_is_permitted(true, true));
        assert!(root_is_permitted(false, false));
    }

    #[test]
    fn destination_choice_follows_explorer_item_desktop_then_downloads() {
        let current = PathBuf::from("C:\\Users\\x\\Projects");
        let desktop = PathBuf::from("C:\\Users\\x\\Desktop");
        let dirs = [current.clone(), desktop.clone(), current.join("Photos")];
        let is_dir = |p: &Path| dirs.iter().any(|d| d == p);
        let choose = |root, permitted, folder: Option<&PathBuf>, item: Option<&str>| {
            choose_destination(
                root,
                permitted,
                folder.cloned(),
                item,
                Some(desktop.clone()),
                is_dir,
            )
        };
        // The Explorer folder itself.
        let d = choose(RootKind::Explorer, true, Some(&current), None);
        assert_eq!(
            d,
            DropDestination::Folder {
                path: current.clone(),
                source: DestinationSource::Explorer
            }
        );
        assert_eq!(d.source_code(), "explorer");
        // A sub-folder under the cursor.
        let d = choose(RootKind::Explorer, true, Some(&current), Some("Photos"));
        assert_eq!(
            d,
            DropDestination::Folder {
                path: current.join("Photos"),
                source: DestinationSource::ExplorerItem
            }
        );
        assert_eq!(d.source_code(), "explorer-item");
        // A plain file under the cursor, a missing folder, traversal: current folder.
        for item in ["notes.txt", "Missing", "..", "..\\Desktop", "a/b", ""] {
            assert_eq!(
                choose(RootKind::Explorer, true, Some(&current), Some(item)).source_code(),
                "explorer",
                "{item:?}"
            );
        }
        // Virtual folder (no path) or vanished folder: Downloads.
        assert_eq!(choose(RootKind::Explorer, true, None, None), DropDestination::Downloads);
        let gone = PathBuf::from("C:\\gone");
        assert_eq!(
            choose(RootKind::Explorer, true, Some(&gone), None),
            DropDestination::Downloads
        );
        // Desktop.
        assert_eq!(choose(RootKind::Desktop, true, None, None).source_code(), "desktop");
        // Not permitted (window share, other window) or any other window: Downloads.
        assert_eq!(
            choose(RootKind::Explorer, false, Some(&current), None),
            DropDestination::Downloads
        );
        assert_eq!(
            choose(RootKind::Desktop, false, None, None),
            DropDestination::Downloads
        );
        assert_eq!(choose(RootKind::Other, true, None, None), DropDestination::Downloads);
        assert_eq!(DropDestination::Downloads.source_code(), "downloads");
    }

    #[test]
    fn a_file_shown_without_its_extension_is_not_taken_for_a_folder() {
        let dir = std::env::temp_dir().join(format!("petal-shown-name-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for sub in ["foo", "bar", "v1", "v1.2"] {
            std::fs::create_dir_all(dir.join(sub)).unwrap();
        }
        std::fs::write(dir.join("Foo.zip"), b"x").unwrap();
        std::fs::write(dir.join("notes"), b"x").unwrap();
        std::fs::write(dir.join("bar.LNK"), b"x").unwrap();
        let hidden = |name| a_file_may_show_as(&dir, name, true);
        assert!(hidden("foo"), "Foo.zip also shows as foo");
        assert!(!hidden("v1"), "v1.2 is a folder and shows its whole name");
        assert!(!hidden("notes"), "no extension to hide");
        assert!(!a_file_may_show_as(&dir, "foo", false), "Foo.zip shows as Foo.zip");
        assert!(a_file_may_show_as(&dir, "bar", false), "a shortcut never shows .lnk");
        assert!(!a_file_may_show_as(&dir.join("missing"), "foo", true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn usable_directory_must_exist_and_be_a_directory() {
        let dir = std::env::temp_dir().join(format!("petal-drop-dest-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("f.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(directory_is_usable(&dir));
        assert!(!directory_is_usable(&file));
        assert!(!directory_is_usable(&dir.join("missing")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn contract_fixture_vectors_match_the_request_rules() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../../../../contracts/petal-contracts.json")).unwrap();
        let contract = &fixture["remoteFileDropRequest"];
        assert_eq!(contract["topic"], REMOTE_FILE_TRANSFER_TOPIC);
        assert_eq!(contract["optionalFields"], serde_json::json!(["point"]));
        let vectors = contract["vectors"].as_array().unwrap();
        assert_eq!(vectors.len(), 3);
        for vector in vectors {
            let request: DropRequest = serde_json::from_value(vector["body"].clone()).unwrap();
            assert_eq!(
                validate_drop_request(&request).is_ok(),
                vector["valid"].as_bool().unwrap(),
                "{}",
                vector["name"]
            );
            // The wire form is exactly the fixture body (no extra fields).
            assert_eq!(serde_json::to_value(&request).unwrap(), vector["body"]);
        }
    }
}
