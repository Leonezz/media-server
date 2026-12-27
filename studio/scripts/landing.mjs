import { parse, parseFragment, serialize } from 'parse5';
import { repository } from './packages.mjs';

export const origin = 'https://yams.zhuwenq.cc/';
export const locales = [
  { lang: 'zh-CN', hreflang: 'zh-Hans', path: '', og: 'zh_CN' },
  { lang: 'en', hreflang: 'en', path: 'en/', og: 'en_US' },
];

// Only leaf text is translated. Navigation, commands and metadata work without
// client-side translation or location-based redirects.
export function landingPage(template, locale, catalog) {
  const doc = parse(template, { scriptingEnabled: false });
  const root = doc.childNodes.find(node => node.tagName === 'html');
  const head = root.childNodes.find(node => node.tagName === 'head');
  const url = origin + locale.path;
  const prefix = locale.path ? '../' : './';
  const mediaDir = 'media/analyzer/' + (locale.lang === 'en' ? 'en/' : 'zh/');
  const image = origin + 'studio.webp';
  let title, description, filmTitle, filmDescription, testTitle, testDescription, consoleAlt, embedded;

  function render(node) {
    if (!node.tagName) return;
    const attrs = Object.fromEntries(node.attrs.map(({ name, value }) => [name, value]));
    if (node === root) attrs.lang = locale.lang;
    if ('data-en' in attrs) {
      if (node.tagName === 'meta') {
        if (locale.lang === 'en') attrs.content = attrs['data-en'];
      } else {
        if (node.childNodes.length !== 1 || node.childNodes[0].nodeName !== '#text') {
          throw new Error('Translations must be on text-only elements');
        }
        if (locale.lang === 'en') node.childNodes[0].value = attrs['data-en'];
      }
      delete attrs['data-en'];
    }
    if (node.tagName === 'title') title = node.childNodes[0].value;
    if (attrs.id === 'analyzer-heading') filmTitle = node.childNodes[0].value;
    if (attrs.id === 'analyzer-description') filmDescription = node.childNodes[0].value;
    if (attrs.id === 'three-platforms-name') testTitle = node.childNodes[0].value;
    if (attrs.id === 'three-platforms-description') testDescription = node.childNodes[0].value;
    if (attrs.name === 'description') description = attrs.content;
    if (attrs.id === 'packages') {
      node.childNodes[0].value = JSON.stringify(catalog).replaceAll('<', '\\u003c');
      embedded = true;
    }
    if (node.tagName === 'a' && attrs.hreflang) {
      if (attrs.lang === locale.lang) attrs['aria-current'] = 'page';
      else delete attrs['aria-current'];
    }
    if ('data-en-alt' in attrs) {
      if (locale.lang === 'en') attrs.alt = attrs['data-en-alt'];
      delete attrs['data-en-alt'];
    }
    if (attrs.src === './studio.webp') consoleAlt = attrs.alt;
    if (node.tagName === 'track' && attrs.kind === 'captions') {
      attrs.srclang = locale.lang;
      attrs.label = locale.lang === 'en' ? 'English' : '简体中文';
    }
    // The shared recording already includes Chinese text.
    if (node.tagName === 'track' && attrs.kind === 'subtitles' && attrs.srclang === locale.lang) {
      attrs.default = '';
    }
    // Bare relative links stay in the current language. Paths starting with
    // ./ are shared assets or explicit language switches from the site root.
    for (const key of ['href', 'src', 'poster']) {
      if (attrs[key]?.startsWith('./')) {
        attrs[key] = prefix + attrs[key].slice(2).replace(/^media\/analyzer\/zh\//, mediaDir);
      }
    }
    // Keep SVG namespaced attributes intact.
    if (node.namespaceURI === 'http://www.w3.org/1999/xhtml') {
      node.attrs = Object.entries(attrs).map(([name, value]) => ({ name, value }));
    }
    node.childNodes.forEach(render);
  }
  render(root);
  if (!title || !description || !filmTitle || !filmDescription || !testTitle || !testDescription || !consoleAlt || !embedded) {
    throw new Error('Incomplete landing page template');
  }

  const schema = {
    '@context': 'https://schema.org',
    '@graph': [
      { '@type': 'WebSite', '@id': origin + '#site', name: 'YAMS', url: origin, inLanguage: locales.map(l => l.lang) },
      { '@type': 'WebPage', '@id': url + '#page', url, name: title, description, inLanguage: locale.lang,
        isPartOf: { '@id': origin + '#site' }, mainEntity: { '@id': origin + '#project' } },
      { '@type': 'SoftwareSourceCode', '@id': origin + '#project', name: 'YAMS', alternateName: 'Yet Another Media Server',
        codeRepository: repository, url: origin, programmingLanguage: ['Rust', 'TypeScript'],
        license: 'https://spdx.org/licenses/MIT.html', isAccessibleForFree: true,
        targetProduct: [
          { '@type': 'SoftwareApplication', name: 'YAMS Client', url: url + '#client', operatingSystem: 'macOS, Linux' },
          { '@type': 'SoftwareApplication', name: 'yams-probe', url: url + '#probe', operatingSystem: 'macOS, Linux',
            screenshot: origin + 'media/analyzer/tui-bitstream.webp', downloadUrl: url + '#download-probe' },
          { '@type': 'SoftwareApplication', name: 'YAMS Analyzer', url: url + '#analyzer',
            description: filmDescription, operatingSystem: 'macOS, Linux', applicationCategory: 'DeveloperApplication',
            isAccessibleForFree: true, screenshot: origin + mediaDir + 'reference.webp', downloadUrl: url + '#download-analyzer',
            video: [
              { '@type': 'VideoObject', name: 'YAMS Analyzer — ' + filmTitle, description: filmDescription,
                uploadDate: '2026-12-21T19:18:24Z', inLanguage: locale.lang, duration: 'PT36S',
                thumbnailUrl: origin + mediaDir + 'share.jpg', contentUrl: origin + mediaDir + 'promo.mp4' },
              { '@type': 'VideoObject', name: 'YAMS Analyzer — ' + testTitle, description: testDescription,
                uploadDate: '2026-12-26T09:18:04Z', inLanguage: 'zh-Hans', duration: 'PT48S',
                thumbnailUrl: origin + 'media/analyzer/three-platforms.jpg',
                contentUrl: origin + 'media/analyzer/three-platforms.mp4',
                caption: { '@type': 'MediaObject', inLanguage: 'en', encodingFormat: 'text/vtt',
                  contentUrl: origin + 'media/analyzer/en/three-platforms.vtt' } },
            ] },
          { '@type': 'SoftwareApplication', name: 'YAMS Server', url: url + '#server', operatingSystem: 'macOS, Linux',
            screenshot: image, featureList: url + '#studio' },
        ] },
    ],
  };
  const metadata = [
    ['og:type', 'website'], ['og:site_name', 'YAMS'], ['og:url', url],
    ['og:title', title], ['og:description', description], ['og:locale', locale.og],
    ['og:locale:alternate', locales.find(item => item.lang !== locale.lang).og],
    ['og:image', image], ['og:image:alt', consoleAlt],
    ['twitter:card', 'summary_large_image'], ['twitter:title', title], ['twitter:description', description],
    ['twitter:image', image],
  ];
  const links = [...locales, { path: '', hreflang: 'x-default' }];
  const escape = text => text.replaceAll('&', '&amp;').replaceAll('"', '&quot;').replaceAll('<', '&lt;');
  const tags = [
    `<link rel="canonical" href="${url}">`,
    ...links.map(l => `<link rel="alternate" hreflang="${l.hreflang}" href="${origin}${l.path}">`),
    ...metadata.map(([key, value]) => `<meta ${key.startsWith('og:') ? 'property' : 'name'}="${key}" content="${escape(value)}">`),
    `<script type="application/ld+json">${JSON.stringify(schema).replaceAll('<', '\\u003c')}</script>`,
  ];
  head.childNodes.push(...parseFragment(tags.join('\n  ') + '\n').childNodes);
  return serialize(doc);
}

// Published gallery links and release notes use the former product URLs.
// Retain the language, fragment and hosting subpath without indexing a second site.
export function analyzerRedirect(locale) {
  const label = locale.lang === 'en' ? 'View YAMS Analyzer' : '查看 YAMS Analyzer';
  return `<!doctype html>
<html lang="${locale.lang}">
<head>
  <meta charset="utf-8">
  <title>YAMS Analyzer</title>
  <link rel="canonical" href="${origin}${locale.path}">
  <meta name="robots" content="noindex">
  <noscript><meta http-equiv="refresh" content="0; url=../#analyzer"></noscript>
  <script>
    const view = location.hash.slice(1);
    const target = view === 'explore' ? 'reference' : view;
    const fragment = ['film', 'three-platforms', 'reference', 'timing', 'bitstream', 'audio', 'export', 'try', 'press'].includes(target)
      ? '#analyzer-' + target : '#analyzer';
    location.replace('../' + location.search + fragment);
  </script>
</head>
<body><a href="../#analyzer">${label}</a></body>
</html>
`;
}
