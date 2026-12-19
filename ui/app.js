'use strict';

const { invoke, convertFileSrc } = window.__TAURI__.core;
const { listen } = window.__TAURI__.event;

// "http://bindery.localhost/" on Windows, "bindery://localhost/" on macOS.
const BASE = convertFileSrc('', 'bindery');
const url = (kind, path) => BASE + kind + '/' + encodeURIComponent(path);
const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? '').replace(/[&<>"]/g, (c) => ({ '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;' })[c]);
const errText = (e) => (typeof e === 'string' ? e : (e && e.message) || String(e));

const META_KEYS = ['title', 'author', 'narrator', 'series', 'number', 'year', 'genre', 'comment'];
const emptyMeta = () => Object.fromEntries(META_KEYS.map((k) => [k, '']));

const S = {
  cfg: null,
  files: [], // probes, in book order
  chapters: [], // {file, offset (s), title}, sorted
  meta: emptyMeta(),
  cover: null,
  quality: { profile: 'lc', vbr: null, bitrate: 64, rate: 0, channels: 0 },
  split: { mode: 'none', hours: 10 },
  outDir: '',
  outDirTouched: false,
  outName: '',
  nameTouched: false,
  queue: [],
  qinfo: null,
};

// ---------- formatting ----------

function fmtDur(sec) {
  sec = Math.max(0, Math.round(sec || 0));
  const h = Math.floor(sec / 3600), m = Math.floor((sec % 3600) / 60), s = sec % 60;
  return h ? `${h}:${String(m).padStart(2, '0')}:${String(s).padStart(2, '0')}` : `${m}:${String(s).padStart(2, '0')}`;
}

function fmtLong(sec) {
  sec = Math.round(sec || 0);
  const mins = Math.round(sec / 60);
  const h = Math.floor(mins / 60), m = mins % 60;
  if (h && m) return `${h} ч ${m} мин`;
  if (h) return `${h} ч`;
  return m ? `${m} мин` : `${sec} с`;
}

function fmtSize(bytes) {
  if (bytes >= 1e9) return (bytes / 1e9).toFixed(2).replace('.', ',') + ' ГБ';
  if (bytes >= 1e6) return Math.round(bytes / 1e6) + ' МБ';
  return Math.max(1, Math.round(bytes / 1e3)) + ' КБ';
}

const plural = (n, one, few, many) => {
  const m10 = n % 10, m100 = n % 100;
  if (m10 === 1 && m100 !== 11) return one;
  if (m10 >= 2 && m10 <= 4 && (m100 < 12 || m100 > 14)) return few;
  return many;
};

const stem = (name) => name.replace(/\.[^.]+$/, '');
const dirname = (p) => p.replace(/[\\/][^\\/]*$/, '');
const basename = (p) => p.replace(/^.*[\\/]/, '');
const isImage = (p) => /\.(jpe?g|png)$/i.test(p);

function fmtFormat(f) {
  const ext = (f.name.match(/\.([^.]+)$/) || [, ''])[1].toUpperCase();
  const parts = [ext];
  if (f.bitrate) parts.push(`${f.bitrate} кбит/с`);
  parts.push(`${(f.rate / 1000).toLocaleString('ru-RU')} кГц`);
  parts.push(f.channels === 1 ? 'моно' : 'стерео');
  return parts.join(' · ');
}

// ---------- toast ----------

let toastTimer = null;
function toast(text, { error = false, ms = 3800 } = {}) {
  $('toast-text').textContent = text;
  $('toast').classList.toggle('error', error);
  $('toast').classList.remove('hidden');
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => $('toast').classList.add('hidden'), ms);
}

// ---------- book model ----------

function fileStarts() {
  const out = [];
  let acc = 0;
  for (const f of S.files) {
    out.push(acc);
    acc += f.duration;
  }
  return out;
}

const totalDur = () => S.files.reduce((a, f) => a + f.duration, 0);

function sortChapters() {
  S.chapters.sort((a, b) => a.file - b.file || a.offset - b.offset);
}

/// Chapters with their extent: start/end (book seconds), first/last file, whole-file or not.
function rows() {
  const starts = fileStarts();
  const total = totalDur();
  return S.chapters.map((c, i) => {
    const n = S.chapters[i + 1];
    const start = starts[c.file] + c.offset;
    const end = n ? starts[n.file] + n.offset : total;
    const lastFile = n ? (n.offset > 0.01 ? n.file : n.file - 1) : S.files.length - 1;
    return { c, i, start, end, first: c.file, last: Math.max(c.file, lastFile), whole: c.offset < 0.01 && (!n || n.offset < 0.01) };
  });
}

/// Tag titles if every file has a distinct one, else file names.
function titleSource(files) {
  const t = files.map((f) => f.title.trim());
  return t.every(Boolean) && new Set(t).size === t.length ? 'tags' : 'files';
}

function autoTitle(f, src) {
  return src === 'tags' && f.title ? f.title : stem(f.name);
}

/// One chapter per file, or the chapters inside it (m4b, cue).
function chaptersFor(from, to) {
  const src = titleSource(S.files.slice(from, to));
  const out = [];
  for (let i = from; i < to; i++) {
    const f = S.files[i];
    if (f.chapters.length) {
      for (const m of f.chapters) out.push({ file: i, offset: m.start, title: m.title });
      if (f.chapters[0].start > 0.5) out.push({ file: i, offset: 0, title: autoTitle(f, src) });
    } else {
      out.push({ file: i, offset: 0, title: autoTitle(f, src) });
    }
  }
  return out;
}

/// "Князев Игорь" and "Игорь Князев" are the same person.
const words = (s) => s.toLowerCase().replace(/ё/g, 'е').split(/[^\p{L}\p{N}]+/u).filter((w) => w.length > 1);
function samePerson(a, b) {
  const A = words(a), B = new Set(words(b));
  return A.length > 0 && A.every((w) => B.has(w));
}

/// "Автор - Название [Чтец]", the usual naming of audiobook folders.
function parseFolder(name) {
  const m = name.match(/^(.+?)\s+[-–—]\s+(.+?)\s*(?:\[([^\]]+)\])?\s*$/);
  if (m) return { author: m[1].trim(), title: m[2].trim(), narrator: (m[3] || '').trim() };
  const br = name.match(/\[([^\]]+)\]\s*$/);
  return { author: '', title: name.replace(/\s*\[[^\]]+\]\s*$/, '').trim(), narrator: br ? br[1].trim() : '' };
}

