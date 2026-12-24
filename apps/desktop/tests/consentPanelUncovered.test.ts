// The sharer answers remote-control questions in a small panel of its own.
// Nothing Petal draws may cover its buttons: not a toast inside that webview,
// not another topmost window.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const read = (rel: string) => readFileSync(new URL(rel, import.meta.url), 'utf8').replace(/\r/g, '');
const layout = read('../src/routes/+layout.svelte');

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
