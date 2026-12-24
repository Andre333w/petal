// File transfer, stage 1 (drop files onto a remote share). Pure copy/limit
// helpers plus source-grep wiring checks: the Rust unit tests in
// remote_file_transfer.rs / remote_control_file_drop.rs prove the rules; this
// file proves the routes, IPC names and command registration are wired.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { COMMANDS, EVENTS } from '../src/lib/ipc.ts';
import {
  MAX_DROP_FILES,
  fileDropBlockedMessage,
  fileDropSendErrorMessage,
  fileDropViewerMessage,
  formatFileSize,
  freeTransferLabel,
  freeTransferNextEnabled
} from '../src/lib/fileTransfer.ts';

const read = (rel: string) => readFileSync(new URL(rel, import.meta.url), 'utf8');
const controlRoute = read('../src/routes/compositor/control/+page.svelte');
const consentRoute = read('../src/routes/control-consent/+page.svelte');
const libRs = read('../src-tauri/src/lib.rs');
const fileDropRs = read('../src-tauri/src/remote_control_file_drop.rs');
const transferRs = read('../src-tauri/src/remote_file_transfer.rs');
const compositorRs = read('../src-tauri/src/windows_compositor.rs');

const status = (s: string, extra: Record<string, unknown> = {}) =>
  ({ role: 'viewer', windowId: 1, peerIdentity: 'h', operationId: 'x', status: s, fileCount: 2, ...extra }) as never;

test('viewer banner shows what the host really saved and why not', () => {
  assert.equal(fileDropViewerMessage(status('saved', { fileCount: 2, totalCount: 2 })), 'The sharer saved 2 files.');
  assert.equal(
    fileDropViewerMessage(status('partial', { fileCount: 1, totalCount: 3, reason: 'write-failed' })),
    "The sharer saved 1 of 3 files: the sharer's disk did not accept the file"
  );
  assert.equal(
    fileDropViewerMessage(status('denied', { reason: 'file-too-large' })),
    'The files were refused: a file is larger than 512 MB.'
  );
  assert.equal(fileDropSendErrorMessage('file-too-large'), 'The files were not sent: a file is larger than 512 MB.');
  assert.equal(fileDropSendErrorMessage('not-a-file'), 'The files were not sent: folders cannot be sent yet.');
  assert.equal(fileDropSendErrorMessage('name-reserved-on-windows'), 'The files were not sent: a file name is not allowed on Windows.');
  assert.equal(fileDropSendErrorMessage('publish file-drop request: x'), 'The files could not be sent.');
  assert.doesNotMatch(controlRoute, /Only plain files can be dropped/);
});

test('viewer banner copy uses counts and never a name', () => {
  assert.equal(fileDropViewerMessage(status('awaitingConsent')), 'Asking to send 2 files…');
  assert.equal(fileDropViewerMessage(status('sent', { fileCount: 1 })), 'Sent 1 file.');
  assert.equal(fileDropViewerMessage(status('denied', { reason: 'consent-timed-out' })), 'The sharer did not answer the file request.');
  assert.equal(fileDropViewerMessage(status('denied', { reason: 'consent-denied' })), 'The sharer declined the files.');
  assert.equal(fileDropViewerMessage({ ...(status('saved') as object), role: 'host' } as never), null);
});

test('a drop needs an active grant and respects the batch cap', () => {
  assert.match(fileDropBlockedMessage(false, 'tok', ['a']) ?? '', /Take control/);
  assert.match(fileDropBlockedMessage(true, null, ['a']) ?? '', /Take control/);
  assert.equal(fileDropBlockedMessage(true, 'tok', ['a']), null);
  const many = Array.from({ length: MAX_DROP_FILES + 1 }, (_, i) => String(i));
  assert.match(fileDropBlockedMessage(true, 'tok', many) ?? '', /at most 100/);
  assert.match(transferRs, /MAX_FILES_PER_REQUEST: usize = 100;/, 'TS cap mirrors Rust');
});

test('sizes are human readable', () => {
  assert.equal(formatFileSize(512), '512 B');
  assert.equal(formatFileSize(1536), '1.5 KB');
  assert.equal(formatFileSize(50 * 1024 * 1024), '50 MB');
});

test('IPC names match the Rust commands and event', () => {
  assert.equal(COMMANDS.remoteFileDropSend, 'remote_file_drop_send');
  assert.equal(COMMANDS.remoteControlAnswerFileDrop, 'remote_control_answer_file_drop');
  assert.equal(EVENTS.remoteFileTransferStatus, 'remote-file-transfer-status');
  assert.match(fileDropRs, /FILE_DROP_STATUS_EVENT: &str = "remote-file-transfer-status"/);
  // Registered for both desktop platforms (two invoke_handler lists).
  assert.equal(libRs.match(/remote_control::file_drop::remote_file_drop_send,/g)?.length, 2);
  assert.equal(libRs.match(/remote_control::file_drop::remote_control_answer_file_drop,/g)?.length, 2);
});