function fillMeta(files) {
  const f = files[0];
  const folder = parseFolder(basename(dirname(f.path)));
  const m = S.meta;
  let author = f.album_artist || f.artist || '';
  let narrator = f.composer || '';
  // Audiobook tags often name the reader as the artist.
  if (folder.narrator && author && samePerson(folder.narrator, author)) {
    narrator = narrator || author;
    author = '';
  }
  m.author = author || folder.author;
  m.narrator = narrator || folder.narrator;
  m.title = f.album || (files.length === 1 && f.title) || folder.title;
  m.genre = f.genre || '';
  m.year = f.year || '';
  m.comment = /^\s*\d*\s*$/.test(f.comment || '') ? '' : f.comment;
}

function reorderFiles(order) {
  const map = new Map(order.map((old, i) => [old, i]));
  S.files = order.map((o) => S.files[o]);
  S.chapters = S.chapters.filter((c) => map.has(c.file)).map((c) => ({ ...c, file: map.get(c.file) }));
  sortChapters();
  if (S.chapters.length && (S.chapters[0].file !== 0 || S.chapters[0].offset > 0.01)) {
    S.chapters.unshift({ file: 0, offset: 0, title: autoTitle(S.files[0], 'tags') });
  }
}

function locate(sec) {
  const starts = fileStarts();
  let i = starts.length - 1;
  while (i > 0 && starts[i] > sec) i--;
  return { file: Math.max(0, i), offset: Math.max(0, sec - (starts[i] || 0)) };
}

// ---------- adding files ----------

async function addPaths(paths) {
  if (!paths.length) return;
  let res;
  try {
    document.body.style.cursor = 'progress';
    res = await invoke('add_paths', { paths });
  } catch (e) {
    toast(errText(e), { error: true });
    return;
  } finally {
    document.body.style.cursor = '';
  }
  if (res.errors.length) toast(res.errors.slice(0, 4).join('\n') + (res.errors.length > 4 ? `\n…и ещё ${res.errors.length - 4}` : ''), { error: true, ms: 7000 });
  const have = new Set(S.files.map((f) => f.path));
  const fresh = res.files.filter((f) => !have.has(f.path));
  if (!fresh.length) return;
  const wasEmpty = !S.files.length;
  const from = S.files.length;
  S.files.push(...fresh);
  S.chapters.push(...chaptersFor(from, S.files.length));
  sortChapters();
  if (wasEmpty) {
    fillMeta(fresh);
    S.cover = res.cover || null;
    S.outDirTouched = false;
    S.nameTouched = false;
  }
  if (!S.outDirTouched) S.outDir = defaultOutDir();
  renderAll();
  refreshQuality();
}

function defaultOutDir() {
  if (S.cfg && S.cfg.out_mode === 'folder' && S.cfg.out_dir) return S.cfg.out_dir;
  return S.files.length ? dirname(S.files[0].path) : '';
}

function resetBook() {
  stopPlayer();
  S.qinfo = null;
  S.files = [];
  S.chapters = [];
  S.meta = emptyMeta();
  S.cover = null;
  S.outDir = '';
  S.outName = '';
  S.outDirTouched = false;
  S.nameTouched = false;
  renderAll();
}

async function pickFiles() {
  const paths = await invoke('pick_audio');
  await addPaths(paths);
}

async function pickFolder() {
  const p = await invoke('pick_folder');
  if (p) await addPaths([p]);
}

// ---------- rendering ----------

function renderAll() {
  const has = S.files.length > 0;
  $('empty').classList.toggle('hidden', has);
  $('editor').classList.toggle('hidden', !has);
  $('player').classList.toggle('disabled', !has);
  renderMeta();
  renderCover();
  renderChapters();
  renderOutput();
  renderMarks();
  renderSummary();
}

function renderMeta() {
  for (const k of META_KEYS) {
    const el = $('m-' + k);
    if (el.value !== S.meta[k]) el.value = S.meta[k];
  }
}

function renderCover() {
  const img = $('cover-img');
  if (S.cover) {
    img.src = url('cover', S.cover);
    $('cover').classList.add('has');
  } else {
    img.removeAttribute('src');
    $('cover').classList.remove('has');
  }
}
$('cover-img').addEventListener('error', () => {
  $('cover-img').removeAttribute('src');
  $('cover').classList.remove('has');
});

