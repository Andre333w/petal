// When Windows refuses to bring the shared window to the front, a remote click
// is lost and only the sharer can fix it. They get one short notice.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import {
  SHARER_FOREGROUND_NOTICE_INTERVAL_MS,
  sharerForegroundNotice
} from '../src/lib/remoteControlFeedback.ts';

const read = (rel: string) => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r/g, '');
const refused = { status: 'notForeground', windowId: 3, ownerIdentity: null };

test('the sharer is told once per window, then again after the interval', () => {
  const shown = new Map<number, number>();
  assert.match(sharerForegroundNotice(refused, shown, 1_000) ?? '', /Click it once to bring it to the front/);
  assert.equal(sharerForegroundNotice(refused, shown, 1_000 + SHARER_FOREGROUND_NOTICE_INTERVAL_MS - 1), null);
  assert.ok(sharerForegroundNotice({ ...refused, windowId: 4 }, shown, 1_500), 'another window has its own limit');
  assert.ok(sharerForegroundNotice(refused, shown, 1_000 + SHARER_FOREGROUND_NOTICE_INTERVAL_MS));
});

test('the controller and other statuses never trigger it or use up the limit', () => {
  const shown = new Map<number, number>();
  assert.equal(sharerForegroundNotice({ ...refused, ownerIdentity: 'sharer' }, shown, 0), null);
  assert.equal(sharerForegroundNotice({ ...refused, status: 'occluded' }, shown, 0), null);
  assert.equal(shown.size, 0);
});

test('the host leaves the owner empty and the controller fills it in', () => {
  const rust = read('../src-tauri/src/remote_control.rs');
  const start = rust.indexOf('\nfn notify_replay_failure(');
  assert.ok(start >= 0);
  assert.match(rust.slice(start, rust.indexOf('\n}\n', start)), /owner_identity: None,/);
  assert.match(rust, /emit_status\(\s*app,\s*RemoteControlStatus \{\s*window_id: message\.window_id,\s*owner_identity: Some\(message\.controller_id\.clone\(\)\),/);
});

test('ToastHost shows it without replacing a question or an ambient status', () => {
  const host = read('../src/lib/components/ToastHost.svelte');
  const start = host.indexOf("case 'notForeground': {");
  assert.ok(start >= 0);
  const body = host.slice(start, host.indexOf('\n      }\n', start));
  const guard = body.indexOf('if (visible && (action || !dismissible)) break;');
  const notice = body.indexOf('sharerForegroundNotice(status, foregroundNoticeShownAt, Date.now())');
  assert.ok(guard >= 0 && notice > guard, 'a skipped notice must not use up the limit');
  assert.match(body, /if \(notice\) show\(\{ variant: 'degraded', message: notice, autoDismiss: true \}\);/);
});
