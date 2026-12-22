// Only reuse a complete, successful Pages build from this repository's master.
// In particular, a PR or a tag with an identically named artifact is not a source.
const platforms = ['linux-x86_64', 'linux-aarch64', 'macos-aarch64', 'macos-x86_64'];
const expected = platforms.flatMap(p => p === 'linux-aarch64' ? [p] : [p, 'desktop-' + p]);

function siteOnly(path) {
  return /^(?:landing\/|studio\/|docs\/|README(?:\.en|\.zh-CN)?\.md$|analyzer\/ARCHITECTURE\.md$|\.github\/workflows\/(?:pages|yams-release)\.yml$)/.test(path);
}

export function previewRun(api, repository, head) {
  // Look up the most recent native build, even after several site-only deploys.
  const { artifacts } = api('actions/artifacts?name=yams-packages-linux-x86_64&per_page=100');
  const candidate = artifacts.find(a => !a.expired && a.workflow_run?.head_branch === 'master');
  if (!candidate) return null;
  const id = candidate.workflow_run.id;
  const run = api('actions/runs/' + id);
  if (run.head_repository?.full_name !== repository || run.head_branch !== 'master' ||
      run.path !== '.github/workflows/pages.yml' || run.conclusion !== 'success' ||
      !['push', 'workflow_dispatch'].includes(run.event)) return null;

  if (head !== run.head_sha) {
    const diff = api('compare/' + run.head_sha + '...' + head);
    // The compare API caps the file list at 300. Never infer a match on truncation
    // or on a rename that moved a build input out of the native source tree.
    if (diff.status !== 'ahead' || !diff.files || diff.files.length >= 300 ||
        !diff.files.every(f => siteOnly(f.filename) && (!f.previous_filename || siteOnly(f.previous_filename)))) return null;
  }

  const packages = api('actions/runs/' + id + '/artifacts?per_page=100').artifacts
    .filter(a => !a.expired && a.name.startsWith('yams-packages-'));
  return packages.length === expected.length &&
    expected.every(p => packages.some(a => a.name === 'yams-packages-' + p)) ? id : null;
}
