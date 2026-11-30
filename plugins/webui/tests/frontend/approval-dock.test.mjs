import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

const source = name => readFileSync(new URL(`../../static/${name}`, import.meta.url), 'utf8');

test('pending approval dock follows the composer outside both form and transcript', () => {
  const html = source('index.html');
  const chat = html.match(/<main id="chat-section"[^>]*>([\s\S]*?)<\/main>/)?.[1];
  assert.ok(chat);
  assert.doesNotMatch(chat.slice(0, chat.indexOf('<form id="composer-form"')), /id="pending-approval-dock"/);
  assert.match(chat, /<form id="composer-form"[^>]*>[\s\S]*?<textarea id="composer-input"[\s\S]*?<\/form>\s*<section id="pending-approval-dock"[^>]*aria-labelledby="pending-approval-heading" tabindex="-1" hidden>\s*<h2 id="pending-approval-heading"[^>]*>[^<]*<\/h2>\s*<ul id="pending-approval-list"[^>]*><\/ul>\s*<\/section>\s*<p id="approvals-status"[^>]*role="status"><\/p>\s*$/);
  assert.match(chat, /<button id="handle-approval"[^>]*aria-controls="pending-approval-dock"/);
  assert.match(source('app.mjs'), /\$\('handle-approval'\)\.onclick\s*=\s*\(\)\s*=>\s*\{\s*\$\('pending-approval-dock'\)\.focus\(\)/);
});

test('the approvals live region is a polite atomic status', () => {
  const html = source('index.html');
  const tag = html.match(/<p id="approvals-status"[^>]*>/)?.[0] ?? '';
  assert.match(tag, /aria-live="polite"/);
  assert.match(tag, /aria-atomic="true"/);
  assert.match(tag, /role="status"/);
});
