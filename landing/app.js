const navigation = document.querySelector('nav');
const header = document.querySelector('header');
const menu = document.querySelector('.menu');
const languages = document.querySelector('.languages');
const statusMessage = document.querySelector('[role=status]');
const translations = [...document.querySelectorAll('[data-en]')].map(node => ({
  node, 'zh-CN': node.textContent, en: node.dataset.en,
}));

function setLanguage(lang) {
  document.documentElement.lang = lang;
  for (const entry of translations) entry.node.textContent = entry[lang];
  for (const button of languages.querySelectorAll('button')) {
    button.setAttribute('aria-pressed', String(button.lang === lang));
  }
  for (const button of document.querySelectorAll('.copy')) {
    button.title = lang === 'en' ? 'Copy' : '复制';
    button.setAttribute('aria-label', button.title);
  }
}

for (const button of languages.querySelectorAll('button')) {
  button.addEventListener('click', () => {
    setLanguage(button.lang);
    updateRoute();
    languages.open = false;
    languages.querySelector('summary').focus();
    try { localStorage.setItem('yams-language', button.lang); } catch { /* Storage may be disabled. */ }
  });
}

function toggleMenu(open) {
  navigation.classList.toggle('visible', open);
  menu.setAttribute('aria-expanded', String(open));
  if (open) navigation.querySelector('a').focus();
}

menu.addEventListener('click', () => toggleMenu(!navigation.classList.contains('visible')));
document.addEventListener('focusin', event => {
  if (!header.contains(event.target)) toggleMenu(false);
  if (!languages.contains(event.target)) languages.open = false;
});
document.addEventListener('click', event => {
  if (!menu.contains(event.target)) toggleMenu(false);
  if (!languages.contains(event.target)) languages.open = false;
});
document.addEventListener('keydown', event => {
  if (event.key !== 'Escape') return;
  if (languages.open) {
    languages.open = false;
    languages.querySelector('summary').focus();
  }
  if (navigation.classList.contains('visible')) {
    toggleMenu(false);
    menu.focus();
  }
});

const links = [...navigation.querySelectorAll('a')];
const sections = links.map(link => document.querySelector(link.hash));
let activeSection = -1;

function updateNavigation(step) {
  const atBottom = window.scrollY + window.innerHeight >= document.documentElement.scrollHeight - 2;
  const marker = header.offsetHeight + 32;
  let current = atBottom ? sections.length - 1 :
    sections.findLastIndex(section => section.getBoundingClientRect().top <= marker);
  if (current <= 1) current = step > 0 ? 1 : 0;
  if (current === activeSection) return;
  activeSection = current;
  links.forEach((link, index) => {
    if (index === current) link.setAttribute('aria-current', 'location');
    else link.removeAttribute('aria-current');
  });
}

function expandProtocol(id) {
  const target = document.getElementById(id);
  if (target?.matches('details[name=protocol]')) target.open = true;
}

// Expand before the browser computes the anchor's scroll position.
for (const link of document.querySelectorAll('#publish-link, #trace-link')) {
  link.addEventListener('click', () => expandProtocol(link.hash.slice(1)));
}

let hideStatus;
function showStatus(text) {
  statusMessage.textContent = text;
  clearTimeout(hideStatus);
  hideStatus = setTimeout(() => { statusMessage.textContent = ''; }, 2200);
}

function addCopyButton(container) {
  const code = container.querySelector('code');
  const button = document.createElement('button');
  button.className = 'copy';
  button.innerHTML = '<svg aria-hidden="true"><use href="#copy"/></svg>';
  const icon = button.querySelector('use');
  let reset;
  button.addEventListener('click', async () => {
    const en = document.documentElement.lang === 'en';
    try {
      await navigator.clipboard.writeText(code.textContent);
      button.classList.add('copied');
      icon.setAttribute('href', '#check');
      showStatus(en ? 'Copied' : '已复制');
      clearTimeout(reset);
      reset = setTimeout(() => {
        button.classList.remove('copied');
        icon.setAttribute('href', '#copy');
      }, 1800);
    } catch {
      // Local files and non-secure origins may lack clipboard access.
      window.getSelection().selectAllChildren(code);
      showStatus(en ? 'Text selected. Copy it manually.' : '文字已选中，请手动复制。');
    }
  });
  container.appendChild(button);
}

