// Sidebar navigation for the desktop shell. Every page owns its own scroll and keeps its position.
const PAGES = ['overview', 'accounts', 'browsers', 'memory', 'gateway', 'extensions', 'settings', 'whats-new'];
const LEGACY_ALERT_IDS = ['error', 'accounts-error', 'browsers-error', 'memory-error', 'manager-pair-error'];

export function createAlertBanner(doc = document) {
  const box = doc.getElementById('app-alert');
  const text = doc.getElementById('app-error');
  const dismiss = doc.getElementById('app-error-dismiss');
  const clearLegacy = () => {
    for (const id of LEGACY_ALERT_IDS) {
      const el = doc.getElementById(id);
      if (el) { el.textContent = ''; el.hidden = true; }
    }
  };
  const clear = () => {
    if (text) text.textContent = '';
    if (box) { box.hidden = true; box.className = 'app-error'; }
    clearLegacy();
  };
  const show = (message, { tone = 'bad' } = {}) => {
    const body = message === null || message === undefined ? '' : String(message).trim();
    if (!body) { clear(); return; }
    clearLegacy();
    if (text) text.textContent = body;
    if (box) {
      box.className = tone === 'ok' ? 'app-error ok' : 'app-error';
      box.hidden = false;
    }
  };
  if (dismiss) dismiss.addEventListener('click', clear);
  return { show, clear };
}

export function mountShell({ onShow = () => {} } = {}) {
  const buttons = [...document.querySelectorAll('.nav-row[data-page]')];
  const pages = new Map(PAGES.map((page) => [page, document.getElementById(`page-${page}`)]));
  const notes = document.getElementById('whats-new-link');
  let current = 'overview';

  function show(page) {
    if (!pages.has(page) || page === current) return;
    current = page;
    for (const [name, node] of pages) if (node) node.hidden = name !== page;
    for (const button of buttons) {
      if (button.dataset.page === page) button.setAttribute('aria-current', 'page');
      else button.removeAttribute('aria-current');
    }
    if (page === 'whats-new') notes.setAttribute('aria-current', 'page');
    else notes.removeAttribute('aria-current');
    const heading = pages.get(page)?.querySelector('h2');
    if (heading) {
      // Move keyboard focus to the page title so the pane change is announced once.
      heading.tabIndex = -1;
      heading.focus({ preventScroll: true });
    }
    onShow(page);
  }

  for (const button of buttons) button.addEventListener('click', () => show(button.dataset.page));
  for (const [name, node] of pages) if (node) node.hidden = name !== 'overview';
  return { show, current: () => current };
}
