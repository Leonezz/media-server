import { parse, parseFragment, serialize } from 'parse5';
import { repository } from './packages.mjs';

export const origin = 'https://yams.zhuwenq.cc/';
export const locales = [
  { lang: 'zh-CN', hreflang: 'zh-Hans', path: '', og: 'zh_CN' },
  { lang: 'en', hreflang: 'en', path: 'en/', og: 'en_US' },
];

// Only leaf text is translated. Navigation, commands and metadata work without
// client-side translation or location-based redirects.
export function landingPage(template, locale, catalog, section = '') {
  const doc = parse(template, { scriptingEnabled: false });
  const root = doc.childNodes.find(node => node.tagName === 'html');
  const head = root.childNodes.find(node => node.tagName === 'head');
  const analyzer = section === 'analyzer/';
  const path = locale.path + section;
  const url = origin + path;
  const prefix = '../'.repeat(path.split('/').length - 1) || './';
  const mediaDir = 'media/analyzer/' + (locale.lang === 'en' ? 'en/' : 'zh/');
  const image = origin + (analyzer ? mediaDir + 'share.jpg' : 'studio.webp');
  let title, description, embedded;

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
    if (node.tagName === 'track') {
      attrs.srclang = locale.lang;
      attrs.label = locale.lang === 'en' ? 'English' : '简体中文';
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
  if (!title || !description || (!analyzer && !embedded)) throw new Error('Incomplete landing page template');

  const schema = {
    '@context': 'https://schema.org',
    '@graph': [
      { '@type': 'WebSite', '@id': origin + '#site', name: 'YAMS', url: origin, inLanguage: locales.map(l => l.lang) },
      { '@type': 'WebPage', '@id': url + '#page', url, name: title, description, inLanguage: locale.lang,
        isPartOf: { '@id': origin + '#site' }, mainEntity: { '@id': analyzer ? url + '#app' : origin + '#project' } },
      analyzer ? {
        '@type': 'SoftwareApplication', '@id': url + '#app', name: 'YAMS Analyzer', url, description,
        operatingSystem: 'macOS, Linux', applicationCategory: 'DeveloperApplication', isAccessibleForFree: true,
        screenshot: origin + mediaDir + 'reference.webp', downloadUrl: origin + locale.path + '#download-analyzer',
        video: { '@type': 'VideoObject', name: title, description, inLanguage: locale.lang, duration: 'PT36S',
          thumbnailUrl: image, contentUrl: origin + mediaDir + 'promo.mp4' },
      } : { '@type': 'SoftwareSourceCode', '@id': origin + '#project', name: 'YAMS', alternateName: 'Yet Another Media Server',
        codeRepository: repository, url: origin, programmingLanguage: ['Rust', 'TypeScript'],
        license: 'https://spdx.org/licenses/MIT.html', isAccessibleForFree: true,
        targetProduct: [
          { '@type': 'SoftwareApplication', name: 'YAMS Client', url: url + '#client', operatingSystem: 'macOS, Linux' },
          { '@type': 'SoftwareApplication', name: 'YAMS Analyzer', url: url + 'analyzer/', operatingSystem: 'macOS, Linux' },
          { '@type': 'SoftwareApplication', name: 'YAMS Server', url: url + '#server', operatingSystem: 'macOS, Linux' },
          { '@type': 'WebApplication', name: 'YAMS Studio', url: origin + 'studio/' },
        ] },
    ],
  };
  const metadata = [
    ['og:type', 'website'], ['og:site_name', 'YAMS'], ['og:url', url],
    ['og:title', title], ['og:description', description], ['og:locale', locale.og],
    ['og:locale:alternate', locales.find(item => item.lang !== locale.lang).og],
    ['og:image', image], ['og:image:alt', analyzer ? title : 'YAMS Studio · RTMP → StreamCenter → RTSP + HTTP-FLV'],
    ['twitter:card', 'summary_large_image'], ['twitter:title', title], ['twitter:description', description],
    ['twitter:image', image],
  ];
  const links = [...locales, { path: '', hreflang: 'x-default' }];
  const escape = text => text.replaceAll('&', '&amp;').replaceAll('"', '&quot;').replaceAll('<', '&lt;');
  const tags = [
    `<link rel="canonical" href="${url}">`,
    ...links.map(l => `<link rel="alternate" hreflang="${l.hreflang}" href="${origin}${l.path}${section}">`),
    ...metadata.map(([key, value]) => `<meta ${key.startsWith('og:') ? 'property' : 'name'}="${key}" content="${escape(value)}">`),
    `<script type="application/ld+json">${JSON.stringify(schema).replaceAll('<', '\\u003c')}</script>`,
  ];
  head.childNodes.push(...parseFragment(tags.join('\n  ') + '\n').childNodes);
  return serialize(doc);
}
