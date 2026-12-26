'use strict';

function renderHomeDashboard(view) {
  const cards = [
    ['bookmarks', 'Bookmarks', 'Saved pages', 'bookmarks', 'bookmarks'],
    ['history', 'History', 'Recorded visits', 'history', 'history'],
    ['scripts', 'User scripts', 'Installed scripts', 'scripts', 'scripts'],
    ['logins', 'Logins', 'Saved credentials', 'logins', 'logins'],
    ['lists', 'Filter lists', 'Subscribed sources', 'adblock', 'shield'],
    ['blocked', 'Blocked requests', 'This session', 'adblock', 'shield']
  ];
  view.innerHTML = `<header class="page-header home-hero">
      <div>
        <span class="page-eyebrow">Harbor Workspace</span>
        <h1>Personal dashboard</h1>
        <p>Quick access to your saved data, privacy shield, extensions, and local sync.</p>
      </div>
      <div class="quick-pills">
        <button type="button" class="quick-pill" data-page-link="bookmarks">${icon('bookmarks')}<span>Bookmarks</span></button>
        <button type="button" class="quick-pill" data-page-link="adblock">${icon('shield')}<span>Adblocker</span></button>
        <button type="button" class="quick-pill" data-page-link="settings">${icon('settings')}<span>Settings</span></button>
      </div>
    </header>
    <div class="section-label">Overview</div>
    <div class="grid">${cards.map(([key, title, description, route, glyph]) => `
      <button type="button" class="card" data-page-link="${route}">
        <span class="card-top">
          <span class="card-icon-badge">${icon(glyph)}</span>
          <span class="card-title">${title}</span>
        </span>
        <span class="stat" data-stat="${key}">—</span>
        <span class="subtle">${description}</span>
      </button>`).join('')}</div>
    <section class="panel sync-card">
      <div class="sync-meta">
        <span class="sync-dot" id="home-sync-dot" aria-hidden="true"></span>
        <div>
          <h2>Home Sync Server</h2>
          <p id="home-sync-status" role="status">Checking sync status…</p>
        </div>
      </div>
      <button type="button" class="btn primary" id="home-server-link">Manage sync</button>
    </section>
    <p class="status" id="home-stats-status" role="status"></p>`;
  const syncStatus = view.querySelector('#home-sync-status');
  const syncDot = view.querySelector('#home-sync-dot');
  const syncLink = view.querySelector('#home-server-link');
  const status = view.querySelector('#home-stats-status');
  view.querySelectorAll('[data-page-link]').forEach(button => {
    button.onclick = () => setRoute(button.dataset.pageLink);
  });
  syncLink.onclick = () => setRoute('server');
  callWorkspace('state').then(stats => {
    view.querySelectorAll('[data-stat]').forEach(node => {
      node.textContent = new Intl.NumberFormat().format(stats[node.dataset.stat]);
    });
  }).catch(error => setStatus(status, error.message, true));
  callWorkspace('sync_status').then(sync => {
    if (sync.error) {
      setStatus(syncStatus, sync.error, true);
      syncDot.dataset.state = 'error';
    } else if (sync.last_sync && sync.unlocked) {
      setStatus(syncStatus, 'Last synced ' + new Date(sync.last_sync * 1000).toLocaleString());
      syncDot.dataset.state = 'online';
    } else {
      setStatus(syncStatus, sync.unlocked ? 'Automatic sync is on.' : sync.paired ? 'Unlock your vault to resume sync.' : 'Stored on this device.');
      syncDot.dataset.state = sync.unlocked ? 'online' : 'idle';
    }
    if (!sync.unlocked) syncLink.textContent = sync.paired ? 'Unlock vault' : 'Connect server';
  }).catch(() => {
    setStatus(syncStatus, 'Sync status is unavailable.', true);
    syncDot.dataset.state = 'error';
  });
}