document.querySelectorAll('.endpoint, .command').forEach(addCopyButton);
let lang = 'zh-CN';
try { if (localStorage.getItem('yams-language') === 'en') lang = 'en'; } catch { /* Keep default. */ }
setLanguage(lang);

const journey = document.querySelector('.journey');
const hero = document.querySelector('.hero');
const cover = document.querySelector('.cover');
const chapters = [...document.querySelectorAll('.chapter')];
const steps = [...document.querySelectorAll('.scrubber a')];
const advance = document.querySelector('.advance');
const anchor = document.querySelector('#architecture');
const studio = document.querySelector('.studio-shot');
const reducedMotion = matchMedia('(prefers-reduced-motion: reduce)');
const canvas = document.querySelector('#hardware');
const canDraw = Boolean(canvas.getContext('2d') && window.Path2D?.prototype.roundRect && window.DOMMatrix);
const drawScene = canDraw && createMediaScene(canvas);
if (!canDraw) hero.classList.add('static-cover');
const groups = [...document.querySelectorAll('.ports, .codecs [role=group], #replay')];
const controls = Object.fromEntries(groups.map(group => [group.id, [...group.querySelectorAll('button')]]));
const selection = Object.fromEntries(groups.map(group => [
  group.id, group.querySelector('[aria-pressed=true]'),
]));
const wiring = createWiring(document.querySelector('.circuit'), controls.ingest, controls.egress);
let activeStep = -1;
let manualStep = 0;
let previousProgress = -1;
let pending = false;

const views = studio.querySelectorAll('button');
views.forEach(button => {
  button.addEventListener('click', () => {
    studio.dataset.view = button.dataset.view;
    views.forEach(view => view.setAttribute('aria-pressed', String(view === button)));
  });
});

function choose(id, button) {
  selection[id].setAttribute('aria-pressed', 'false');
  selection[id] = button;
  button.setAttribute('aria-pressed', 'true');
}

function updateRoute() {
  const en = document.documentElement.lang === 'en';
  const { ingest, egress, video, replay } = selection;
  const source = ingest.dataset.target;
  const sink = egress.dataset.target;
  const whip = source === 'webrtc';
  // WHIP negotiates Opus. WHEP can still play video when an upstream AAC track is skipped.
  const [aac, opus] = controls.audio;
  if (whip && selection.audio !== opus) choose('audio', opus);
  aac.disabled = whip;
  aac.title = whip ? (en ? 'WHIP uses Opus audio' : 'WHIP 音频仅支持 Opus') : '';
  const videoOnly = sink === 'webrtc' && selection.audio === aac;
  const enhanced = video !== controls.video[0] || selection.audio === opus;
  const tracks = video.textContent + ' + ' + selection.audio.textContent;
  const input = source === 'rtmp' && enhanced ? 'Enhanced RTMP' : ingest.textContent;
  const output = sink === 'rtmp' && enhanced ? 'Enhanced RTMP' : egress.textContent;
  const aacNote = en ? 'WHEP skips AAC' : 'WHEP 跳过 AAC 音轨';
  const opusNote = en ? 'WHIP uses Opus' : 'WHIP 仅支持 Opus 音频';
  const formats = { rtmp: enhanced ? 'Enhanced FLV' : 'FLV', rtsp: 'RTP', webrtc: 'WHEP', moq: 'LOC', 'http-flv': 'Enhanced FLV' };

  document.querySelectorAll('.in-protocol').forEach(node => { node.textContent = ingest.textContent; });
  document.querySelector('#in-format').textContent = source === 'rtmp' ? formats.rtmp : ingest.dataset.format;
  document.querySelector('#out-protocol').textContent = egress.textContent;
  document.querySelector('#publish-link').setAttribute('href', '#' + source);
  document.querySelector('#trace-link').setAttribute('href', '#' + sink);
  document.querySelector('#ingest-info').textContent = tracks + '  ·  ' + (whip ? opusNote : input);
  document.querySelector('#egress-info').textContent = videoOnly
    ? video.textContent + '  ·  ' + aacNote : tracks + '  ·  ' + formats[sink];
  document.querySelector('#gop-count').textContent = replay === controls.replay[0] ? '1' : '0';
  document.querySelector('#replay-mode').textContent = replay === controls.replay[0] ? 'CONFIG + GOP + LIVE' : 'CONFIG + LIVE';
  const caption = document.querySelector('.signal-caption');
  caption.textContent = videoOnly
    ? input + ' → ' + video.textContent + ' → WebRTC · ' + (en ? 'video only' : '仅视频')
    : input + ' → ' + tracks + ' → ' + output;
  document.querySelector('#egress [data-target=webrtc]').classList.toggle('video-only', selection.audio === aac);
  wiring.select(ingest, egress);
  previousProgress = -1;
  requestRender();
}