test('free file transfer (feature 4b) skips only the question, never the checks', () => {
  assert.equal(COMMANDS.shareFreeFileTransfer, 'share_free_file_transfer');
  assert.equal(COMMANDS.setShareFreeFileTransfer, 'set_share_free_file_transfer');
  assert.equal(libRs.match(/remote_control::file_drop::share_free_file_transfer,/g)?.length, 2);
  assert.equal(libRs.match(/remote_control::file_drop::set_share_free_file_transfer,/g)?.length, 2);
  const pullRs = read('../src-tauri/src/remote_control_file_pull.rs');
  const request = fileDropRs.slice(fileDropRs.indexOf('fn host_on_request'), fileDropRs.indexOf('fn skips_question'));
  const order = ['sender_holds_grant(', 'pending()', 'skips_question(', 'emit("control-consent-requested"'];
  const at = order.map((needle) => request.indexOf(needle));
  assert.ok(at.every((i) => i >= 0), JSON.stringify(at));
  assert.deepEqual([...at].sort((a, b) => a - b), at, 'grant, then pending entry, then the mode, then the prompt');
  const ask = pullRs.slice(pullRs.indexOf('fn ask_consent'));
  assert.ok(ask.indexOf('skips_question(') > 0);
  assert.ok(ask.indexOf('skips_question(') < ask.indexOf('emit("control-consent-requested"'));
  // Approval goes through the sharer's own answer path, which checks again.
  const approve = fileDropRs.slice(fileDropRs.indexOf('fn approve_without_question'), fileDropRs.indexOf('pub fn share_free_file_transfer'));
  assert.match(approve, /answer_file_drop_inner\(&app, &consent_id, true,/);
});

test('files can be copied from a shared desktop, but never clipboard text', () => {
  const rc = read('../src-tauri/src/remote_control.rs');
  const copy = rc.slice(rc.indexOf('fn execute_host_clipboard_copy'), rc.indexOf('fn apply_clipboard_copy_response'));
  const guard = copy.indexOf('foreground_is_on_display(window_id)');
  assert.ok(guard > 0 && guard < copy.indexOf('run_clipboard_shortcut('), 'checked before any key is sent');
  assert.match(copy, /Ok\(_\) if display_share => \{\s*fail\("display-share-text"\);\s*return None;/);
  assert.match(rc, /display_copy_request_is_bound\(request\) && state\.active_share_is_full_display\(request\.window_id\)/);
});

test('free file transfer: one native state behind every sharer control', () => {
  const regionRs = read('../src-tauri/src/region_window.rs');
  const meeting = read('../src/routes/meeting/[room]/+page.svelte');
  const region = read('../src/routes/region-window/+page.svelte');
  const hover = read('../src/routes/hover-tab/+page.svelte');
  const gallery = read('../src/lib/components/Gallery.svelte');
  const chrome = read('../src/lib/components/MeetingChrome.svelte');
  for (const name of ['free_file_transfer_summary', 'set_all_shares_free_file_transfer']) {
    assert.equal(libRs.match(new RegExp(`remote_control::file_drop::${name},`, 'g'))?.length, 2, name);
  }
  // Only apply_free_file_transfer writes the share record, and it tells everyone.
  assert.equal(fileDropRs.match(/state\.set_share_free_file_transfer\(/g)?.length, 1);
  const apply = fileDropRs.slice(fileDropRs.indexOf('fn apply_free_file_transfer'), fileDropRs.indexOf('pub fn set_share_free_file_transfer'));
  assert.match(apply, /"share-free-file-transfer-changed"/);
  assert.match(apply, /emit_region_view_options_changed/);
  assert.equal(EVENTS.shareFreeFileTransferChanged, 'share-free-file-transfer-changed');
  assert.match(regionRs, /file_drop::apply_free_file_transfer\(&app, &state, token, enabled\)/);
  // Meeting window, top right, and the collapsed pill.
  assert.match(gallery, /<div class="topbar-right">\s*(<!--[\s\S]*?-->\s*)?\{#if freeTransfer && freeTransfer\.shared > 0\}/);
  assert.match(chrome, /freeTransfer\.enabled > 0[\s\S]{0,80}pill-free-transfer/);
  assert.match(meeting, /EVENTS\.shareFreeFileTransferChanged,\s*\(\) => void refreshFreeTransfer\(\)/);
  // Petal View: title bar and menu. Hover tab: marker.
  assert.match(region, /shareActive && freeFileTransfer !== null/);
  assert.match(region, /onFreeFileTransfer: \(enabled\) => void setRegionFreeFileTransfer\(enabled\)/);
  assert.match(region, /liveSlateRemainingS,\s*freeFileTransfer\s*\)/);
  assert.match(hover, /EVENTS\.shareFreeFileTransferChanged/);
  assert.match(hover, /\{#if isFreeTransfer\}/);
});

test('free file transfer: while any share is on, a click is the way out', () => {
  assert.equal(freeTransferNextEnabled({ shared: 2, enabled: 0 }), true);
  assert.equal(freeTransferNextEnabled({ shared: 2, enabled: 1 }), false);
  assert.equal(freeTransferNextEnabled({ shared: 2, enabled: 2 }), false);
  assert.match(freeTransferLabel({ shared: 1, enabled: 0 }), /is off: you approve every file/);
  assert.match(freeTransferLabel({ shared: 1, enabled: 1 }), /is on: files move without asking you/);
  assert.match(freeTransferLabel({ shared: 3, enabled: 1 }), /on for 1 of 3 shares/);
});

test('the control overlay sends drops only through the grant-checked command', () => {
  // An unscoped listen hears drops on every other remote window as well.
  assert.match(controlRoute, /getCurrentWebviewWindow\(\)\.listen<RemoteFileDropEvent>\(EVENTS\.remoteFileDrop,/);
  assert.equal(controlRoute.match(/EVENTS\.remoteFileDrop\b/g)?.length, 1);
  assert.equal(EVENTS.remoteFileDrop, 'remote-file-drop');
  assert.match(compositorRs, /REMOTE_FILE_DROP_EVENT: &str = "remote-file-drop"/);
  assert.match(compositorRs, /forward_file_drops\(&overlay\);/);
  assert.match(controlRoute, /invoke\(COMMANDS\.remoteFileDropSend,/);
  assert.match(controlRoute, /fileDropBlockedMessage\(active, grantToken, paths\)/);
  assert.match(controlRoute, /unlistenFileDrop\?\.\(\)/, 'drop listener is released on unmount');
});

test('the consent panel asks once per batch and answers by operation id', () => {
  assert.match(consentRoute, /kind === 'fileDrop'/);
  assert.match(consentRoute, /invoke\(COMMANDS\.remoteControlAnswerFileDrop, \{\s*operationId: req\.operationId,/);
  assert.match(consentRoute, /\{#each fileDrop\.files as file/);
  assert.match(consentRoute, /a\.operationId === b\.operationId/, 'two batches from one controller are two prompts');
});

test('a file prompt goes away with its grant or offer, not with an unrelated status', () => {
  const onStatus = consentRoute.slice(consentRoute.indexOf('const unStatus'), consentRoute.indexOf('const unWithdrawn'));
  assert.match(onStatus, /s\.status === 'stopped' \|\| s\.status === 'disabled'\) \{\s*drop\(s\.windowId, s\.controllerId\);/);
  assert.equal(onStatus.match(/drop\(s\.windowId, s\.controllerId\);/g)?.length, 1, 'only teardown drops every kind');
  assert.equal(EVENTS.controlConsentWithdrawn, 'control-consent-withdrawn');
  const pullRs = read('../src-tauri/src/remote_control_file_pull.rs');
  assert.match(pullRs, /"control-consent-withdrawn"/);
  assert.equal(pullRs.match(/withdraw_question\(app, /g)?.length, 2, 'replaced and revoked offers');
  assert.match(consentRoute, /dropFileRequest\(event\.payload\.operationId\)/);
});

test('the consent card keeps its buttons inside the native panel', () => {
  const panelRs = read('../src-tauri/src/control_consent_windows.rs');
  const cap = /CONTROL_CONSENT_MAX_HEIGHT: f64 = (\d+)\.0/.exec(panelRs)?.[1];
  assert.ok(consentRoute.includes(`max-height: ${cap}px;`), 'the card and the panel share one cap');
});

test('file-drop code never logs names or paths', () => {
  for (const line of fileDropRs.split('\n').filter((l) => /log::(info|warn|debug|error)!/.test(l))) {
    assert.doesNotMatch(line, /\.name|path|file_name/, line.trim());
  }
});

test('pull (feature 2): lazy clipboard, one consent per offer at the first paste', () => {
  assert.equal(fileDropViewerMessage(status('pullDenied', { reason: 'consent-denied' })), 'The sharer declined to share the copied files.');
  assert.equal(fileDropViewerMessage(status('pullDenied', { reason: 'consent-timed-out' })), 'The sharer did not answer the copy request.');
  assert.equal(fileDropViewerMessage(status('pullDenied', { reason: 'not-a-file' })), 'The copied files could not be shared: folders cannot be sent yet.');
  assert.equal(fileDropViewerMessage(status('pullDenied', { reason: 'refused' })), 'The copied files could not be shared.');
  assert.match(consentRoute, /current\?\.kind === 'fileDrop' \|\| current\?\.kind === 'filePull'/);
  assert.match(consentRoute, /pasted \{fileDrop\.files\.length === 1/);
  const pullRs = read('../src-tauri/src/remote_control_file_pull.rs');
  const rc = read('../src-tauri/src/remote_control.rs');
  const lazyRs = read('../src-tauri/src/remote_file_lazy.rs');
  // The Copy asks nobody: the host keeps an offer and sends a manifest only.
  const offerFn = pullRs.slice(pullRs.indexOf('pub(crate) fn host_offer_pull'), pullRs.indexOf('async fn send_json_stream'));
  assert.doesNotMatch(offerFn, /ControlConsentRequestedPayload|control-consent-requested|PendingKind/);
  // The question is asked at the first fetch (the controller's local paste).
  const fetchFn = pullRs.slice(pullRs.indexOf('pub(super) fn host_on_fetch'), pullRs.indexOf('fn ask_consent'));
  assert.match(fetchFn, /FetchDecision::AskConsent \{ files \}/);
  assert.match(pullRs, /kind: PendingKind::Pull,/);
  assert.match(lazyRs, /Consent::NotAsked => \{\s+offer\.consent = Consent::Asked;/);
  // The controller accepts only its own recent Copy and an untouched clipboard.
  assert.match(pullRs, /take_expected_pull\(\s*&request\.operation_id,\s*sender,\s*window_id,\s*&grant_token,\s*sequence_now,?\s*\)/);
  assert.match(rc, /file_pull::expect_pull\(\s*&operation_id,\s*&target_user_id,\s*window_id,\s*&grant_token,\s*local_clipboard_sequence,?\s*\);/);
  assert.match(rc, /Err\(remote_clipboard::ClipboardError::FileTransfer\) => \{/);
  assert.match(rc, /file_pull::host_offer_pull\(/);
  // Pull saves nothing itself: no Downloads/Petal placement in the pull module.
  assert.doesNotMatch(pullRs, /downloads_petal_dir|place_without_overwrite|download_dir/);
});

test('pull (feature 2) never logs names or paths', () => {
  const sources = ['../src-tauri/src/remote_control_file_pull.rs', '../src-tauri/src/remote_file_lazy.rs', '../src-tauri/src/windows_file_clipboard.rs'];
  for (const file of sources) {
    const src = read(file);
    const logLines = src.split('\n').filter((l) => /log::(info|warn|debug|error)!/.test(l));
    assert.ok(logLines.length > 0 || file.endsWith('lazy.rs'), file);
    for (const line of logLines) {
      assert.doesNotMatch(line, /\.name|path|file_name|files\[/, line.trim());
    }
  }
});

test('drop target (feature 3): point travels overlay -> command -> host, destination only to the sharer', () => {
  // The overlay normalizes the OLE drop position and the route forwards it.
  assert.match(compositorRs, /DragDropEvent::Drop \{ paths, position \}/);
  assert.match(compositorRs, /fn normalize_drop_point\(/);
  assert.match(controlRoute, /event\.payload\.paths, event\.payload\.x, event\.payload\.y/);
  assert.match(controlRoute, /paths,\s*\/\/[^\n]*\n[^\n]*\n\s*x,\s*y/);
  // The wire request carries an optional point; the consent shows the folder.
  assert.match(transferRs, /pub\(crate\) point: Option<DropPoint>,/);
  assert.match(transferRs, /InvalidDropPoint => "invalid-drop-point"/);
  assert.match(fileDropRs, /destination: destination_display\(app, &destination\),/);
  assert.match(consentRoute, /They will be saved to \{dropDestination \?\? 'Downloads\/Petal'\}; nothing is replaced/);
  // A vanished folder refuses; it never silently falls back to Downloads.
  assert.match(fileDropRs, /rft::directory_is_usable\(path\)/);
  assert.match(fileDropRs, /Some\("no-destination"\)/);
});

test('the drop target module logs nothing and the host logs only the source code', () => {
  const targetRs = read('../src-tauri/src/windows_drop_target.rs');
  assert.doesNotMatch(targetRs, /log::|println!|eprintln!|dbg!/);
  assert.match(fileDropRs, /"file-transfer: drop target for window \{window_id\}: \{\}",\s*destination\.source_code\(\)/);
});
