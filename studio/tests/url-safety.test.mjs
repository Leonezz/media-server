import assert from 'node:assert/strict';
import test from 'node:test';
import { grafanaDashboardUrl, monitoringBaseUrl, monitoringUrl, sanitizeExternalHttpUrl } from '../src/core/url-safety.ts';

test('sanitizeExternalHttpUrl allows http and https URLs and strips credentials', () => {
  assert.equal(
    sanitizeExternalHttpUrl('http://127.0.0.1:3000'),
    'http://127.0.0.1:3000/',
  );
  assert.equal(
    sanitizeExternalHttpUrl('https://grafana.example.com/d/yams?kiosk=1'),
    'https://grafana.example.com/d/yams?kiosk=1',
  );
  assert.equal(
    sanitizeExternalHttpUrl('https://admin:secret@grafana.example.com/d/yams'),
    'https://grafana.example.com/d/yams',
  );
});

test('sanitizeExternalHttpUrl rejects unsafe schemes and malformed URLs', () => {
  for (const bad of [
    '',
    '   ',
    'javascript:alert(1)',
    'JaVaScRiPt:alert(document.domain)',
    'data:text/html,<script>alert(1)</script>',
    'vbscript:msgbox(1)',
    'blob:https://studio.example.com/123',
    'file:///etc/passwd',
    'not a url',
  ]) {
    assert.equal(sanitizeExternalHttpUrl(bad), '', `expected rejection for ${bad}`);
  }
  assert.equal(
    sanitizeExternalHttpUrl('javascript:alert(1)', 'http://127.0.0.1:3000'),
    'http://127.0.0.1:3000',
  );
});

test('invalid saved embeds stay disabled until explicitly cleared', () => {
  const base = 'https://monitor.example/grafana/';
  const rejected = monitoringUrl('data:text/plain,ignored');
  assert.equal(rejected, null);
  assert.equal(grafanaDashboardUrl(base, rejected), '');
  assert.equal(grafanaDashboardUrl(base, 'invalid'), '');
  assert.match(grafanaDashboardUrl(base, monitoringUrl(undefined)), /^https:\/\/monitor\.example\/grafana\/d\//);
  assert.equal(grafanaDashboardUrl(base, 'https://other.example/p?kiosk'), 'https://other.example/p?kiosk');
});

test('invalid monitoring API bases never produce relative requests', () => {
  for (const value of [null, '', '/local', 'http:missing', 'http:///missing', 'data:text/plain,1']) {
    assert.equal(monitoringBaseUrl(value), '');
  }
  assert.equal(monitoringBaseUrl('https://a:b@monitor.example/traces///?q=1#view'), 'https://monitor.example/traces');
});
