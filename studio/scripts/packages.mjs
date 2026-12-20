// The release workflow and Pages agree on this exact set of native packages.
// Published sites link directly to the immutable, versioned GitHub asset names.
// Before the first release we serve checked preview packages alongside the site.
import { createHash } from 'node:crypto';
import { mkdir, readFile, readdir, writeFile } from 'node:fs/promises';
import { join } from 'node:path';

export const repository = 'https://github.com/Leonezz/media-server';
const platforms = ['macos-aarch64', 'macos-x86_64', 'linux-x86_64', 'linux-aarch64'];
const products = ['yam_client', 'yams-probe', 'yams-analyzer', 'yam_server'];

function parseChecksums(text) {
  const sums = new Map();
  for (const line of text.trimEnd().split('\n')) {
    const match = /^([0-9a-f]{64})  ([\w.-]+)$/.exec(line);
    if (!match || sums.has(match[2])) throw new Error('Malformed or duplicate package checksum');
    sums.set(match[2], match[1]);
  }
  return sums;
}

export async function packageCatalog(out, env) {
  const { YAMS_PACKAGES: dir, YAMS_VERSION: version, YAMS_CHANNEL: channel } = env;
  if (!dir && !version && !channel) return null;
  const match = /^(?:0|[1-9]\d*)(?:\.(?:0|[1-9]\d*)){2}(?:-alpha\.([1-9]\d{0,2}))?$/.exec(version);
  const alpha = match?.[1];
  if (!dir || !match || (alpha && (Number(alpha) > 255 || channel === 'published')) ||
      !['preview', 'release', 'published'].includes(channel)) {
    throw new Error('Expected YAMS_PACKAGES, YAMS_VERSION and YAMS_CHANNEL');
  }
  const preview = channel === 'preview';
  const published = channel === 'published';
  const files = published ? ['SHA256SUMS'] : (await readdir(dir)).filter(name => name.startsWith('SHA256SUMS-'));
  const manifests = await Promise.all(files.map(name => readFile(join(dir, name), 'utf8')));
  const hashes = parseChecksums(manifests.map(text => text.trimEnd()).join('\n'));
  const entries = {};
  const downloads = join(out, 'downloads');
  const previewHashes = [];
  if (preview) await mkdir(downloads);
  async function verified(archive) {
    const sha256 = hashes.get(archive);
    if (!sha256) throw new Error(`Missing checksum for ${archive}`);
    hashes.delete(archive);
    // Static hosts may decode .gz and invalidate the checksum.
    const file = preview ? archive.replace(/\.tar\.gz$/, '.tgz') : archive;
    if (!published) {
      const bytes = await readFile(join(dir, archive));
      if (!bytes.length || createHash('sha256').update(bytes).digest('hex') !== sha256) {
        throw new Error(`Unverified package ${archive}`);
      }
      if (preview) {
        await writeFile(join(downloads, file), bytes);
        previewHashes.push(`${sha256}  ${file}`);
      }
    }
    return { file, sha256 };
  }
  for (const product of products) {
    const desktop = product === 'yams-analyzer';
    entries[product] = {};
    for (const platform of platforms) {
      if (desktop && platform === 'linux-aarch64') continue;
      const name = `${product}-v${version}-${platform}`;
      const ext = desktop ? (platform.startsWith('macos-') ? '.dmg' : '.deb') : '.tar.gz';
      const pkg = await verified(name + ext);
      // An agent can run the same build in a temporary directory without
      // mounting a disk image or asking for system package privileges.
      if (desktop) pkg.portable = await verified(name + '.zip');
      entries[product][platform] = pkg;
    }
  }
  if (published && !hashes.delete(`yams-pages-v${version}.tar.gz`)) throw new Error('Missing Pages archive');
  if (hashes.size) throw new Error('Unexpected package in manifest');
  if (preview) await writeFile(join(downloads, 'SHA256SUMS'), previewHashes.join('\n') + '\n');
  const base = preview ? './downloads/' : `${repository}/releases/download/v${version}/`;
  return { version, preview, base, entries };
}
