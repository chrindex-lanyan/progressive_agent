import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const source = name => readFileSync(new URL(`../../static/${name}`, import.meta.url), 'utf8');

test('pending approval card slides out above the composer outside both form and transcript', () => {
  const html = source('index.html');
  const chat = html.match(/<main id="chat-section"[^>]*>([\s\S]*?)<\/main>/)?.[1];
  assert.ok(chat);
  const dock = chat.indexOf('<section id="pending-approval-dock"');
  const composer = chat.indexOf('<form id="composer-form"');
  assert.ok(dock > 0 && composer > dock, 'approval card must precede the composer');
  assert.match(chat, /<div id="approval-dock-shell"[^>]*>\s*<div class="approval-dock-clip">\s*<section id="pending-approval-dock"[^>]*aria-labelledby="pending-approval-heading" tabindex="-1" hidden>\s*<h2 id="pending-approval-heading"[^>]*>[\s\S]*?<\/h2>\s*<ul id="pending-approval-list"[^>]*><\/ul>\s*<\/section>\s*<\/div>\s*<\/div>\s*<p id="approvals-status"[^>]*role="status"[^>]*><\/p>\s*<form id="composer-form"/);
  assert.doesNotMatch(chat.slice(composer), /id="pending-approval-dock"/);
  assert.match(chat, /<button id="handle-approval"[^>]*aria-controls="pending-approval-dock"/);
  assert.match(source('app.mjs'), /\$\('handle-approval'\)\.onclick\s*=\s*\(\)\s*=>\s*\{\s*\$\('pending-approval-dock'\)\.focus\(\)/);
  const styles = source('styles.css');
  assert.match(styles, /\.approval-dock-shell\{[^}]*display:grid;grid-template-rows:0fr/);
  assert.match(styles, /\.approval-dock-shell:has\(> \.approval-dock-clip > #pending-approval-dock:not\(\[hidden\]\)\)\{grid-template-rows:1fr\}/);
  assert.match(styles, /@keyframes approval-dock-in\{/);
});

test('the approvals live region is a polite atomic status', () => {
  const html = source('index.html');
  const tag = html.match(/<p id="approvals-status"[^>]*>/)?.[0] ?? '';
  assert.match(tag, /aria-live="polite"/);
  assert.match(tag, /aria-atomic="true"/);
  assert.match(tag, /role="status"/);
});
