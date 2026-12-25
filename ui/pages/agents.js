'use strict';

function renderAgentsDashboard(view, signal) {
  const allScopes = [
    ['tabs:read', 'Read open tabs and URLs'],
    ['tabs:write', 'Open, close, switch, and navigate tabs'],
    ['page:read', 'Read page text and links (http/https only)'],
    ['page:interact', 'Click elements, type into inputs, and scroll'],
    ['page:eval', 'Run arbitrary JavaScript in http/https pages']
  ];

  view.innerHTML = `<header class="page-header">
      <div><h1>Local Agent Access</h1>
      <p>Allow local AI agents or tools on this machine to inspect or control Harbor only after you explicitly approve them.</p></div>
      <button class="btn danger" type="button" id="agent-revoke-all">Revoke all access</button>
    </header>
    <section class="panel">
      <form class="settings-form" id="agent-config-form">
        <div class="listitem">
          <div><strong>Enable local agent server</strong><small id="agent-server-state">Loading…</small></div>
          ${iconToggle('agent-enable', 'Enable local agent server', false)}
        </div>
        <div class="field-grid">
          <label class="field-stack">Localhost port (127.0.0.1)
            <input class="input" type="number" name="port" min="1024" max="65535" value="47832" required>
          </label>
          <div class="field-stack">
            <label>Endpoints</label>
            <small class="subtle" id="agent-endpoints">http://127.0.0.1:47832/mcp · /api/v1/pair</small>
          </div>
        </div>
        <div class="row wrap compact">
          <button class="btn primary" type="submit">Save configuration</button>
          <button class="btn" type="button" id="agent-refresh">Refresh</button>
        </div>
        <p class="status" id="agent-config-status" role="status"></p>
      </form>
    </section>
    <section class="settings-section" aria-labelledby="agent-pending-heading">
      <h2 id="agent-pending-heading">Pending access requests</h2>
      <p class="status" id="agent-pending-status" role="status"></p>
      <div class="ext-grid" id="agent-pending-list"></div>
    </section>
    <section class="settings-section" aria-labelledby="agent-sessions-heading">
      <h2 id="agent-sessions-heading">Approved agents</h2>
      <p class="status" id="agent-sessions-status" role="status"></p>
      <div class="ext-grid" id="agent-sessions-list"></div>
    </section>`;

  const form = view.querySelector('#agent-config-form');
  const toggle = form.querySelector('[data-action="agent-enable"]');
  const stateHint = form.querySelector('#agent-server-state');
  const endpointsEl = form.querySelector('#agent-endpoints');
  const configStatus = form.querySelector('#agent-config-status');
  const pendingStatus = view.querySelector('#agent-pending-status');
  const sessionsStatus = view.querySelector('#agent-sessions-status');
  const pendingList = view.querySelector('#agent-pending-list');
  const sessionsList = view.querySelector('#agent-sessions-list');
  const revokeAllBtn = view.querySelector('#agent-revoke-all');
  const refreshBtn = view.querySelector('#agent-refresh');

  const setToggle = enabled => {
    toggle.setAttribute('aria-pressed', String(enabled));
    const port = Number(form.elements.port.value) || 47832;
    stateHint.textContent = enabled
      ? `Listening on 127.0.0.1:${port} (pairing approval required)`
      : 'Off · Local agent server is stopped';
    endpointsEl.textContent = `MCP: http://127.0.0.1:${port}/mcp · Pair: POST http://127.0.0.1:${port}/api/v1/pair`;
  };
  toggle.onclick = () => setToggle(toggle.getAttribute('aria-pressed') !== 'true');

  function draw(data) {
    form.elements.port.value = String(data.port || 47832);
    setToggle(Boolean(data.enabled));

    const pending = data.pending || [];
    pendingList.innerHTML = pending.map(req => `<article class="ext-card ext-review-card" data-req="${escapeText(req.id)}">
      <div class="ext-card-head">
        <div class="ext-avatar" aria-hidden="true">${escapeText((req.name || '?').trim().charAt(0).toUpperCase())}</div>
        <div class="ext-meta">
          <h3>${escapeText(req.name)}</h3>
          <div class="ext-sub"><span class="ext-pill on">Pending approval</span></div>
        </div>
      </div>
      <label class="field-stack">Workspace<span class="select-wrap"><select class="input" name="workspace">
        <option value="Personal" ${req.workspace === 'Personal' ? 'selected' : ''}>Personal</option>
        <option value="Work" ${req.workspace === 'Work' ? 'selected' : ''}>Work</option>
      </select></span></label>
      <div class="ext-perm-list">
        ${allScopes.map(([scope, desc]) => {
          const checked = (req.requested_scopes || []).includes(scope) && scope !== 'page:eval';
          return `<label class="ext-perm-item" style="cursor:pointer">
            <div><strong>${escapeText(scope)}</strong><small>${escapeText(desc)}</small></div>
            <input type="checkbox" name="scope" value="${escapeText(scope)}" ${checked ? 'checked' : ''}>
          </label>`;
        }).join('')}
      </div>
      <div class="ext-card-foot">
        <button class="btn primary" type="button" data-action="approve">Approve</button>
        <button class="btn danger" type="button" data-action="deny">Deny</button>
      </div>
    </article>`).join('') || '<p class="empty-state">No pending agent requests.</p>';

    pendingList.querySelectorAll('[data-req]').forEach(card => {
      const id = card.dataset.req;
      const approveBtn = card.querySelector('[data-action=approve]');
      const denyBtn = card.querySelector('[data-action=deny]');
      approveBtn.onclick = runAction(approveBtn, pendingStatus, async () => {
        const scopes = [...card.querySelectorAll('input[name=scope]:checked')].map(el => el.value);
        const workspace = card.querySelector('select[name=workspace]').value;
        const next = await callWorkspace('approve_agent', { id, scopes, workspace });
        draw(next);
        setStatus(pendingStatus, 'Agent approved.');
      });
      denyBtn.onclick = runAction(denyBtn, pendingStatus, async () => {
        const next = await callWorkspace('deny_agent', { id });
        draw(next);
        setStatus(pendingStatus, 'Request denied.');
      });
    });

    const sessions = data.sessions || [];
    sessionsList.innerHTML = sessions.map(sess => `<article class="ext-card" data-sess="${escapeText(sess.id)}">
      <div class="ext-card-head">
        <div class="ext-avatar" aria-hidden="true">${escapeText((sess.name || '?').trim().charAt(0).toUpperCase())}</div>
        <div class="ext-meta">
          <h3>${escapeText(sess.name)}</h3>
          <div class="ext-sub">
            <span class="ext-pill on">${escapeText(sess.workspace)}</span>
            <span class="ext-pill">${sess.last_used_at ? 'Used ' + new Date(sess.last_used_at * 1000).toLocaleTimeString() : 'Never used'}</span>
          </div>
        </div>
      </div>
      <div class="ext-perms">
        ${(sess.scopes || []).map(s => `<span class="ext-pill">${escapeText(s)}</span>`).join('')}
      </div>
      <div class="ext-card-foot">
        <span></span>
        <button class="btn danger" type="button" data-action="revoke">${icon('delete')}<span>Revoke</span></button>
      </div>
    </article>`).join('') || '<p class="empty-state">No approved agents.</p>';

    sessionsList.querySelectorAll('[data-sess]').forEach(card => {
      const id = card.dataset.sess;
      const revokeBtn = card.querySelector('[data-action=revoke]');
      revokeBtn.onclick = runAction(revokeBtn, sessionsStatus, async () => {
        const next = await callWorkspace('revoke_agent', { id });
        draw(next);
        setStatus(sessionsStatus, 'Agent access revoked.');
      });
    });
  }

  async function load() {
    const data = await callWorkspace('state');
    if (!signal.aborted) draw(data);
  }

  form.onsubmit = runAction(form.querySelector('[type=submit]'), configStatus, async () => {
    const next = await callWorkspace('configure_agents', {
      enabled: toggle.getAttribute('aria-pressed') === 'true',
      port: Number(form.elements.port.value)
    });
    draw(next);
    setStatus(configStatus, 'Agent configuration saved.');
  });
  refreshBtn.onclick = runAction(refreshBtn, configStatus, async () => {
    await load();
    setStatus(configStatus, 'Refreshed.');
  });
  revokeAllBtn.onclick = runAction(revokeAllBtn, sessionsStatus, async () => {
    if (await confirmDashboard('Revoke all agents?', 'All approved local agent tokens will stop working immediately.', 'Revoke all')) {
      const next = await callWorkspace('revoke_all_agents');
      draw(next);
      setStatus(sessionsStatus, 'All agent sessions revoked.');
    } else {
      setStatus(sessionsStatus, '');
    }
  });

  const timer = setInterval(() => {
    if (!signal.aborted) load().catch(() => {});
  }, 3000);
  signal.addEventListener('abort', () => clearInterval(timer), { once: true });
  load().catch(error => setStatus(configStatus, error.message, true));
}
