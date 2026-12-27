// The dialog and standalone link load the same static Studio. Opening it is
// separate from confirming the server address inside Studio.
const studioDialog = document.querySelector('#online-studio');
for (const launch of document.querySelectorAll('.launch')) {
  launch.addEventListener('click', event => {
    if (!studioDialog.showModal || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
    event.preventDefault();
    const frame = document.createElement('iframe');
    frame.title = document.querySelector('#studio-title').textContent;
    frame.src = launch.href;
    // Key presses in the iframe do not bubble to the outer dialog. Let Studio
    // dismiss its own dialogs, dropdowns or fullscreen video first.
    frame.addEventListener('load', () => {
      const doc = frame.contentDocument;
      doc?.addEventListener('keydown', key => {
        if (key.key !== 'Escape' || key.repeat || key.isComposing || key.defaultPrevented ||
            doc.fullscreenElement || doc.querySelector('[role=dialog], [role=listbox], [role=alertdialog]')) return;
        studioDialog.close();
      });
    });
    studioDialog.append(frame);
    studioDialog.showModal();
  });
}
document.querySelector('#close-studio').addEventListener('click', () => studioDialog.close());
window.addEventListener('message', event => {
  if (event.origin !== location.origin || event.data !== 'yams:show-setup' ||
      event.source !== studioDialog.querySelector('iframe')?.contentWindow) return;
  studioDialog.close();
  location.hash = 'start';
  document.querySelector('#start').scrollIntoView();
});
studioDialog.addEventListener('close', () => {
  // Unload the browsing context, including playback, publishers and the SSE stream.
  studioDialog.querySelector('iframe')?.remove();
});

const packages = JSON.parse(document.querySelector('#packages').textContent);
const platform = document.querySelector('#platform');
const download = document.querySelector('#download');
const portable = document.querySelector('#portable-download');
const runPackage = document.querySelector('#run-package');
const agentText = document.querySelector('#agent-text');
const agentPreview = document.querySelector('#agent-preview');
const sourceStart = document.querySelector('#source-start');
const productLinks = [...document.querySelectorAll('[data-product]')];
const en = document.documentElement.lang === 'en';
const studioUrl = document.querySelector('#studio-start .launch').href;
const siteRoot = new URL('../', studioUrl);
const products = {
  yam_client: {
    name: 'YAMS Client',
    args: '--format json pipe -i synthetic -o stats --max-frames 60',
    hint: en ? 'Look for frames_forwarded = 60 and the audio and video counts in the JSON output.'
      : '在 JSON 输出中确认 frames_forwarded 为 60，再查看音视频帧数。',
  },
  'yams-probe': {
    name: 'YAMS Analyzer CLI',
    args: 'doctor --demo --format json',
    hint: en ? 'Find DTS_ROLLBACK in the report. The timestamp regression is intentional in this sample.'
      : '在报告里查找 DTS_ROLLBACK。样本中故意加入了一次时间戳回退。',
  },
  'yams-analyzer': {
    name: 'YAMS Analyzer',
    hint: en ? 'In Analyzer, open train-passage.mp4, press G and go to record 453. Press 4 to inspect the video.'
      : '在 Analyzer 打开 train-passage.mp4，按 G 定位到记录 453，再按 4 查看视频。',
  },
  yam_server: {
    name: 'YAMS Server',
    args: '-c config/config.example.ini',
    hint: en ? 'Keep the terminal open. Press Ctrl+C to stop. If port 8000 is busy, append --http-port 18080 and use that port in Studio.'
      : '保持终端运行，按 Ctrl+C 停止。若 8000 已占用，在启动命令后加 --http-port 18080，并在 Studio 填写新端口。',
  },
};

function sourceCommand(id) {
  const pkg = id === 'yams-probe' ? '-p analyzer-cli --features tui,deep-analysis ' : '';
  const run = id === 'yams-analyzer'
    ? 'cargo run --release -p analyzer-gpui --bin yams-analyzer' +
      (platform.value.startsWith('linux-') ? ' --features linux-desktop' : '')
    : `cargo run --release ${pkg}--bin ${id} -- ${products[id].args}`;
  const tag = packages && !packages.preview ? `--branch v${packages.version} ` : '';
  return `git clone ${tag}https://github.com/Leonezz/media-server.git &&\ncd media-server &&\n${run}`;
}

function packageUrl(pkg) {
  const url = new URL(pkg.file, new URL(packages.base, siteRoot));
  if (packages.preview) url.searchParams.set('v', pkg.sha256.slice(0, 12));
  return url.href;
}

function verifyCommand(pkg) {
  const checker = platform.value.startsWith('macos-') ? 'shasum -a 256' : 'sha256sum';
  return [
    `file=${pkg.file}`,
    `hash=${pkg.sha256}`,
    `echo "$hash  $file" | ${checker} -c -`,
  ].join(' &&\n');
}

function archiveCommand(id, pkg) {
  const mac = platform.value.startsWith('macos-');
  const commands = [verifyCommand(pkg), 'work=$(mktemp -d)'];
  if (id === 'yams-analyzer') {
    commands.push('unzip -q "$file" -d "$work"', mac
      ? 'open "$work/YAMS Analyzer.app"' : '"$work/yams-analyzer/yams-analyzer"');
  } else {
    commands.push('tar -xzf "$file" -C "$work"', `cd "$work/${pkg.file.replace(/\.(tar\.gz|tgz)$/, '')}"`,
      `./${id} ${products[id].args}`);
  }
  return commands.join(' &&\n');
}

function updateQuickStart() {
  const link = productLinks.find(item => item.hash === location.hash) ?? productLinks[0];
  productLinks.forEach(item => {
    if (item === link) item.setAttribute('aria-current', 'true');
    else item.removeAttribute('aria-current');
  });
  const id = link.dataset.product;
  const { name, hint } = products[id];
  const pkg = packages?.entries[id][platform.value];
  const desktop = id === 'yams-analyzer';
  const installer = Boolean(pkg?.portable);
  const mac = platform.value.startsWith('macos-');
  const source = sourceCommand(id);
  document.querySelector('#download-name').textContent = name;
  document.querySelector('#desktop-build').hidden = !desktop;
  document.querySelector('#studio-start').hidden = id !== 'yam_server';
  document.querySelector('#binary-start').hidden = !pkg || installer;
  document.querySelector('#installer-start').hidden = !installer;
  document.querySelector('#portable-option').hidden = !installer;
  document.querySelector('#mac-install').hidden = !mac;
  document.querySelector('#deb-install').hidden = mac;
  document.querySelector('#mac-preview').hidden = !mac || !packages?.preview;
  document.querySelector('#installer-check').textContent = installer ? verifyCommand(pkg) : '';
  document.querySelector('#run-step').hidden = false;
  document.querySelector('#run-title').textContent = installer ? (en ? 'Install and open' : '安装并启动')
    : pkg ? (en ? 'Verify and run' : '校验并运行')
    : (en ? 'Build and run' : '构建并运行');
  document.querySelector('#run-hint').textContent = hint;
  document.querySelector('#analyzer-start').hidden = !desktop;
  sourceStart.querySelector('code').textContent = source;
  sourceStart.open = !pkg;
  const missing = Boolean(packages && !pkg);
  document.querySelector('#no-desktop').hidden = !missing;
  document.querySelector('.agent-actions').hidden = missing;
  download.hidden = !pkg;
  const format = installer ? (mac ? ' DMG' : ' DEB') : '';
  download.querySelector('span').textContent = (en ? 'Download' : '下载') + format;
  download.removeAttribute('href');
  download.removeAttribute('download');
  portable.removeAttribute('href');
  portable.removeAttribute('download');
  runPackage.textContent = '';
  agentText.textContent = '';
  if (missing) return;

  const instructions = [];
  if (pkg) {
    download.href = packageUrl(pkg);
    download.download = pkg.file;
    const trial = pkg.portable ?? pkg;
    const url = packageUrl(trial);
    if (installer) {
      portable.href = url;
      portable.download = trial.file;
    }
    const command = archiveCommand(id, trial);
    if (!installer) runPackage.textContent = command;
    instructions.push(en
      ? `Help me try ${name}. Check uname -s and uname -m. For ${platform.selectedOptions[0].textContent}, download ${url} into a new temporary directory, then run these commands. Stop on any SHA-256 mismatch.\n${command}`
      : `请帮我试用 ${name}。用 uname -s 和 uname -m 确认系统和处理器。如果是 ${platform.selectedOptions[0].textContent}，请在新的临时目录下载 ${url} ，然后执行以下命令。SHA-256 校验不符就停止。\n${command}`);
    const sums = new URL('SHA256SUMS', new URL(packages.base, siteRoot));
    const type = desktop ? ' ZIP' : '';
    instructions.push(en
      ? `On a different platform, use only a matching ${id}${type} archive listed in ${sums}. Verify that checksum first and adjust the extraction and run commands. Stop if there is no match.`
      : `如果系统或架构不同，只能在 ${sums} 中选择匹配的 ${id}${type} 包，从同目录下载，先校验再按平台调整解压和运行命令。没有匹配包就停止。`);
  } else {
    instructions.push(en
      ? `Help me try ${name}. Verify Git, Rust nightly and platform dependencies first. Run in a new temporary directory:\n${source}`
      : `请帮我试用 ${name}。检查 Git、Rust nightly 和系统依赖，在新的临时目录执行以下命令。\n${source}`);
  }
  instructions.push(en
    ? 'Do not use sudo, open firewall ports, disable security, overwrite existing files or stop other processes.'
    : '不要用 sudo、对外开放端口、关闭安全机制、覆盖已有文件或停止其他进程。');
  if (id === 'yam_server') {
    instructions.push(en
      ? 'Keep local-development and loopback listeners. If port 8000 is busy, use --http-port with a free port. Verify GET /rest/v1/server-info on this process and check the version and HTTP port.'
      : '保留 local-development 和回环监听。若 8000 被占用，请用 --http-port 指定空闲端口。访问新进程的 /rest/v1/server-info 核对版本和 HTTP 端口。');
    instructions.push(en
      ? `Keep it running. Report the actual address (default http://127.0.0.1:8000), PID and how to stop only this process. Offer the optional Studio console at ${studioUrl}. On the same computer, enter that address, select Connect to server and allow local network access if prompted.`
      : `保持服务运行，告诉我实际 HTTP 地址（默认 http://127.0.0.1:8000）、进程号和只停止该进程的方法。告诉我可选的 Studio 控制台地址 ${studioUrl}。在同一台电脑上打开，填写服务地址，点击「连接服务器」，并按浏览器提示允许访问本地网络。`);
  } else {
    if (desktop) {
      const sample = document.querySelector('#analyzer-start a[download]').href;
      instructions.push(en ? `Download ${sample} to the temporary directory.` : `将列车样片 ${sample} 下载到临时目录。`);
    }
    instructions.push(hint, en ? 'Report what you verified. Do not start a server.' : '告诉我验证结果。无需启动服务端。');
  }
  agentText.textContent = instructions.join('\n\n');
}

if (navigator.platform.toLowerCase().includes('linux')) {
  platform.value = /arm|aarch64/i.test(navigator.platform) ? 'linux-aarch64' : 'linux-x86_64';
}
document.querySelector('#source-only').hidden = Boolean(packages);
if (packages) {
  document.querySelector('#package-downloads').hidden = false;
  document.querySelector('#sums').href = new URL('SHA256SUMS', new URL(packages.base, siteRoot));
  const channel = packages.preview ? (en ? 'Preview' : '预览版')
    : packages.version.includes('-alpha.') ? 'Alpha' : (en ? 'Release' : '正式版');
  document.querySelector('#package-version').textContent = `${channel} · v${packages.version}`;
}
platform.addEventListener('change', updateQuickStart);
window.addEventListener('hashchange', () => {
  if (location.hash === '#downloads' || productLinks.some(item => item.hash === location.hash)) updateQuickStart();
});
document.querySelector('#copy-agent').addEventListener('click', () => copyContent(agentText, agentPreview));
updateQuickStart();
