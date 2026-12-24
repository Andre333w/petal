// The sharer answers remote-control questions in a small panel of its own.
// Nothing Petal draws may cover its buttons: not a toast inside that webview,
// not another topmost window.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const read = (rel: string) => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r/g, '');
const layout = read('../src/routes/+layout.svelte');
const route = read('../src/routes/control-consent/+page.svelte');
const panelRs = read('../src-tauri/src/control_consent_windows.rs');

test('the root layout draws no toast in the consent panel', () => {
  const pattern = layout.match(/const isConsentPanel = \$derived\(\/(.+)\/\.test\(routePath\)\);/);
  assert.ok(pattern, 'isConsentPanel not found');
  const isConsentPanel = new RegExp(pattern[1]);
  // The panel loads the prerendered file, so the path can end in ".html".
  for (const path of ['/control-consent', '/control-consent.html', '/control-consent/']) {
    assert.ok(isConsentPanel.test(path), path);
  }
  for (const path of ['/main', '/meeting/room-1', '/window-picker', '/share-notice', '/compositor/control.html']) {
    assert.ok(!isConsentPanel.test(path), path);
  }

  const shell = layout.slice(layout.indexOf('{#if showAppShell}\n  <div'));
  const outsideShell = shell.slice(shell.indexOf('{:else}'));
  assert.match(outsideShell, /\{#if !isConsentPanel\}\s*<ToastHost \/>\s*\{\/if\}/);
  assert.equal(outsideShell.match(/<ToastHost \/>/g)?.length, 1);
  // The main window keeps its toasts.
  assert.match(shell.slice(0, shell.indexOf('{:else}')), /<ToastHost \/>/);
});

test('every presentation puts the Windows consent panel back on top', () => {
  const start = panelRs.indexOf('\nfn show_without_activate(');
  assert.ok(start >= 0);
  const show = panelRs.slice(start, panelRs.indexOf('\n}\n', start));
  assert.match(show, /SetWindowPos\(\s*hwnd,\s*Some\(windows::Win32::UI::WindowsAndMessaging::HWND_TOPMOST\),/);
  assert.doesNotMatch(show, /SWP_NOZORDER/);
  assert.match(show, /SWP_NOACTIVATE/, 'raising the panel must not take focus from the shared app');
  // The visible countdown is what presents the panel again every second.
  assert.match(route, /if \(current && queue\.length >= 0 && secondsLeft >= 0\) void reveal\(\);/);
});