function renderChapters() {
  const r = rows();
  $('ch-count').textContent = S.files.length
    ? `${r.length} · ${fmtLong(totalDur())} · ${S.files.length} ${plural(S.files.length, 'файл', 'файла', 'файлов')}`
    : '';
  const frag = document.createDocumentFragment();
  r.forEach((row, i) => {
    const f = S.files[row.first];
    let sub;
    if (row.first === row.last && row.whole) sub = `${f.name} · ${fmtFormat(f)}`;
    else if (row.first === row.last) sub = `${f.name} с ${fmtDur(row.c.offset)}`;
    else {
      const n = row.last - row.first + 1;
      sub = `${n} ${plural(n, 'файл', 'файла', 'файлов')}: ${f.name} … ${S.files[row.last].name}`;
    }
    const prev = r[i - 1], next = r[i + 1];
    const canUp = row.whole && prev && prev.whole;
    const canDown = row.whole && next && next.whole;
    const d = document.createElement('div');
    d.className = 'ch';
    d.dataset.i = i;
    d.innerHTML =
      `<div class="ch-num">${i + 1}</div>` +
      `<button class="ch-play" data-act="play" title="Слушать с начала главы">▶</button>` +
      `<div class="ch-main"><input class="ch-name" value="${esc(row.c.title)}" spellcheck="false" placeholder="Глава ${i + 1}" />` +
      `<div class="ch-sub" title="${esc(sub)}">${esc(sub)}</div></div>` +
      `<div class="ch-acts">` +
      `<button class="icon-btn small" data-act="up" title="Переместить выше"${canUp ? '' : ' disabled'}>↑</button>` +
      `<button class="icon-btn small" data-act="down" title="Переместить ниже"${canDown ? '' : ' disabled'}>↓</button>` +
      `<button class="icon-btn small" data-act="merge" title="Объединить с предыдущей главой"${i ? '' : ' disabled'}>⤒</button>` +
      `<button class="icon-btn small" data-act="split" title="Разбить по файлам"${row.last > row.first ? '' : ' disabled'}>✂</button>` +
      `<button class="icon-btn small" data-act="remove" title="Убрать файлы главы из книги"${row.whole ? '' : ' disabled'}>✕</button>` +
      `</div>` +
      `<div class="ch-time"><b>${fmtDur(row.end - row.start)}</b><br>${fmtDur(row.start)}</div>`;
    frag.appendChild(d);
  });
  $('chapters').replaceChildren(frag);
  highlightPlaying();
}

$('chapters').addEventListener('input', (e) => {
  const inp = e.target.closest('.ch-name');
  if (!inp) return;
  const i = +inp.closest('.ch').dataset.i;
  S.chapters[i].title = inp.value;
  if (i === currentChapter()) $('pl-chapter').textContent = inp.value || `Глава ${i + 1}`;
});
$('chapters').addEventListener('keydown', (e) => {
  if (!e.target.classList.contains('ch-name')) return;
  if (e.key === 'Enter' || e.key === 'ArrowDown' || e.key === 'ArrowUp') {
    e.preventDefault();
    const row = e.target.closest('.ch');
    const to = e.key === 'ArrowUp' ? row.previousElementSibling : row.nextElementSibling;
    if (to) to.querySelector('.ch-name').focus();
    else e.target.blur();
  }
});

$('chapters').addEventListener('click', (e) => {
  const b = e.target.closest('button[data-act]');
  if (!b || b.disabled) return;
  const i = +b.closest('.ch').dataset.i;
  const r = rows();
  const row = r[i];
  switch (b.dataset.act) {
    case 'play':
      playAt(row.start, true);
      return;
    case 'merge':
      S.chapters.splice(i, 1);
      break;
    case 'split': {
      const src = titleSource(S.files);
      for (let f = row.first + 1; f <= row.last; f++) S.chapters.push({ file: f, offset: 0, title: autoTitle(S.files[f], src) });
      sortChapters();
      break;
    }
    case 'up':
    case 'down': {
      const [a, bb] = b.dataset.act === 'up' ? [r[i - 1], row] : [row, r[i + 1]];
      const order = [];
      for (let f = 0; f < a.first; f++) order.push(f);
      for (let f = bb.first; f <= bb.last; f++) order.push(f);
      for (let f = a.first; f <= a.last; f++) order.push(f);
      for (let f = bb.last + 1; f < S.files.length; f++) order.push(f);
      stopPlayer();
      reorderFiles(order);
      break;
    }
    case 'remove': {
      const order = [];
      for (let f = 0; f < S.files.length; f++) if (f < row.first || f > row.last) order.push(f);
      if (!order.length) return resetBook();
      stopPlayer();
      reorderFiles(order);
      refreshQuality();
      break;
    }
  }
  renderChapters();
  renderMarks();
  renderSummary();
});

for (const k of META_KEYS) {
  $('m-' + k).addEventListener('input', (e) => {
    S.meta[k] = e.target.value;
    if (!S.nameTouched) renderOutput();
    if (k === 'title') renderChapters();
  });
}

// ---------- menus ----------

