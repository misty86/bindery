// In-app updates: a quiet check a few seconds after launch (and every 6 hours),
// a bar offering the new version, and an "Обновления" row in the settings.
(() => {
  const { invoke } = window.__TAURI__.core;
  const { listen } = window.__TAURI__.event;

  const bar = document.createElement('div');
  bar.className = 'update-bar hidden';
  bar.innerHTML =
    '<span class="ub-text"></span>' +
    '<button class="ub-go">Обновить</button>' +
    '<button class="ub-close" title="Позже">✕</button>';
  document.querySelector('.top-actions').prepend(bar);
  const barText = bar.querySelector('.ub-text');
  const barGo = bar.querySelector('.ub-go');
  const barClose = bar.querySelector('.ub-close');

  const row = document.createElement('div');
  row.className = 'update-row';
  row.innerHTML =
    '<div><b>Обновления</b><br /><small class="ur-text"></small></div>' +
    '<button class="ur-btn">Проверить</button>';
  document.querySelector('#settings .modal-actions').before(row);
  const rowText = row.querySelector('.ur-text');
  const rowBtn = row.querySelector('.ur-btn');

  let current = '';
  let found = null;
  let installing = false;

  window.__TAURI__.app.getVersion().then((v) => {
    current = v;
    if (!found) rowText.textContent = `Версия ${v}`;
  });

  function offer(u) {
    found = u;
    barText.textContent = `Доступна версия ${u.version}`;
    bar.title = `Доступна версия ${u.version}`;
    barGo.textContent = 'Обновить';
    barGo.hidden = false;
    barClose.hidden = false;
    bar.classList.remove('hidden');
    rowText.textContent = `Версия ${current} · доступна ${u.version}`;
    rowBtn.textContent = 'Обновить';
  }

  async function check() {
    const u = await invoke('check_update');
    if (u) offer(u);
    return u;
  }

  function status(text) {
    barText.textContent = text;
    rowText.textContent = text;
  }

  async function install() {
    if (installing) return;
    installing = true;
    barGo.hidden = true;
    barClose.hidden = true;
    rowBtn.disabled = true;
    bar.classList.remove('hidden');
    status('Загрузка обновления…');
    try {
      await invoke('install_update');
      status('Перезапуск…');
    } catch (e) {
      installing = false;
      status(`Не удалось обновить: ${e}`);
      barGo.textContent = 'Повторить';
      barGo.hidden = false;
      barClose.hidden = false;
      rowBtn.disabled = false;
    }
  }

  listen('update-progress', ({ payload }) => {
    if (installing) status(payload == null ? 'Загрузка обновления…' : `Загрузка обновления… ${payload}%`);
  });

  barGo.addEventListener('click', () => { barGo.blur(); install(); });
  barClose.addEventListener('click', () => bar.classList.add('hidden'));
  rowBtn.addEventListener('click', async () => {
    rowBtn.blur();
    if (found) return install();
    rowBtn.disabled = true;
    rowText.textContent = 'Проверяю…';
    try {
      if (!(await check())) rowText.textContent = `Версия ${current} · последняя`;
    } catch (e) {
      rowText.textContent = `Не удалось проверить: ${e}`;
    }
    rowBtn.disabled = false;
  });

  const quiet = () => { if (!found && !installing) check().catch(() => {}); };
  setTimeout(quiet, 4000);
  setInterval(quiet, 6 * 3600 * 1000);
})();
