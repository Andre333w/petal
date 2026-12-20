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
        }
    }
}

/// One file of a drop request, as declared by the sender.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DropFile {
    pub(crate) name: String,
    pub(crate) size: u64,
}

/// The batch the host is asked about once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DropRequest {
    pub(crate) operation_id: String,
    pub(crate) files: Vec<DropFile>,
}

pub(crate) fn operation_id_is_valid(value: &str) -> bool {
    value.len() == FILE_TRANSFER_OPERATION_ID_HEX_LENGTH
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

const WINDOWS_RESERVED: [&str; 22] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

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
    if name.chars().any(char::is_control) {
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
}