for (const group of groups) {
  for (const button of controls[group.id]) {
    button.addEventListener('click', () => {
      choose(group.id, button);
      updateRoute();
    });
  }
}
updateRoute();

function activate(step) {
  hero.style.setProperty('--enter', step < activeStep ? '-24px' : '24px');
  activeStep = step;
  chapters.forEach((chapter, i) => {
    chapter.inert = i !== step;
    if (i === step) steps[i].setAttribute('aria-current', 'step');
    else steps[i].removeAttribute('aria-current');
  });
  cover.inert = step !== 0 && canDraw;
  hero.classList.toggle('cutaway', step !== 0);
  advance.setAttribute('href', steps[step + 1]?.hash || '#features');
}

const clamp = value => Math.max(0, Math.min(1, value));
const studioSection = document.querySelector('#studio');

function render() {
  pending = false;
  const bounds = journey.getBoundingClientRect();
  const top = header.offsetHeight;
  const stride = anchor.offsetTop;
  const progress = stride ? 3 * clamp((top - bounds.top) / (3 * stride)) : manualStep;
  const step = progress > .28 && progress < 1 ? 1 : Math.round(progress);
  const studioBounds = studioSection.getBoundingClientRect();
  const shotTop = studioBounds.top + studio.offsetTop;
  if (step !== activeStep) activate(step);
  updateNavigation(step);

  if (progress !== previousProgress) {
    journey.style.setProperty('--progress', progress);
    const sockets = step && canDraw
      ? drawScene(progress, selection.replay === controls.replay[0], selection.video.textContent, selection.audio.textContent)
      : null;
    wiring.position(sockets);
    previousProgress = progress;
  }

  const reveal = reducedMotion.matches ? 1 : clamp((innerHeight - shotTop) / (innerHeight * .63));
  studio.style.setProperty('--tilt', (1 - reveal) * 15 + 'deg');
  studio.style.setProperty('--scale', .87 + .13 * reveal);
}

function requestRender() {
  if (!pending) requestAnimationFrame(render);
  pending = true;
}

function resize() {
  if (!menu.offsetWidth) toggleMenu(false);
  // Short screens and reduced-motion mode use the same four steps as a switcher.
  const pin = getComputedStyle(journey).getPropertyValue('--pin').trim() === '1';
  if (!pin && journey.classList.contains('scrolling')) manualStep = activeStep;
  journey.classList.toggle('scrolling', pin);
  previousProgress = -1;
  render();
}

function followHash(hash) {
  const step = steps.findIndex(link => link.hash === hash);
  if (step >= 0) manualStep = step;
  expandProtocol(hash.slice(1));
  requestRender();
}

document.addEventListener('click', event => {
  const link = event.target.closest('a[href^="#"]');
  if (link && !journey.classList.contains('scrolling')) followHash(link.hash);
});
window.addEventListener('hashchange', () => followHash(location.hash));
window.addEventListener('scroll', requestRender, { passive: true });
window.addEventListener('resize', resize);
reducedMotion.addEventListener('change', resize);
followHash(location.hash);
resize();
