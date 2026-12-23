{
  // Without JavaScript, the film has native controls and both sets of
  // screenshots and captions remain available as ordinary figures.
  const section = document.querySelector('#analyzer');
  const video = section.querySelector('video');
  const play = section.querySelector('.play');
  video.controls = false;
  play.hidden = false;
  play.addEventListener('click', () => {
    play.hidden = true;
    video.controls = true;
    video.focus({ preventScroll: true });
    video.play().catch(() => {
      // Native controls keep the browser's error and retry UI available.
      video.focus();
    });
  });

  document.querySelector('#online-studio').addEventListener('toggle', event => {
    if (event.newState === 'open') video.pause();
  });
}

for (const list of document.querySelectorAll('.analyzer-tabs')) {
  const section = list.closest('section');
  const video = section.querySelector('video');
  const tabs = [...list.querySelectorAll('button')];
  const panels = tabs.map(tab => document.getElementById(tab.getAttribute('aria-controls')));

  function selectTab(index) {
    if (index !== 0) video?.pause();
    tabs.forEach((tab, i) => {
      tab.setAttribute('aria-selected', String(i === index));
      tab.tabIndex = i === index ? 0 : -1;
      panels[i].hidden = i !== index;
    });
  }

  function activateTab(index) {
    selectTab(index);
    // Keep the selected view shareable without scrolling or adding one history entry per arrow key.
    history.replaceState(history.state, '', '#' + panels[index].id);
    syncLanguageLinks();
    tabs[index].focus();
  }

  function followLink() {
    const target = document.getElementById(location.hash.slice(1));
    const index = panels.indexOf(target);
    if (index >= 0) {
      // The browser cannot scroll to a panel while it is hidden.
      const wasHidden = target.hidden;
      selectTab(index);
      if (wasHidden) target.scrollIntoView();
    } else if (target === section) {
      selectTab(0);
    } else if (section.contains(target) && target.matches('.analyzer-resources details')) {
      target.open = true;
    } else {
      video?.pause();
    }
  }

  list.setAttribute('role', 'tablist');
  tabs.forEach((tab, index) => {
    tab.setAttribute('role', 'tab');
    panels[index].setAttribute('role', 'tabpanel');
    panels[index].setAttribute('aria-labelledby', tab.id);
    tab.addEventListener('click', () => activateTab(index));
    tab.addEventListener('keydown', event => {
      const next = {
        ArrowLeft: (index + tabs.length - 1) % tabs.length,
        ArrowRight: (index + 1) % tabs.length,
        Home: 0, End: tabs.length - 1,
      }[event.key];
      if (next === undefined) return;
      event.preventDefault();
      activateTab(next);
    });
  });
  list.hidden = false;
  selectTab(0);
  followLink();
  window.addEventListener('hashchange', followLink);
}