let menuFor = null;
function openMenu(anchor, items) {
  const m = $('menu');
  if (menuFor === anchor) return closeMenu();
  m.replaceChildren();
  for (const it of items) {
    if (it === '-') {
      m.appendChild(document.createElement('hr'));
    } else if (it.input) {
      const row = document.createElement('div');
      row.className = 'menu-input';
      row.innerHTML = `${esc(it.label)} <input type="number" min="1" value="${it.value}" /> ${esc(it.unit)} <button>OK</button>`;
      const inp = row.querySelector('input');
      const go = () => {
        closeMenu();
        it.run(+inp.value);
      };
      row.querySelector('button').addEventListener('click', go);
      inp.addEventListener('keydown', (e) => e.key === 'Enter' && go());
      m.appendChild(row);
    } else {
      const b = document.createElement('button');
      b.textContent = it.label;
      b.addEventListener('click', () => {
        closeMenu();
        it.run();
      });
      m.appendChild(b);
    }
  }
  m.classList.remove('hidden');
  const r = anchor.getBoundingClientRect();
  const w = m.offsetWidth;
  m.style.left = Math.max(8, Math.min(r.right - w, innerWidth - w - 8)) + 'px';
  m.style.top = r.bottom + 6 + 'px';
  menuFor = anchor;
}

function closeMenu() {
  $('menu').classList.add('hidden');
  menuFor = null;
}
document.addEventListener('mousedown', (e) => {
  if (menuFor && !e.target.closest('#menu') && e.target !== menuFor) closeMenu();
});

function retitle(fn) {
  S.chapters.forEach((c, i) => {
    const t = fn(c, i);
    if (t != null) c.title = t;
  });
  renderChapters();
}

$('menu-names').addEventListener('click', (e) =>
  openMenu(e.currentTarget, [
    { label: 'Из тегов файлов', run: () => retitle((c) => (c.offset < 0.01 ? S.files[c.file].title || stem(S.files[c.file].name) : null)) },
    { label: 'Из имён файлов', run: () => retitle((c) => (c.offset < 0.01 ? stem(S.files[c.file].name) : null)) },
    { label: 'Глава 1, Глава 2, …', run: () => retitle((c, i) => `Глава ${i + 1}`) },
    '-',
    {
      label: 'Убрать номера в начале («01 - »)',
      run: () =>
        retitle((c) => {
          const t = c.title.replace(/^\s*(\d{1,4}\s*[-–—.)_:]?\s*)+/, '');
          return t.trim() ? t : null;
        }),
    },
  ])
);

$('menu-split').addEventListener('click', (e) =>
  openMenu(e.currentTarget, [
    { label: 'Глава на каждый файл', run: () => { S.chapters = chaptersFor(0, S.files.length); renderChapters(); renderMarks(); } },
    { label: 'Одна глава на всю книгу', run: () => { S.chapters = [{ file: 0, offset: 0, title: S.meta.title || 'Глава 1' }]; renderChapters(); renderMarks(); } },
    {
      input: true, label: 'Глава каждые', unit: 'мин', value: 30,
      run: (min) => {
        if (!(min > 0)) return;
        const total = totalDur();
        S.chapters = [];
        for (let t = 0, k = 1; t < total - 1; t += min * 60, k++) {
          const { file, offset } = locate(t);
          S.chapters.push({ file, offset, title: `Глава ${k}` });
        }
        sortChapters();
        renderChapters();
        renderMarks();
      },
    },
    '-',
    { label: 'Сортировать файлы по имени (главы заново)', run: () => sortFiles((a, b) => a.path.localeCompare(b.path, 'ru', { numeric: true })) },
    { label: 'Сортировать по номеру трека (главы заново)', run: () => sortFiles((a, b) => (a.disc || 0) - (b.disc || 0) || (a.track || 0) - (b.track || 0) || a.path.localeCompare(b.path, 'ru', { numeric: true })) },
  ])
);

function sortFiles(cmp) {
  stopPlayer();
  S.files.sort(cmp);
  S.chapters = chaptersFor(0, S.files.length);
  renderChapters();
  renderMarks();
}

// ---------- cover ----------

function setCover(path) {
  S.cover = path;
  renderCover();
}

$('cover-pick').addEventListener('click', async (e) => {
  e.stopPropagation();
  const p = await invoke('pick_image');
  if (p) setCover(p);
});
$('cover').addEventListener('click', async (e) => {
  if (e.target.closest('.cover-actions')) return;
  const p = await invoke('pick_image');
  if (p) setCover(p);
});
$('cover-clear').addEventListener('click', (e) => {
  e.stopPropagation();
  setCover(null);
});

document.addEventListener('paste', async (e) => {
  const item = [...(e.clipboardData?.items || [])].find((i) => i.type.startsWith('image/'));
  if (!item || !S.files.length) return;
  e.preventDefault();
  try {
    const buf = new Uint8Array(await item.getAsFile().arrayBuffer());
    setCover(await invoke('save_image', { bytes: Array.from(buf) }));
  } catch (err) {
    toast(errText(err), { error: true });
  }
});

// ---------- drag and drop (from the OS) ----------

listen('tauri://drag-enter', () => $('drop').classList.remove('hidden'));
listen('tauri://drag-leave', () => $('drop').classList.add('hidden'));
listen('tauri://drag-over', (e) => {
  const p = e.payload.position;
  const el = document.elementFromPoint(p.x / devicePixelRatio, p.y / devicePixelRatio);
  $('cover').classList.toggle('drop-target', !!(el && el.closest('#cover') && S.files.length));
});
listen('tauri://drag-drop', async (e) => {
  $('drop').classList.add('hidden');
  $('cover').classList.remove('drop-target');
  const { paths, position } = e.payload;
  const el = document.elementFromPoint(position.x / devicePixelRatio, position.y / devicePixelRatio);
  const imgs = paths.filter(isImage);
  const audio = paths.filter((p) => !isImage(p));
  if (imgs.length && S.files.length && (!audio.length || (el && el.closest('#cover')))) {
    if (await invoke('use_image', { path: imgs[0] })) setCover(imgs[0]);
    return;
  }
  await addPaths(audio.length ? audio : paths);
});

