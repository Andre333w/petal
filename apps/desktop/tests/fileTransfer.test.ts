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
  fileDropViewerMessage,
  formatFileSize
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

test('the control overlay sends drops only through the grant-checked command', () => {
  assert.match(controlRoute, /listen<string\[\]>\(EVENTS\.remoteFileDrop,/);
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

test('file-drop code never logs names or paths', () => {
  for (const line of fileDropRs.split('\n').filter((l) => /log::(info|warn|debug|error)!/.test(l))) {
    assert.doesNotMatch(line, /\.name|path|file_name/, line.trim());
  }
});

test('pull (feature 2): controller copy messages and one consent per copied batch', () => {
  assert.equal(fileDropViewerMessage(status('receiving')), 'Receiving 2 files…');
  assert.equal(fileDropViewerMessage(status('saved')), 'Saved 2 files to Downloads/Petal.');
  assert.equal(fileDropViewerMessage(status('pullDenied', { reason: 'consent-denied' })), 'The sharer declined to share the copied files.');
  assert.match(consentRoute, /current\?\.kind === 'fileDrop' \|\| current\?\.kind === 'filePull'/);
  assert.match(consentRoute, /wants to copy/);
  // The host offers only after consent; the controller accepts only its own Copy.
  assert.match(fileDropRs, /kind: PendingKind::Pull \{ paths, sizes \}/);
  assert.match(fileDropRs, /take_expected_pull\(&request\.operation_id, sender, window_id, &grant_token\)/);
  const rc = read('../src-tauri/src/remote_control.rs');
  assert.match(rc, /file_drop::expect_pull\(&operation_id, &target_user_id, window_id, &grant_token\);/);
  assert.match(rc, /Err\(remote_clipboard::ClipboardError::FileTransfer\) => \{/);
});
