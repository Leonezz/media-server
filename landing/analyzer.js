// With JavaScript off, the browser provides video controls and all five
// screenshots and captions remain available as ordinary figures.
const video = document.querySelector('video');
const play = document.querySelector('.play');
video.controls = false;
play.hidden = false;
play.addEventListener('click', () => {
  play.hidden = true;
  video.controls = true;
  video.focus({ preventScroll: true });
  video.play().catch(() => {
    // Native controls keep the browser's error and retry UI available.
    document.querySelector('.credits a').focus({ preventScroll: true });
  });
});

const list = document.querySelector('.tabs');
const tabs = [...list.querySelectorAll('button')];
const panels = tabs.map(tab => document.getElementById(tab.getAttribute('aria-controls')));

function selectTab(index, focus) {
  tabs.forEach((tab, i) => {
    tab.setAttribute('aria-selected', String(i === index));
    tab.tabIndex = i === index ? 0 : -1;
    panels[i].hidden = i !== index;
  });
  if (focus) tabs[index].focus();
}

function followLink() {
  const index = panels.findIndex(panel => '#' + panel.id === location.hash);
  selectTab(Math.max(0, index), false);
}

list.setAttribute('role', 'tablist');
tabs.forEach((tab, index) => {
  tab.setAttribute('role', 'tab');
  panels[index].setAttribute('role', 'tabpanel');
  panels[index].setAttribute('aria-labelledby', tab.id);
  tab.addEventListener('click', () => selectTab(index, false));
  tab.addEventListener('keydown', event => {
    const next = {
      ArrowLeft: (index + tabs.length - 1) % tabs.length,
      ArrowRight: (index + 1) % tabs.length,
      Home: 0, End: tabs.length - 1,
    }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    selectTab(next, true);
  });
});
followLink();
list.hidden = false;
window.addEventListener('hashchange', followLink);