// ---------- quality ----------

const BITRATES = {
  lc: [32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 256],
  he: [16, 24, 32, 40, 48, 56, 64, 80],
  he2: [12, 16, 20, 24, 32, 40, 48],
};
const PRESETS = {
  compact: { profile: 'he', vbr: null, bitrate: 32, rate: 0, channels: 1 },
  standard: { profile: 'lc', vbr: null, bitrate: 64, rate: 0, channels: 0 },
  high: { profile: 'lc', vbr: 4, bitrate: 128, rate: 0, channels: 0 },
};
const PROFILE_NAME = { lc: 'AAC-LC', he: 'HE-AAC', he2: 'HE-AAC v2' };
// Rough kbit/s per channel of FDK's VBR modes.
const VBR_KBPS = [0, 32, 40, 56, 72, 96];

function renderQuality() {
  const q = S.quality;
  $('q-profile').value = q.profile;
  $('q-mode').value = q.vbr ? 'vbr' : 'cbr';
  const list = BITRATES[q.profile];
  if (!list.includes(q.bitrate)) q.bitrate = list.reduce((a, b) => (Math.abs(b - q.bitrate) < Math.abs(a - q.bitrate) ? b : a));
  $('q-bitrate').innerHTML = list.map((b) => `<option value="${b}">${b} кбит/с</option>`).join('');
  $('q-bitrate').value = q.bitrate;
  $('q-vbr').value = q.vbr || 4;
  $('q-bitrate-wrap').classList.toggle('hidden', !!q.vbr);
  $('q-vbr-wrap').classList.toggle('hidden', !q.vbr);
  $('q-channels').value = q.channels;
  $('q-rate').value = q.rate;
  let preset = false;
  document.querySelectorAll('#presets button').forEach((b) => {
    const p = PRESETS[b.dataset.preset];
    const on = p.profile === q.profile && (p.vbr || null) === (q.vbr || null) && (q.vbr || p.bitrate === q.bitrate) && p.channels === q.channels && p.rate === q.rate;
    b.classList.toggle('on', on);
    preset = preset || on;
  });
  // Settings off the presets: show them.
  if (!preset) $('q-advanced').open = true;
}

function setQuality(patch) {
  S.quality = { ...S.quality, ...patch };
  renderQuality();
  refreshQuality();
  saveDefaults();
}

$('presets').addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (b) setQuality({ ...PRESETS[b.dataset.preset] });
});
$('q-profile').addEventListener('change', (e) => setQuality({ profile: e.target.value }));
$('q-mode').addEventListener('change', (e) => setQuality({ vbr: e.target.value === 'vbr' ? +$('q-vbr').value || 4 : null }));
$('q-bitrate').addEventListener('change', (e) => setQuality({ bitrate: +e.target.value }));
$('q-vbr').addEventListener('change', (e) => setQuality({ vbr: +e.target.value }));
$('q-channels').addEventListener('change', (e) => setQuality({ channels: +e.target.value }));
$('q-rate').addEventListener('change', (e) => setQuality({ rate: +e.target.value }));

let qSeq = 0;
async function refreshQuality() {
  const seq = ++qSeq;
  if (!S.files.length) {
    S.qinfo = null;
    renderSummary();
    return;
  }
  try {
    const info = await invoke('check_quality', { paths: S.files.map((f) => f.path), quality: S.quality });
    if (seq === qSeq) {
      S.qinfo = info;
      renderSummary();
    }
  } catch (_) { /* ignore */ }
}

function renderSummary() {
  const el = $('q-summary');
  const q = S.quality;
  const info = S.qinfo;
  el.classList.toggle('error', !!(info && info.error));
  if (info && info.error) {
    el.textContent = info.error;
    updateConvert();
    return;
  }
  const parts = [PROFILE_NAME[q.profile], q.vbr ? `VBR ${q.vbr}` : `${q.bitrate} кбит/с`];
  if (info) {
    parts.push(info.channels === 1 ? 'моно' : 'стерео');
    parts.push(`${(info.rate / 1000).toLocaleString('ru-RU')} кГц`);
    const kbps = q.vbr ? VBR_KBPS[q.vbr] * info.channels * (q.profile === 'lc' ? 1 : 0.55) : q.bitrate;
    parts.push(`≈ ${fmtSize((kbps * 1000 * totalDur()) / 8)}`);
  }
  el.textContent = parts.join(' · ');
  updateConvert();
}

// ---------- output ----------

function fillTemplate() {
  const m = S.meta;
  const tpl = (S.cfg && S.cfg.name_template) || '{author} - {title}';
  let s = tpl.replace(/\{(\w+)\}/g, (_, k) => (m[k] || '').trim());
  s = s.replace(/(\s*[-–—]\s*){2,}/g, ' - ').replace(/^[\s\-–—_.,#]+|[\s\-–—_.,#]+$/g, '').replace(/\s{2,}/g, ' ');
  s = s.replace(/[<>:"/\\|?*]/g, '_');
  return s || 'Книга';
}

function renderOutput() {
  if (!S.nameTouched) S.outName = S.files.length ? fillTemplate() : '';
  if ($('out-name').value !== S.outName) $('out-name').value = S.outName;
  $('out-dir').textContent = S.outDir ? '\u200E' + S.outDir : 'Папка не выбрана';
  $('out-dir').title = S.outDir;
  document.querySelectorAll('#split-seg button').forEach((b) => b.classList.toggle('on', b.dataset.split === S.split.mode));
  $('split-hours-row').classList.toggle('hidden', S.split.mode !== 'hours');
  $('split-hours').value = S.split.hours;
  updateConvert();
}

function updateConvert() {
  $('btn-convert').disabled = !S.files.length || !!(S.qinfo && S.qinfo.error);
}

$('out-name').addEventListener('input', (e) => {
  S.outName = e.target.value;
  S.nameTouched = true;
});
$('out-pick').addEventListener('click', async () => {
  const p = await invoke('pick_folder');
  if (p) {
    S.outDir = p;
    S.outDirTouched = true;
    renderOutput();
  }
});
$('split-seg').addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (!b) return;
  S.split = { ...S.split, mode: b.dataset.split };
  renderOutput();
  saveDefaults();
});
$('split-hours').addEventListener('change', (e) => {
  const v = Math.max(0.5, +e.target.value || 10);
  S.split = { ...S.split, hours: v };
  saveDefaults();
});

let saveTimer = null;
function saveDefaults() {
  if (!S.cfg) return;
  S.cfg = { ...S.cfg, quality: S.quality, split: S.split };
  clearTimeout(saveTimer);
  saveTimer = setTimeout(() => invoke('save_config', { cfg: S.cfg }).catch(() => {}), 400);
}

async function convert() {
  if (!S.files.length) return;
  if (!S.outDir) {
    const p = await invoke('pick_folder');
    if (!p) return;
    S.outDir = p;
    S.outDirTouched = true;
  }
  const sep = S.outDir.includes('\\') ? '\\' : '/';
  const name = (S.outName || fillTemplate()).trim() || 'Книга';
  const book = {
    files: S.files.map((f) => f.path),
    chapters: S.chapters.map((c, i) => ({ file: c.file, offset: c.offset, title: c.title.trim() || `Глава ${i + 1}` })),
    meta: { ...S.meta },
    cover: S.cover,
    quality: S.quality,
    split: S.split,
    output: S.outDir.replace(/[\\/]+$/, '') + sep + name + '.m4b',
  };
  try {
    await invoke('enqueue', { book });
    toast(`«${S.meta.title || name}» в очереди`);
    resetBook();
  } catch (e) {
    toast(errText(e), { error: true });
  }
}
$('btn-convert').addEventListener('click', convert);

// ---------- queue ----------

const seen = new Map();

function jobStatus(j) {
  const pct = Math.floor(j.progress * 100);
  switch (j.status) {
    case 'waiting':
      return j.paused ? 'Отложена' : `В очереди · ${fmtLong(j.duration)}`;
    case 'running':
      if (j.paused) return `Пауза · ${pct}%`;
      return [`${pct}%`, j.speed ? `×${Math.round(j.speed)}` : '', j.eta != null ? `осталось ${fmtDur(j.eta)}` : ''].filter(Boolean).join(' · ');
    case 'done': {
      const n = j.outputs.length;
      return `Готово за ${fmtDur(j.elapsed)} · ×${Math.round(j.speed)} · ${fmtSize(j.size)}${n > 1 ? ` · ${n} ${plural(n, 'файл', 'файла', 'файлов')}` : ''}`;
    }
    case 'error':
      return j.error || 'Ошибка';
    default:
      return 'Отменено';
  }
}

function renderQueue() {
  const box = $('queue');
  if (!S.queue.length) {
    box.innerHTML = '<div class="q-empty muted">Пока пусто</div>';
    return;
  }
  box.replaceChildren(
    ...S.queue.map((j) => {
      const d = document.createElement('div');
      d.className = `job ${j.status}${j.paused ? ' paused' : ''}`;
      d.dataset.id = j.id;
      const active = j.status === 'waiting' || j.status === 'running';
      const cover = j.cover ? `<img class="job-cover" src="${esc(url('cover', j.cover))}" alt="" />` : '<div class="job-cover ph">♪</div>';
      const cls = j.status === 'error' ? 'err' : j.status === 'done' ? 'ok' : '';
      d.innerHTML =
        cover +
        `<div><div class="job-title" title="${esc(j.title)}">${esc(j.title || 'Без названия')}</div>` +
        (j.status === 'running' || j.status === 'done' ? `<div class="bar"><div style="width:${(j.progress * 100).toFixed(1)}%"></div></div>` : '') +
        `<div class="job-status ${cls}">${esc(jobStatus(j))}</div></div>` +
        `<div class="job-acts">` +
        (active ? `<button class="icon-btn small" data-act="${j.paused ? 'resume' : 'pause'}" title="${j.paused ? 'Продолжить' : 'Пауза'}">${j.paused ? '▶' : '⏸'}</button>` : '') +
        (j.status === 'done' ? `<button class="icon-btn small" data-act="reveal" title="Показать в папке">📂</button>` : '') +
        `<button class="icon-btn small" data-act="${active ? 'cancel' : 'remove'}" title="${active ? 'Отменить' : 'Убрать из списка'}">✕</button>` +
        `</div>`;
      return d;
    })
  );
}

function onQueue(list) {
  for (const j of list) {
    const before = seen.get(j.id);
    if (before && before !== j.status) {
      if (j.status === 'done') toast(`Готово: «${j.title}»`);
      if (j.status === 'error') toast(`«${j.title}»: ${j.error}`, { error: true, ms: 8000 });
    }
    seen.set(j.id, j.status);
  }
  S.queue = list;
  renderQueue();
}

$('queue').addEventListener('click', (e) => {
  const b = e.target.closest('button[data-act]');
  if (!b) return;
  const id = +b.closest('.job').dataset.id;
  const j = S.queue.find((x) => x.id === id);
  if (b.dataset.act === 'reveal') {
    if (j && j.outputs[0]) invoke('reveal', { path: j.outputs[0] }).catch((err) => toast(errText(err), { error: true }));
    return;
  }
  invoke('queue_action', { action: b.dataset.act, id });
});
$('q-pause-all').addEventListener('click', () => invoke('queue_action', { action: 'pause_all' }));
$('q-resume-all').addEventListener('click', () => invoke('queue_action', { action: 'resume_all' }));
$('q-clear').addEventListener('click', () => invoke('queue_action', { action: 'clear' }));
listen('queue', (e) => onQueue(e.payload));

// ---------- player ----------

const audio = $('audio');
const P = { file: -1, pendingSeek: null, dragging: false };

function setRangeFill(el) {
  const p = ((+el.value - +el.min) / (+el.max - +el.min || 1)) * 100;
  el.style.setProperty('--p', p + '%');
}

function bookPos() {
  if (P.file < 0) return 0;
  return fileStarts()[P.file] + (audio.currentTime || 0);
}

function currentChapter() {
  if (P.file < 0) return -1;
  const pos = bookPos();
  const r = rows();
  let i = r.length - 1;
  while (i > 0 && r[i].start > pos + 0.05) i--;
  return i;
}

function loadFile(i, offset, play) {
  if (i < 0 || i >= S.files.length) return;
  if (P.file !== i) {
    P.file = i;
    P.pendingSeek = offset;
    audio.src = url('audio', S.files[i].path);
  } else if (audio.readyState >= 1) {
    audio.currentTime = offset;
  } else {
    P.pendingSeek = offset;
  }
  if (play) audio.play().catch((e) => toast('Не удаётся воспроизвести: ' + errText(e), { error: true }));
}

function playAt(sec, play = !audio.paused) {
  const { file, offset } = locate(sec);
  loadFile(file, offset, play);
}

function stopPlayer() {
  audio.pause();
  audio.removeAttribute('src');
  audio.load();
  P.file = -1;
  P.pendingSeek = null;
  updatePlayer();
}

audio.addEventListener('loadedmetadata', () => {
  if (P.pendingSeek != null) {
    audio.currentTime = P.pendingSeek;
    P.pendingSeek = null;
  }
});
audio.addEventListener('ended', () => {
  if (P.file + 1 < S.files.length) loadFile(P.file + 1, 0, true);
  else updatePlayer();
});
audio.addEventListener('timeupdate', updatePlayer);
audio.addEventListener('play', updatePlayer);
audio.addEventListener('pause', updatePlayer);
audio.addEventListener('error', () => {
  if (P.file >= 0 && audio.getAttribute('src')) toast(`Плеер не умеет играть ${S.files[P.file].name}: этот формат слушайте после конвертации`, { error: true });
});

let lastHighlight = -2;
function highlightPlaying() {
  const i = audio.paused && P.file < 0 ? -1 : currentChapter();
  lastHighlight = i;
  document.querySelectorAll('.ch.playing').forEach((el) => el.classList.remove('playing'));
  if (i >= 0) {
    const el = document.querySelector(`.ch[data-i="${i}"]`);
    if (el) el.classList.add('playing');
  }
}

function updatePlayer() {
  const total = totalDur();
  const pos = bookPos();
  $('pl-play').textContent = audio.paused ? '▶' : '⏸';
  if (!P.dragging) {
    $('pl-seek').value = total ? Math.round((pos / total) * 1000) : 0;
    setRangeFill($('pl-seek'));
  }
  $('pl-time').textContent = `${fmtDur(P.dragging ? (+$('pl-seek').value / 1000) * total : pos)} / ${fmtDur(total)}`;
  const ci = currentChapter();
  if (ci >= 0 && S.chapters[ci]) $('pl-chapter').textContent = S.chapters[ci].title || `Глава ${ci + 1}`;
  else $('pl-chapter').textContent = S.files.length ? (S.chapters[0] ? S.chapters[0].title : '') : 'Ничего не играет';
  if (ci !== lastHighlight) highlightPlaying();
}

function renderMarks() {
  const total = totalDur();
  const box = $('pl-marks');
  if (!total) {
    box.replaceChildren();
    updatePlayer();
    return;
  }
  const r = rows().slice(1, 400);
  box.innerHTML = r.map((row) => `<i style="left:${((row.start / total) * 100).toFixed(3)}%"></i>`).join('');
  updatePlayer();
}

function togglePlay() {
  if (!S.files.length) return;
  if (P.file < 0) return loadFile(0, 0, true);
  if (audio.paused) audio.play().catch(() => {});
  else audio.pause();
}

$('pl-play').addEventListener('click', togglePlay);
$('pl-prev').addEventListener('click', () => {
  const r = rows();
  const i = currentChapter();
  if (i < 0) return;
  const target = bookPos() - r[i].start > 3 || i === 0 ? r[i].start : r[i - 1].start;
  playAt(target);
});
$('pl-next').addEventListener('click', () => {
  const r = rows();
  const i = currentChapter();
  if (i + 1 < r.length) playAt(r[i + 1].start);
});
$('pl-seek').addEventListener('input', () => {
  P.dragging = true;
  setRangeFill($('pl-seek'));
  updatePlayer();
});
$('pl-seek').addEventListener('change', () => {
  P.dragging = false;
  playAt((+$('pl-seek').value / 1000) * totalDur(), !audio.paused || P.file < 0 ? !audio.paused : false);
});
$('pl-volume').addEventListener('input', (e) => {
  audio.volume = +e.target.value;
  setRangeFill(e.target);
});
audio.volume = +$('pl-volume').value;
setRangeFill($('pl-volume'));

// ---------- settings ----------

let draftMode = 'source';

function openSettings() {
  const c = S.cfg;
  draftMode = c.out_mode;
  $('cfg-out-dir').value = c.out_dir;
  $('cfg-template').value = c.name_template;
  renderModeSeg();
  applyTheme(c.theme);
  $('settings').classList.remove('hidden');
}

function renderModeSeg() {
  document.querySelectorAll('#out-mode-seg button').forEach((b) => b.classList.toggle('on', b.dataset.mode === draftMode));
}

function closeSettings() {
  $('settings').classList.add('hidden');
  applyTheme(S.cfg.theme);
}

$('btn-settings').addEventListener('click', openSettings);
$('cfg-cancel').addEventListener('click', closeSettings);
$('out-mode-seg').addEventListener('click', (e) => {
  const b = e.target.closest('button');
  if (!b) return;
  draftMode = b.dataset.mode;
  renderModeSeg();
});
$('cfg-out-pick').addEventListener('click', async () => {
  const p = await invoke('pick_folder');
  if (p) {
    $('cfg-out-dir').value = p;
    draftMode = 'folder';
    renderModeSeg();
  }
});
$('cfg-save').addEventListener('click', async () => {
  const cfg = {
    ...S.cfg,
    out_mode: draftMode === 'folder' && $('cfg-out-dir').value ? 'folder' : 'source',
    out_dir: $('cfg-out-dir').value,
    name_template: $('cfg-template').value.trim() || '{author} - {title}',
    theme: S.themePreview || S.cfg.theme,
  };
  try {
    await invoke('save_config', { cfg });
    S.cfg = cfg;
    $('settings').classList.add('hidden');
    if (S.files.length && !S.outDirTouched) S.outDir = defaultOutDir();
    renderOutput();
  } catch (e) {
    toast(errText(e), { error: true });
  }
});

// ---------- theme ----------

const darkMQ = matchMedia('(prefers-color-scheme: dark)');

/// pref: "system" | "dark" | "light". Also sets the native title bar.
function applyTheme(pref) {
  pref = pref === 'dark' || pref === 'light' ? pref : 'system';
  const t = pref === 'system' ? (darkMQ.matches ? 'dark' : 'light') : pref;
  document.documentElement.dataset.theme = t;
  $('btn-theme').textContent = t === 'light' ? '☾' : '☀';
  document.querySelectorAll('#theme-seg button').forEach((b) => b.classList.toggle('on', b.dataset.theme === pref));
  try { localStorage.setItem('theme', t); } catch (_) { /* ignore */ }
  window.__TAURI__.window.getCurrentWindow().setTheme(pref === 'system' ? null : pref).catch(() => {});
  S.themePreview = pref;
}

try { document.documentElement.dataset.theme = localStorage.getItem('theme') || 'dark'; } catch (_) { /* ignore */ }
darkMQ.addEventListener('change', () => applyTheme(S.themePreview || (S.cfg && S.cfg.theme)));

$('btn-theme').addEventListener('click', async () => {
  const pref = document.documentElement.dataset.theme === 'light' ? 'dark' : 'light';
  applyTheme(pref);
  S.cfg = { ...S.cfg, theme: pref };
  invoke('save_config', { cfg: S.cfg }).catch(() => {});
});
document.querySelectorAll('#theme-seg button').forEach((b) => b.addEventListener('click', () => applyTheme(b.dataset.theme)));

// ---------- keys, buttons, startup ----------

$('empty-files').addEventListener('click', pickFiles);
$('empty-folder').addEventListener('click', pickFolder);
$('btn-close-book').addEventListener('click', resetBook);
$('menu-add').addEventListener('click', (e) =>
  openMenu(e.currentTarget, [
    { label: 'Файлы…', run: pickFiles },
    { label: 'Папку…', run: pickFolder },
  ]),
);

document.addEventListener('keydown', (e) => {
  const typing = e.target.closest('input, textarea, select');
  if (e.key === 'Escape') {
    if (menuFor) return closeMenu();
    if (!$('settings').classList.contains('hidden')) return closeSettings();
    if (typing) e.target.blur();
    return;
  }
  const mod = e.ctrlKey || e.metaKey;
  if (mod && e.key.toLowerCase() === 'o') {
    e.preventDefault();
    pickFiles();
  } else if (mod && e.key === 'Enter') {
    e.preventDefault();
    if (!$('btn-convert').disabled) convert();
  } else if (e.key === ' ' && !typing) {
    e.preventDefault();
    togglePlay();
  }
});

(async function init() {
  S.cfg = await invoke('get_config');
  applyTheme(S.cfg.theme);
  S.quality = { ...S.quality, ...S.cfg.quality };
  S.split = { ...S.split, ...S.cfg.split };
  renderQuality();
  renderAll();
  onQueue(await invoke('queue_state'));
  const [start, autoConvert] = await invoke('startup_paths');
  if (autoConvert) {
    // Batch: every path is a book of its own, queued with the saved settings.
    for (const p of start) {
      await addPaths([p]);
      if (!$('btn-convert').disabled) await convert();
    }
  } else if (start.length) {
    await addPaths(start);
  }
})();
